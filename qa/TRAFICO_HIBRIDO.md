> Historical prototype notes. RC7 enables hybrid playback by default. See [current defaults, results and rollback](RC7_SYNC.md).

# Hybrid remote traffic prototype

Branch `traffic-hybrid` (worktree `.traffic-hybrid`, created at `0e64db7`). Local commits only.
Wire 30 and IPC 28 unchanged. Nothing here was validated in game.

## 1. Control and the two real runs

- **Behaviour control.** The control is Trajectory `9a2c89e` (`LARP_COOP_SYNC_KINEMATIC_HOLD` +
  `LARP_COOP_SYNC_TRAJECTORY`). I checked by diff `9a2c89e..0e64db7` (DLL `win/world.rs`) that,
  with the Continuity flags off, the current code behaves the same:
  - every replaced line falls back to the old constant or order (`STALL_FOLLOW_MAX_STEP_M`,
    `PROGRESS_RETRY_MS`, `seat_orders(.., false)` = stand-still, then seat as before);
  - every added native (`GET_ENTITY_SPEED`, `GET_ENTITY_ROTATION`, `IS_VEHICLE_ON_ALL_WHEELS`,
    `CLEAR_PED_TASKS`) runs only under its flag.

  The Continuity HUD (bot phase events) is kept.
- **The two runs.** `run-candidato-20261220-150638` (Trajectory) and `run-combinado-20261220-155243`
  (Continuity combined). Both replay the same saved capture; the trace SHA-256 is identical.

  Per life (owner-local id via `pop_map`, vehicle kind from the capture):

  | run | warps | boats | road | road < 120 m | road ids |
  |---|---:|---:|---:|---:|---:|
  | Trajectory | 10 | 9 | 1 | 1 | 1 |
  | combined | 21 | 8 | 13 | 10 | 12 |

  Stalls fell from 240 to 203, so no single number decides. Several combined road warps have a
  **stopped** target and 35-82 m gaps.
- **Probable cause (code reading, not proven in game).** The smoothing probe does not judge slow
  targets: it returns "physics fine" and resets the backoff. The progress watch needs 3 m of target
  movement, so it does not fire either. A dead body next to a stopped target therefore stays in
  physics until the warp rule fires. The slower catch-up (target speed + 6 m/s) also leaves larger
  gaps when the target brakes.
- **Sampling limits.** This is one run per mode. Stalls are counted per window. The warp cause
  `lag` is residual.
- **Decisions and fixes.** Combined must not be the default. The report bug that printed
  "esperado NO" for `combinado` is fixed in the hybrid package report: the expectation follows the
  mode. A run folder of the combined test still held the local session key (the terminal was
  probably closed before the exit trap ran). The hybrid package removes it as soon as the bot
  wrapper returns, and its cleanup also runs on HUP, INT and TERM.

## 2. Precedents (what they really do)

| project | what remote traffic gets | limits |
|---|---|---|
| ref-rdr2-coop `MirrorWorld.cs` | copies near players, velocity glide plus snaps | no kinematic playback, no handover; ground not loaded is rate-limited only |
| ref-gta6-coop `world.rs` | player stand-ins only; each game keeps its own traffic | no city traffic sync |
| ref-sixm | ambient traffic switched off | none |
| FiveM OneSync (design docs read earlier) | the game's own network clone and blender with owner simulation | built on the engine netcode, which this build lacks; not a precedent for a mod-level replacement |

No local precedent synchronises a whole city's traffic from a mod. The hybrid is new here and is
judged only on this project's evidence.

## 3. The prototype (`LARP_COOP_SYNC_HYBRID`, off by default)

- **Pure logic.** `crates/larp-coop-dll/src/hybrid.rs`: one exclusive arbiter per entity and tick
  decides who writes the body.
  - **Kinematic:** the body is frozen and placed on the owner's trajectory.
  - **Physics:** the existing Trajectory controller.

  They never write the same tick.
- **Trajectory source.** The bridge slot (already interpolated from genuine samples, 100 ms
  buffer). The arbiter only adds the same 25 ms intra-tick lead the smoother uses, so there is no
  double prediction and no future data.
  - Per-tick step cap = (declared speed or real slot advance, whichever is larger) + 6 m/s.
  - Swept path checked before every placement; if blocked, the body holds.
  - Upstream jumps (> 25 m) give one destination-checked teleport.
  - A **moving** vehicle with a genuine sample older than 1.5 s holds (`slot.age_ms`).
  - Parked vehicles are never stale.
  - Identity (`net_id`, generation) changes reset the history.
- **Physics handover** (anticipated, with hysteresis).
  - Triggers: time to closest approach under 2 s within 4.5 m, a local body within 14 m, the
    player using or entering the vehicle (`GET_VEHICLE_PED_IS_USING`, two-cell form as elsewhere in
    the build), or damage by the player.
  - Physics only when ground collision is loaded; otherwise the body holds frozen (brake, never
    drop).
  - On entry: unfreeze, a settled collision gate, one velocity write (the trajectory's velocity).
  - Back to kinematic only after 3 s minimum, beyond 24 m, no predicted contact within 4 s, and
    the body within 2 m of the trajectory.
  - Leaving the hybrid path (flag off, ineligible) hands a frozen body to the collision gate, which
    releases it when ground is loaded: nothing stays frozen.
- **Scope.** Remote ambient ground vehicles only (kind Ambient, verified wheeled, ground or bike,
  not afloat). Shared, local, police, mission vehicles, boats and aircraft keep the control path.
  Passengers and terrain are untouched (Trajectory behaviour).
- **Risk bodies.** Only local bodies (the local player, whose position covers their vehicle) and
  nearby non-remote bodies. Two remote bodies on their owners' trajectories were already resolved
  by the owner's physics. A first version that counted remote proximity put almost everything in
  physics (9 248 s of physics vs 113 s after the fix); that version was discarded.
- **Logging.** `sync_hybrid to_physics|to_kinematic|reset_* id= min_dist= ttc=` (first 600).
- **Unit tests** (`hybrid::tests`, 9):
  - far kinematic follow without snaps;
  - head-on hand-over with the trajectory velocity;
  - crossing vs adjacent lane vs deck above;
  - no ground means hold;
  - hysteresis, minimum time and rejoin only on track;
  - identity, owner, jump and stale resets, with parked never stale;
  - player entering or damage always hands over;
  - a slot faster than its declared velocity;
  - 30/60/144 fps giving the same path.

## 4. Paired comparison (same capture, same clock and demand)

Slots reproduced with the real sender scheduler and receiver interpolator from `captura/`, clean
and with 5 % loss and 0-80 ms jitter. The DLL stage uses the real smoother, pacer and arbiter. The
engine is modelled (actuator alive, or no effect beyond 100 m or 60 m; collision always loaded;
first-order lag). The local player stands at the capture point. Vehicle kinds come from the
capture, so eligibility matches the DLL. These are not in-game numbers.

== tray/slots.txt
| actuator model | variant | warps | warps/veh-min | err p95/max <50 (m) | 50-120 | >120 | visible stops <50/50-120/>120 | handovers | handover step max (m) | physics s | overlap frames | max step (m) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| ideal | control (Trajectory) | 3 | 0.01 | 3.1/12.5 | 3.0/9.7 | 9.8/155.6 | 0/0/0 | 0 | 0.0 | 0 | 750 | 1.8 |
| ideal | Continuity smoothing | 3 | 0.01 | 3.1/12.5 | 3.0/9.7 | 9.8/155.6 | 0/0/0 | 0 | 0.0 | 0 | 708 | 1.8 |
| ideal | hybrid | 3 | 0.01 | 2.2/6.8 | 1.8/5.0 | 8.4/155.6 | 0/0/0 | 34 | 0.0 | 113 | 124 | 1.8 |
| no effect beyond 100 m | control (Trajectory) | 35 | 0.17 | 3.1/12.5 | 3.6/25.6 | 40.8/437.2 | 0/47/848 | 0 | 0.0 | 0 | 3223 | 0.6 |
| no effect beyond 100 m | Continuity smoothing | 0 | 0.00 | 3.1/12.5 | 3.1/25.9 | 99.7/4445.9 | 0/23/238 | 0 | 0.0 | 0 | 731 | 0.6 |
| no effect beyond 100 m | hybrid | 35 | 0.17 | 2.2/6.8 | 1.8/5.0 | 40.8/437.2 | 0/0/291 | 34 | 0.0 | 113 | 120 | 1.3 |
| no effect beyond 60 m | control (Trajectory) | 35 | 0.17 | 3.2/13.6 | 4.5/27.6 | 40.8/437.2 | 0/100/857 | 0 | 0.0 | 0 | 3290 | 0.6 |
| no effect beyond 60 m | Continuity smoothing | 0 | 0.00 | 3.2/12.5 | 3.2/32.8 | 99.7/4445.9 | 0/25/234 | 0 | 0.0 | 0 | 1082 | 0.6 |
| no effect beyond 60 m | hybrid | 35 | 0.17 | 2.2/6.8 | 1.8/5.0 | 40.8/437.2 | 0/0/291 | 34 | 0.0 | 113 | 120 | 1.3 |
== cont/slots_lossy.txt
| actuator model | variant | warps | warps/veh-min | err p95/max <50 (m) | 50-120 | >120 | visible stops <50/50-120/>120 | handovers | handover step max (m) | physics s | overlap frames | max step (m) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| ideal | control (Trajectory) | 4 | 0.02 | 3.4/13.8 | 3.9/12.2 | 12.1/178.8 | 0/0/0 | 0 | 0.0 | 0 | 986 | 1.8 |
| ideal | Continuity smoothing | 4 | 0.02 | 3.4/13.8 | 3.9/12.2 | 12.1/178.8 | 0/0/0 | 0 | 0.0 | 0 | 939 | 1.8 |
| ideal | hybrid | 4 | 0.02 | 2.7/7.5 | 2.3/15.9 | 10.2/178.8 | 0/0/0 | 34 | 0.0 | 113 | 181 | 3.1 |
| no effect beyond 100 m | control (Trajectory) | 38 | 0.19 | 3.6/13.8 | 4.2/27.2 | 41.5/457.4 | 0/36/713 | 0 | 0.0 | 0 | 2536 | 0.6 |
| no effect beyond 100 m | Continuity smoothing | 1 | 0.00 | 3.5/21.3 | 4.1/27.9 | 122.2/4540.5 | 0/22/217 | 0 | 0.0 | 0 | 814 | 0.6 |
| no effect beyond 100 m | hybrid | 38 | 0.19 | 2.7/7.5 | 2.3/15.9 | 41.5/457.4 | 0/0/270 | 34 | 0.0 | 113 | 169 | 3.1 |
| no effect beyond 60 m | control (Trajectory) | 38 | 0.19 | 3.7/14.1 | 5.0/29.1 | 41.5/457.4 | 0/75/713 | 0 | 0.0 | 0 | 2680 | 0.6 |
| no effect beyond 60 m | Continuity smoothing | 1 | 0.00 | 3.7/21.3 | 4.4/27.9 | 122.2/4540.5 | 0/24/214 | 0 | 0.0 | 0 | 1188 | 0.6 |
| no effect beyond 60 m | hybrid | 38 | 0.19 | 2.7/7.5 | 2.3/15.9 | 41.5/457.4 | 0/0/270 | 34 | 0.0 | 113 | 169 | 3.1 |

Reading:
- **Near and mid range.** Error p95 falls from 3.1 to 2.2 m (< 50 m) and from 3.0 to 1.8 m (50-120 m).
  With a dead actuator the 50-120 m visible stops go from 47-100 to 0.
- **Overlaps the owner's world does not have.** These are the pass-through proxy: 750 -> 124
  (actuator alive) and 3 223 -> 120 (dead actuator).
- **Handovers.** 34 handovers with a maximum handover step of 0.0 m, and 113 s total in physics.
- **Unchanged.** Warps that remain under a dead actuator are boats and aircraft, which are not
  eligible and behave exactly as control.
- **Discard criteria.** Not met in this model: near continuity is not worse, there is no jump at
  transfer, no extra overlaps, no coverage loss, and no identity duplication (one arbiter state
  per mirror).

Not demonstrated:
- whether `SET_ENTITY_COORDS_NO_OFFSET` on dozens of frozen vehicles every frame looks right and
  is cheap in this build;
- whether frozen kinematic bodies interact acceptably with a player who touches them before the
  handover fires;
- how remote bodies of other players' vehicles should count (only the local player and positions
  are used);
- the real cost per frame. The arbiter itself is constant time per vehicle, with one risk pass over
  the local bodies.

## 5. How to go back

The prototype is behind `LARP_COOP_SYNC_HYBRID`; without it the branch behaves as control.
The package defaults to control. `git revert` of the hybrid commits removes it entirely.

## 6. Handoff verification · 2026-12-20

Local candidate: `~/Descargas/LARP-Hibrido-local`, binaries from `3089c00`.
The capture SHA-256 is `8df3d19bcb31d126ec9cfeb56b63bcf0c1968bc1b26e5940d95804c19d83a9ab`,
identical to the Trajectory package. Recorded regression logs report Linux 921 passed,
7 ignored and Wine 592 passed, 4 ignored, including the Windows join script loopback smoke test.
These are the earlier build logs, not another full run.

### Mutation checks

Repeated independently on temporary copies of `crates/larp-coop-dll/src/hybrid.rs` with
`rustc --edition=2024 --test` and the same three-float Vec3 alias. Clean baseline 10/10.
Each row changes one condition and starts from the clean baseline.

| Deliberate defect | Tests failing out of 10 |
|---|---:|
| Never transfer to physics | 4 |
| Transfer without loaded ground | 1 |
| Remove minimum physics time and on-track rejoin checks | 1 |
| Remove displacement cap | 1 |
| Treat stationary samples as stale | 1 |
| Ignore actual slot advance | 1 |
| Ignore replacement of an existing identity | 1 |

All seven mutations were detected. This checks the arbiter in isolation, not native side effects.

### Final package

- Ran `./prueba-hibrido.sh --check` and verified the manifest.
- Ran `--simular` in the final folder. Terminal output showed FIN for normal, and FALLO with distinct
  causes for watchdog abort, spatial drift rejection and a dead process. Desktop notifications were
  suppressed during the test. Actual fullscreen visibility is still unverified.
- Ran `--ensayo control` and `--ensayo hibrido`. Both ran twice with separate output folders,
  reached FIN, selected repeat on the first pass and exit on the second.
- `qa/comparar-hibrido.py` is also in the package. Run `./comparar-hibrido.py` there to launch
  control and hybrid sequentially, or use `--leer CONTROL_DIR HYBRID_DIR` to compare existing runs.
  Fixture tests used a copy of the previous Trajectory result, with a synthetic hybrid marker for
  parser validation only. Dry run, abort, crash, different trace and missing hybrid marker were rejected.
  Totals include boats. Physics stall logs do not measure all kinematic pauses.

### Pending

Two new live runs with the operator on foot near (-415, 1376), within 15 m, and visual inspection
of handovers, clipping and contact. Do not start a second game while Arma is active. The game mount
is read-only in the supervisor sandbox. No live result or deployment decision follows from this report.
