# Hotfix `2.0.0-beta.3.1` — Live Secondary `mirror-host` (`180 s` Extended Soak) QA Report

- **Build under test:** `2.0.0-beta.3.1` (protocol `v28`, IPC `v27` / `LARPC27`, `309_952` B, `PopProfile::Full = 4`), running from the private Linux bundle (`coop-server`/`coop-client` `2.0.0-beta.3.1`, `127.0.0.1:27060`) and live DLL `larp_coop.dll 2.0.0-beta.3.1` (SHA-256 `e456d80638...`).
- **Companion 30 s report (preserved untouched):** [`HOTFIX_MIRROR_LIVE.md`](HOTFIX_MIRROR_LIVE.md).
- **Location & preflight:** Cell `(12, 17)`, origin `[1651.69, 2254.43, 3.21]` (`Z = 3.21 m`), `Attached`, `role = secondary`, `remote_count = 0`, `party_wanted = 0`, `local_wanted = 0`, `ped_pool = 50%`, `veh_pool = 45%`, `script_veh = 6/100`, `>= 10.5 s` continuous gate passed.
- **Outcome:** **PASS (`rc = 0`, `179.567 s` continuous, `712/712` frames at `100.00%` coverage across all 6 trackers, `0` drops, `0` crashes, `wanted = 0` clean on exit, `0` leftover bots).**

---

## 1. Exact Timing Breakdown (Join -> Mirror -> `2/2` / `4/4` / `1/1` -> Wanted -> Exit)

| Milestone | Exact Timing (from Join) | Verified Evidence (IPC + DLL + Server Logs) |
| --- | ---: | --- |
| Primary bot join (`QABot #2`) | `0.00 s` (`424.693 s`) | `player #2 'QABot' joined as primary`, `player #2 sim-owner -> true`, `zone (12,17) owner Some(1) -> #2 (Initial, ep=5)`. |
| `Mirror` mode engaged | **`0.31 s`** (`425.001 s`) | `phase4: local ambient population off`; `local duplicate random cops suppressed`. |
| `QABot` stand-in spawned | **`0.35 s`** (`425.038 s`) | `stand-in spawned (RoleOverride, dress AppliedPicked, vis Some(true))` at `[1659.2, 2256.4, 3.2]`. |
| Full mirrored census (`2/2` vehs, `4/4` peds, `1/1` police) live | **`<= 0.50 s`** (first `0.5 s` poll; `0.0 s` observer startup delay) | `live_p=4`, `live_v=2`, `stand_ins=1`, `ped_pool 48%`, `veh_pool 37%`, `script_veh 8/100`. Warm models from the prior 30 s run cut materialization from `1.0 s` down to `<= 0.50 s`. |
| `Pop VehicleDamage` on mirrored sedan `#2` | `3.5 s` | Sent cleanly; `0` create failures. |
| Wanted `0 -> 2` (`Cop #104` hostile) | `14.30 s` (`438.991 s`, `t=14.56 s` IPC) | Server `party wanted level -> 2 (epoch 4)`; DLL `wanted: raised to the party's level 2 (epoch 4)` (`party_wanted=2`, `local_wanted=2`). |
| Wanted clear `2 -> 0` (bot-side explicit `heal` at `t=24.5 s`) | `24.86 s` (`449.556 s`, `t=25.12 s` IPC) | Confirmed again that unmodified `bridge.rs` `WantedReport(0, 4)` at `t=23.0 s` remained pinned for `1.5 s` until `bot_clear_sent=true` (`bridge --ipc <peer_ipc> heal` -> `WantedReport(0, 0)`). Server `party wanted level -> 0 (epoch 5)`; DLL `wanted: the party is clear (epoch 5)`. Remained `0` for the remaining `155 s`. |
| Sustained `180 s` Mirror stability | `0.50 .. 180.0 s` (`359` IPC polls, `712` observer frames) | **`0` ped drops (`min_p = 4`), `0` vehicle drops (`min_v = 2`)**, `11` consecutive `full_pop (mirror)` logs all `vehs reg=2 mat=2 pend=0 | peds reg=4 mat=4 pend=0 | police=1/1 | defer=0`. |
| Clean exit, `Mirror -> Owner` & ambient restoration | `180.33 s` (`605.027 s`) -> `180.69 s` (`605.386 s`) | `player #2 sim-owner -> false`; `zone (12,17) owner Some(2) -> #1 (RealPlayerPriority, ep=6)`; `despawn_explicit_total: 6 -> 12` (`+6` mirrored entities retired cleanly); `local ambient population restored`; `native police dispatch restored`; `251 ms` later (`605.278 s`) real `full_pop (owner)` scanned **`174` real peds + `3` real vehs + `1` police (`mat=174/3`, `pend=0`, `ovf=0`, `defer=0`)**; `QABot` left cleanly (`ep=7`, `solo=true`). |

---

## 2. Stability, Pool & Observer Metrics (`30 s` Run vs. `180 s` Soak)

| Metric | `30 s` Run (`HOTFIX_MIRROR_LIVE.md`) | `180 s` Soak (This Report) | Notes |
| --- | --- | --- | --- |
| `one_game.py` frames & coverage | `119` frames (`29.794 s`), `mirror_live 117/119` (`0.508 s` startup) | **`712/712` frames (`179.567 s`)**, **`100.00%`** across all `6` trackers (`0.0 s` startup, `0` gaps) | Warm models eliminated startup delay completely. |
| Drops after full `4p/2v/1cop` | `0` | **`0`** (`min_p=4`, `min_v=2` across all `358` Mirror samples) | Zero churn or despawns over 3 full minutes. |
| Stand-in tracking (`health [periodic 10.0m]`) | — | `tps/min=0.00` (`ped=0 stuck=0 veh=0`), `relocs=0`, **`pos_err ped=0.29 m/0.38 m (max 0.4 m, n=408)`** | Sub-40 cm tracking over 180 s with zero teleports. |
| Ambient sweeper (`phase4`) | `2,519` queued, `0` unremovable | `247` log batches (`2,612 -> 27,200` cumulative queued, `0` unremovable, `124` deduped) | Continuous clean suppression across 180 s; pools stayed `ped 3..50%`, `veh 9..45%`, `script_veh <= 8/100`, `frag 4%`, `ref_pool 44% (cur 13..30%)`, `0` `[POOL_WARN]`. |
| Rotation turns & IPC queues | `rotation_turns=3`, `0` drops | `rotation_turns: 3 -> 258`, `g2c_dropped=0`, `c2g_dropped=0`, `create_failures_total=0`, `rtt 2–5 ms` | Zero IPC or spawn pressure. |
| Post-run state & crashes | `wanted=0/0`, `0` crashes, `0` bots | **`party_wanted=0`, `local_wanted=0`, `remote_count=0`, `stand_ins=0`, `0` crashes, `0` bots** | Crash log untouched (`5,912` B from pre-hotfix `2.0.0-beta.3`). |
