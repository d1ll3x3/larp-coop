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

## 2. World-vehicle movement: opt-in B' on the real output

### Path traced (code)

Receive `client.rs` `UnreliableMsg::PopVehBatch` -> `PopVehInterp::push` (stamped with **arrival** time;
the batch has no sender time; `seq` is a server-wide counter, not a clock) -> every IPC write tick both
population paths call `PopVehInterp::sample(now)` (`Full`: `live_vehs` fed to
`GlobalPopCache::project_to_ipc`; legacy: `sampled_vehs`) -> IPC `RemotePopSnapshot` -> DLL
`win/world.rs` `steer_mirror_vehicle` (single writer per tick: hold / skip / warp / drive). The DLL adds at
most 25 ms of intra-tick extrapolation (`pool::POP_VEH_INTRA_MAX_MS`) between bridge writes.

### Change (opt-in, off by default)

`LARP_COOP_SYNC_B_VEHICLES=1` (alias `COOP_SYNC_B_VEHICLES`) in the **guest bridge**: `shape_pop_veh`
replaces only the written **position** with B' (`sync_observe::Observer::estimate_b`: smoothed-arrival
timeline, 20 ms behind, extrapolation <= 200 ms then hold, correction decaying over 150 ms, snap above
8 m). One time source (smoothed arrival), its own state per life; cuts on generation change, gap > 1 s,
jump > 25 m and on whole-population clears (authority/role); no estimate -> the RC5 sample. Rotation,
velocity, flags, generation are untouched. Collision and pause cuts are not available in the bridge
(game-side signals); the DLL's own collision hold and warp rules still apply on top.

Double prediction: B' already predicts to ~20 ms behind arrival; the DLL's <= 25 ms intra-tick
extrapolation bridges one 16 ms write gap, so the combined lead stays below one write interval. Not
removed (that would need an IPC change).

Tests: `client::tests::pulido_b_vehicles_flag_changes_output_and_off_is_identical` (flag off = RC5
bit for bit; no observer = RC5; flag on changes the position only and sits closer to the newest arrival;
unknown vehicle = RC5); `sync_observe::tests::estimate_b_needs_history_restarts_on_cut_and_tracks_motion`.

### Comparison on the same traces (sim)

```sh
cargo run --offline --locked -q -p coop-client -- sync-eval --scenarios --candidate-only
cargo run --offline --locked -q -p coop-client -- sync-eval --scenarios --candidate-only --jitter-ms=40 --loss=0.10 --burst-ms=600 --burst-every-ms=10000
```

60 fps; error median / p95 (m), high-acceleration frames per vehicle-minute, warps, max step (m):

| scenario | link | RC5 (arrival) | B' |
|---|---|---|---|
| braking | 60 ms, 18 jitter, 2 % | 1.38 / 3.43, 1014, 0, 0.51 | 0.70 / 1.70, 142, 0, 0.43 |
| stop + reverse | same | 0.69 / 1.05, 436, 0, 0.15 | 0.36 / 0.53, 47, 0, 0.14 |
| high-speed 40 m/s | same | 6.76 / 7.06, 2591, 0, 1.00 | 3.38 / 3.58, 493, 0, 0.84 |
| curve / ramp / overpass | same | 2.03 / 2.12, ~1490, 0, 0.30 | 1.01 / 1.07, ~140, 0, 0.25 |
| crossing, 2 identical cars | same | 2.03 / 2.11, 1459, 0, 0.30 | 1.01 / 1.07, 112, 0, 0.24 |
| braking | 40 jitter, 10 % loss, 600 ms burst / 10 s | 1.48 / 3.73, 1326, 2, 5.45 | 0.80 / 1.99, 415, 0, 1.09 |
| curve | same | 2.16 / 2.37, 2020, 0, 4.83 | 1.11 / 2.44, 623, 0, 0.86 |
| high-speed | same | 7.21 / 7.91, 2742, 5, 13.30 | 3.69 / 4.33, 984, 5, 18.45 |
| crossing | same | 2.16 / 2.37, 2009, 0, 4.80 | 1.10 / 2.41, 535, 0, 0.86 |

At 30 and 144 fps the ordering is the same (full tables: the two commands above).

Reading (sim, synthetic paths): B' halves the median error and cuts high-acceleration frames 3–10x
in every scenario. Under bursts its p95 equals RC5's within ~3 % (curve 2.44 vs 2.37), and at 40 m/s
after a 600 ms burst both warp 5 times while B' shows the larger single step (18.5 m vs 13.3 m: it
snaps where RC5 coasts). Discard criteria not met in the normal links; the burst/high-speed case is a
known cost. Decision: keep **opt-in**; a real trace and a live run decide. Rollback: unset the flag
(control path identical, tested).

## 3. Physics and lifecycle

### 3a. Long-vehicle / in-lane overlap before a traffic warp — opt-in oriented footprint

- Model dimensions: the RAGE-family hash of the model-dimension script command (`0x03E8D3D5F549087A`)
  does not occur anywhere in the title image, while a verified native's hash does occur inside its
  handler (`GET_ENTITY_POPULATION_TYPE`, 1 occurrence). It is not verified in this build: **not used**.
  The entity record orientation is not verified either (only the position at `+0x70` is).
- Conservative alternative with existing data: `pool::traffic_space_free_oriented` — the moving car is
  a capsule (4.8 m x 2.2 m) along the warp heading; materialized mirrors use their owner heading from
  this tick's slots (same generation); bodies with unknown heading stay circles (as before); bodies
  outside 1.6 m of height never block (a bridge is not blocked by traffic below).
- Scope: closes the in-lane overlap of car-sized bodies (two cars whose centres are 3 m apart along
  the lane were reported free). Buses/trailers longer than 4.8 m are still under-covered (no verified
  size data). Spawn placement keeps its existing RC5 guard; boats, jumps and unloaded collision keep
  their existing rules (no ground forcing added).
- Flag: `LARP_COOP_SYNC_ORIENTED_CLEARANCE=1` (DLL, off by default). Code: `win/world.rs`
  `steer_mirror_vehicle` warp branch; headings filled per tick in `step_mirror_vehicles`.
- Test: `pool::tests::pulido_oriented_clearance_lane_overlap_adjacent_lane_decks_and_unknown_heading`
  (old check free at 3 m in-lane / oriented check blocked; nose-to-tail gap free; adjacent lane 3.5 m
  free; deck 6 m above free; crossing car blocked; unknown heading as before; own record ignored).
- Risk (engine): heading convention assumed equal for slot `rot[2]` and the warp heading (both come
  from the same owner data); a mismatch would only make the check more or less strict. Rollback: unset
  the flag.

### 3b. Gradual car loss (S1/S5) — already covered, no new change

The bounded cascade guard (S1, opt-in) has 1-hour tests without admissions and with an oscillating
counter (`full_pop::tests::cascade_guard_*`); the S5 model reproduces the RC5 signature and the guard's
effect over 10 simulated minutes. No new evidence (no new live capture) justifies changing the
rotation itself; coverage within 50 m and time to appear are logged by S5 (`sync_s5`, `cov50`).

## 4. Occupants and tasks: opt-in occupant hold

- Cause (code, `win/world.rs` `drive_mirror_ped` / `try_seat_mirror`): an occupant whose vehicle does
  not exist here returned with no task and stayed visible where it was placed (on the road); an
  unconfirmed occupant got `TaskStandStill` on every 500 ms seat retry (S3/S8 `restarts`). Observed
  T-poses are **not** proven to come from this (no per-ped live data yet).
- Change (`LARP_COOP_SYNC_OCCUPANT_HOLD=1`, DLL, off by default), one decision per ped and step
  (`s3_occupants::occupant_hold_step`):
  - vehicle absent here -> hide and freeze once (no order, no repeated hide);
  - vehicle here -> show again, then **one** stand-still per seat-wait episode; seat retries keep their
    500 ms schedule without re-issuing it;
  - back on foot -> show again and clear; a flag turned off while hidden shows the ped.
  The seat itself is unchanged: `SetPedIntoVehicle` only into an empty seat (never a local player's),
  confirmation by `GetPedInVehicleSeat`. Animals, combat, police, falls, scenes and missions keep their
  existing paths (the hold only applies to humans flagged in a vehicle by the owner).
- Flag off = RC5: stand-still before every seat attempt, never hidden (test).
- Tests: `s3_occupants::tests::occupant_hold_hides_while_parent_absent_stands_once_and_returns_on_foot`
  (reordered ped-before-vehicle, parent reused/demoted, back on foot, flag switched off while hidden),
  `occupant_hold_with_several_occupants_is_independent_per_ped`.
- Metrics to read live (`LARP_COOP_SYNC_S0=1`): `sync_s3 peds` (`parent_absent`, `unseated`,
  `stand_still_unseated`), `sync_s3 life` (`restarts/ped-min`, `no_order`, `first_order_ms`, `seat_ms`).
- Risk (engine): hidden + frozen peds are invisible to the local player until the vehicle comes back or
  the owner shows them on foot. Rollback: unset the flag.

## 5. Integration and delivery

### Soak, four recipients (sim)

`global_s4_inproc.rs` `pulido_soak_four_clients_2400_entities_control_vs_ordered_cache`
(`PULIDO_SOAK_MIN`, default 3): 1,200 peds + 1,200 vehicles, four recipients at 0 / 1.3 / 2.6 / 3.9 km,
churn every 500 ms (owner change and id reuse), 1 in 10 vehicles moving, 30 s phases of 0 / 10 / 30 %
loss with 20 / 60 / 120 ms reordering, a 600 ms burst per phase, a reconnection of one recipient per cycle,
then recovery until id + generation + owner parity on all four. Run twice on identical traffic.

```sh
cargo test --offline --locked --release -p coop-client --test global_s4_inproc pulido_soak -- --nocapture
```

| | control (unordered cache) | ordered cache |
|---|---|---|
| worst recovery to full parity | 21.7 s | 21.7 s |
| position error p95, <60 / <800 / >800 m from recipient 1 | 2.00 / 3.50 / 5.50 m | same |
| age p95, same bands | 2.3 / 14.7 / 29.1 s | same |
| downlink per recipient | — | 8.3 KB/s |
| server plan + client apply p95, 4 recipients (release) | — | 424 µs per tick |

Reading: the ordered cache is never worse and, on this traffic, not measurably better: reordering within
120 ms rarely puts an older and a newer datagram of the same entity in flight together; the exact case is
covered by the red/green unit test (block 1b). Far-band age reflects the far tier's 20 s keepalive. The
21.7 s worst recovery is a 30 % phase followed by a reconnection under 10 % loss with 2,400 entities.

### Real processes on loopback (local net, no game)

Candidate `coop-server` + guest `coop-client` for ~14 s: with `LARP_COOP_SYNC_B_VEHICLES=1
LARP_COOP_SYNC_S6_OBSERVE=1` the bridge log has the `sync_s6 observe` line, without them none — the
bridge flags take effect in the real process. DLL flags need the game: the candidate script records the
DLL's `sync_*` enabled lines per run (`flags.txt`).

### Candidate package (outside git)

`~/Descargas/LARP-Beta5-Pulido-local`: binaries from `25c9974` (refreshed to `f4809ae` after block 6) (DLL + Linux client/server/launcher with
Direct), `SHA256SUMS.txt`, `BUILD-COMMIT.txt`, `prueba-pulido.sh` (`--check` preflight; modes `control`,
`s0`, `s1`, `s3`, `b`, `oriented`, `hold`, `combined`; DLL flags exported to the game, bridge flags given to
the guest client only; refuses flags inherited from the shell), Spanish guide `GUIA-PRUEBA.md`
(2-minute and ~1-hour runs). Version string unchanged (`2.0.0-beta.4.6`): identity = DLL hash + commit.
`prueba-pulido.sh --check` -> OK.

### Flags (all off by default; control = none)

| flag | where | block |
|---|---|---|
| `LARP_COOP_SYNC_S0` | DLL | observation (S0/S3/S5) |
| `LARP_COOP_SYNC_S1_CASCADE_GUARD` | DLL | S1 |
| `LARP_COOP_SYNC_S3_OCCUPANT_GUARD` | DLL | S3 |
| `LARP_COOP_SYNC_ORIENTED_CLEARANCE` | DLL | Pulido 3 |
| `LARP_COOP_SYNC_OCCUPANT_HOLD` | DLL | Pulido 4 |
| `LARP_COOP_SYNC_B_VEHICLES` | guest bridge | Pulido 2 |
| `LARP_COOP_SYNC_S6_OBSERVE` | guest bridge | observation (S6) |

Default-on changes in this round: packet-ordered global cache (client, Pulido 1b) and the S4 identity
re-sends (server). Not validated in game; a second human and one real hour remain pending.

### Final regression (commit `52bde83`)

- `cargo test --offline --locked --workspace`: 879 passed, 0 failed (includes the loopback process suites).
- `cargo clippy --workspace --all-targets` Linux: 0 warnings; MSVC workspace: 0 warnings.
- Windows unit tests under Wine (isolated prefix `target/wineprefix`): 562 passed, 0 failed.
- Not run: game, `test-wine.sh` network/packaging part, real WAN, router.

### Resume point

Next steps need the game or a person: run `GUIA-PRUEBA.md` in the candidate folder (modes in order),
then compare `control` with each flag using the per-run `flags.txt`, `sync-lines.log`, `s6-observe.log`
and `report.md`. Remaining offline ideas (not started): owner loss beyond 77 s for new owners, zone
crossings, late reconnection, memory stability over long runs.

## 6. Flag matrix, return to control, owner loss beyond 77 s

### 6a. Flag matrix on the rotation model (sim)

`s5_model::tests::pulido_flag_matrix_control_isolated_combined_and_return` — the model now admits in the
shipped gate's order (band, then approach urgency) and has census churn (one driving vehicle leaves and
re-enters every 2 s, as the replay's 135–167 registered vehicles did). 10 simulated minutes:

| counter hypothesis | control | S1 guard | occupied 1/3 (what S3 protects) | combined |
|---|---|---|---|---|
| healthy | live 77, 0 demotions | 77, 0 | 77, 0 | 77, 0 |
| not lowered | live 16, 35 demotions | 16, 3 | 17, 34 | 17, 3 |

Return to control reproduces control exactly (asserted).

**Correction of the earlier model reading (S5.1, Beta 5):** with admission in the gate's order and churn,
a counter that is not lowered loses mirrors on **every removal** (normal despawns too), not only on
demotions. The S1 guard cuts demotions ~10x but does not keep the mirrors (16 vs 16): it bounds rotation
losses, it is not a fix. The earlier "guard keeps 67 of 77" came from a model whose admission order
differed from the gate and had no churn; superseded. A healthy counter shows no loss at all, so the live
census (S0/S5: `gap`, `released_confirmed`, `release_pending`) remains the deciding evidence.
Tests updated accordingly (`cascade_guard_cuts_demotions_but_cannot_fix_a_counter_that_is_not_lowered`,
`occupied_vehicles_are_never_demoted` now under a healthy counter).

Flags without an offline model: `oriented` (warp clearance) and `hold` (occupants) act on engine state;
their decisions are unit-tested (`pulido_oriented_clearance_*`, `occupant_hold_*`) and the candidate's
`oriented` / `hold` / `combined` modes exercise them in game. `b` is compared on the same traces in
block 2 (control vs B'); combined = B' + the default ordered cache (the cache does not change those traces).

### 6b. Return to control (bridge)

`client::tests::pulido_b_vehicles_return_to_control_is_immediate`: B' on for the middle third of a
jittered stream, then off — every step with the flag off writes exactly the RC5 sample (no residual
offset), and the output did change while on.

### 6c. New owner stale after more than 77 s — fixed

- Red: `new_owner_recovers_after_a_blackout_longer_than_all_spaced_refreshes` (90 s blackout right after
  the handover, then a clean link) never converged: the five spaced refreshes end at +77 s.
- Fix (`coop-server/src/global_pop.rs`): after the spaced steps the new owner keeps one identity refresh
  every `OWNER_REFRESH_TAIL_MS` (60 s) while it still owns the entity (stops when ownership moves away;
  per-recipient cap 4,096; steady budget, 26 entities per page). Green: recovered at 137 s (77 + 60).
- Cost: about one identity page per 26 owned entities per minute per owner.
- Rollback: restore the removal after the last step.

### Regression after block 6 (commit `f4809ae`)

882 workspace tests passed (0 failed), clippy Linux and MSVC 0 warnings, Wine isolated 563 passed,
release builds OK. Candidate refreshed to `f4809ae` (previous binaries kept in `control-25c9974/`),
`prueba-pulido.sh --check` OK.

Still pending (needs the game / a person): the candidate's modes in game, one real hour in the city and
a session with a second human. Nothing here is validated in game.

### Extra: late reconnection and bounded cache memory (sim)

`pulido_late_reconnect_after_20_min_churn_and_bounded_cache`: 400 live vehicles, 20 simulated minutes
of churn (2,425 ids born, deaths, id reuse with new generations, owner changes), 5 % loss. The connected
cache peaked at 401 entries for a live set of 400 (no dead ids accumulate); a recipient that left at the
start and returned at the end reached full id + generation + owner parity in 660 ms. Logs stay bounded by
design: `sync_s0/s3/s5` once per second, `sync_s6` every 10 s, `sync_s1` at most every 10 s.

Not done offline (needs the game): zone crossings with real cell owners, animation regressions, physics
reproduction between processes with real bodies.
