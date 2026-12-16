# Hotfix `2.0.0-beta.3.1` — Live Secondary (`Mirror` Mode) `mirror-host` QA Report

- **Build under test:** `2.0.0-beta.3.1` (protocol `v28`, IPC `v27` / `LARPC27`, `309_952` B, `PopProfile::Full = 4`), running from the isolated hotfix bundle:
  - Live DLL: `larp_coop.dll 2.0.0-beta.3.1` (SHA-256 `e456d80638...`, `299/299` natives, target binary `1.0.2.1`, BLAKE3 `b99f876b74d4a77f`).
  - Private Linux runnable bundle: `coop-server 2.0.0-beta.3.1` + `coop-client 2.0.0-beta.3.1` (`127.0.0.1:27060`, `tick=30Hz`, `pop=full`, launcher INI `mode=host_play`, `role=secondary`).
- **Companion reports:** [`HOTFIX.md`](HOTFIX.md) (DLL fail-closed vehicle control & packaging), [`HOTFIX_NETWORK.md`](HOTFIX_NETWORK.md) (capability-based authority), [`HOTFIX_LIVE.md`](HOTFIX_LIVE.md) (Primary live QA Runs #1 & #2), and [`HOTFIX_OBSERVER.md`](HOTFIX_OBSERVER.md) (`Story`/`Wanted` passive observer & read-only host IPC evaluation).
- **Constraints honored:** Strictly 1 live Secondary game instance (never launched or closed by QA), 1 temporary Primary bot (`QABot`) on an isolated `0700` temp IPC with stdin-only secret delivery, zero edits to production crates/dist/saves/INI, zero writes to the live game IPC, and complete cleanup of temporary bot processes.
- **Outcome:** **PASS (`rc = 0`, `0` crashes, `Owner -> Mirror -> Owner -> Solo` transitions completed cleanly, `4/4` mirrored peds + `2/2` mirrored vehicles live in engine, `Wanted 0 -> 2 -> 0` verified and cleanly cleared to `0` at completion).**

---

## 1. Pre-Flight, Role Topology & Code Audit Findings

Before launching the live trial, `qa/run_free_roam_bot.py`, `qa/one_game.py`, `crates/coop-client/src/bridge.rs`, `crates/coop-server/src/wanted.rs`, and `crates/larp-coop-dll/src/win/fight.rs` were audited and verified via `tmp-qa/run_mirror_host_qa.py --mode prepare-check` (zero live IPC or network contact):

| Audit Item | Verified Behavior | Practical Implication |
| --- | --- | --- |
| Preflight & CLI (`run_free_roam_bot.py`) | `"mirror-host"` enforces `duration >= 26` (`30 s` valid), `game_role == "secondary"`, `bot_role == "primary"`, `Attached`, `local.valid`, free roam (`in_mission=false`, `in_cutscene=false`, `story.phase=Idle`), `remote_count == 0`, advancing heartbeats, loopback server (`127.0.0.1:27060`), stdin-only secret. | Matches the user's Secondary session cleanly (`assign_role` grants `Secondary` to player `#1` and `Primary` to `QABot` `#2` with zero role swap). |
| Origin anchoring (`one_game.py:872` + `bridge.rs:527`) | `one_game.py` passes the live Secondary game's exact `local.pos` (`[1651.19, 2254.27, 3.19]`) as `--origin`. Inside `bridge.rs`, `mirror-host` keeps `origin` static for the `30 s` window. | All mirrored traffic/peds/cop spawn directly beside the Secondary player on open ground; player stays near start during the `30 s` trial. |
| `sim_owner` & `Mirror` transition (`bridge/qa.rs:591`) | `claims_sim_owner("mirror-host") == true`: bot submits `ACTION_CLAIM_SIM_OWNER(1)` on connect and releases `ACTION_CLAIM_SIM_OWNER(0)` on drop. | Forces a clean live `Solo/Owner -> Mirror -> Owner -> Solo` lifecycle on the Secondary game without stealing authority via pool pressure. |
| **`Wanted = 0` cleanup caveat (`bridge.rs:622–624` + `wanted.rs:83`)** | At `t = 23.0 s`, unmodified `bridge.rs` sets `local.wanted_level = 0` at `party_epoch` (`WantedReport(0, 2)`), **not** an explicit party clear (`epoch = 0`). Because a real live game still has active 2-star cops (`reports[secondary] = Some(2)`), `WantedBook::recompute` computes `max(0, 2) = 2`, leaving wanted elevated past `t = 23 s`. | Confirmed live (`t = 23.0..24.5 s` remained at `party_wanted = 2`). Enabling `--bot-clear-wanted-at-23s` waits until `t >= 24.5 s` and submits `coop-client bridge --ipc <peer_ipc> heal` strictly on the **bot's own temporary IPC** (never writing `<game_ipc>`), triggering `WantedReport(0, 0)` so the server broadcasts `WantedLevel(0, ep+1)` and clears the live Secondary game cleanly to `wanted = 0`. |

---

## 2. Live `mirror-host` (`30 s`) Execution Timeline & Results

- **Location:** cell `(12, 17)`, origin `[1651.19, 2254.27, 3.19]` (`Z = 3.19 m`, open ground), pre-trial `ped_pool = 51%`, `veh_pool = 53%`, `script_veh = 3/100`, `party_wanted = 0`, `local_wanted = 0`.
- **Preflight & `>= 10.5 s` continuous gate:** **PASS** (`LARPC27` v27, `Attached`, `role="secondary"`, `pop_profile=4`, `remote_count=0`, `game_hb` advancing).

| Elapsed (`t`) | Zone / Role State | Mirrored Entities Live | Wanted (`party` / `local`) | Verified DLL / Server Evidence |
| --- | --- | --- | --- | --- |
| `0.0 s` | `Solo` (`zrole=0`, `owner=#1`, `ep=1`) | `0` peds / `0` vehs | `0` / `0` | Baseline: `ped_pool=54%`, `veh_pool=53%`, `script_veh=3/100`. |
| `0.5 s` | **`Mirror` (`zrole=2`, `owner=#2`, `ep=2`)** | `2` peds / `1` veh (`stand_ins=1`) | `0` / `0` | `player #2 sim-owner -> true`; `local ambient population off`; `local duplicate random cops suppressed`; `QABot` stand-in spawned (`vis=Some(true)`). |
| `1.0 s` | **`Mirror` (`zrole=2`, `owner=#2`, `ep=2`)** | **`4/4` peds** (3 ambient + 1 cop) / **`2/2` vehs** (moving coupe + parked sedan) | `0` / `0` | `full_pop (mirror): vehs reg=2 mat=2 pend=0 | peds reg=4 mat=4 pend=0 | police=1/1 | defer=0`. At `t=3.5 s`, `Pop VehicleDamage` sent for mirrored vehicle `#2`. |
| `14.6 s` | `Mirror` (`ep=2`) | `4/4` peds / `2/2` vehs | **`2` / `2`** | Ambient sweeper cleanly drained local pools (`ped_pool 54% -> 2%`, `veh_pool 53% -> 11%`, `0` unremovable). Server `party wanted level -> 2 (epoch 2)`; DLL `wanted: raised to the party's level 2 (epoch 2)` (Cop `#104` hostile). |
| `23.0 .. 24.5 s` | `Mirror` (`ep=2`) | `4/4` peds / `2/2` vehs | `2` / `2` (pinned `1.5 s` after `bridge.rs` `WantedReport(0, 2)`) | Confirmed live that natural `WantedReport(0, 2)` from the bot alone does not clear active 2-star cops on a real game. At `t=24.5 s`, wrapper issued `bridge --ipc <peer_ipc> heal` strictly on the bot IPC (`bot_clear_sent=true`). |
| `25.1 s` | `Mirror` (`ep=2`) | `4/4` peds / `2/2` vehs | **`0` / `0`** | Server `party wanted level -> 0 (epoch 3)`; DLL **`wanted: the party is clear (epoch 3)`** (`ClearPlayerWantedLevel` executed cleanly). |
| `30.0 s` (end) | **`Mirror -> Owner -> Solo` (`owner=#1`, `ep=3 -> 4`)** | `despawn_explicit_total=6` (`0` orphans) | **`0` / `0`** | `player #2 sim-owner -> false`; `zone (12,17) owner Some(2) -> #1 (RealPlayerPriority, ep=3)`; DLL **`full_pop: adopted 2 vehicles and 4 peds in place (Mirror -> Owner)`**; `local ambient population restored`; `native police dispatch restored`; `QABot` left cleanly (`ep=4`, `solo=true`). |

---

## 3. Observer Scorecard (`qa/one_game.py`) & Post-Run Verification

| Metric | Result | Exact Value |
| --- | --- | --- |
| Overall `one_game.py` verdict | **PASS (`rc = 0`)** | `samples = 119` (`29.794 s`), observed all `8` markers: `clear`, `initial-presence`, `motion`, `nearby`, `stand-in`, `traffic`, `turn`, `wanted`. |
| Presence & continuity | **100% after startup (`0` gaps)** | `remote`: `119/119` (`0.0 s` startup); `stand_in` / `nearby` / `follow` / `mirror_net`: `118/119` (`0.255 s` startup); `mirror_live`: `117/119` (`0.508 s` startup, `29.286 s` continuous). `0` disconnects, `0` orphan stand-ins, `0` seat conflicts. |
| Ambient sweeper during Mirror window | **PASS (`0` crashes)** | `2,519` local ambient entities queued, `0` unremovable, `56` deduped; `create_failures_total = 0`, `g2c_dropped = 0`, `c2g_dropped = 0`. |
| Crash log & leftover bots | **PASS** | `crash_log_changed = false` (`5,912` B untouched from pre-hotfix `2.0.0-beta.3`); `0` leftover QA bot processes. |
| Post-run live state (`t + 1.5 s`) | **PASS (clean `wanted = 0`)** | `attach = Attached`, `role = secondary`, `owner_id = 1`, `is_owner = true`, `solo = true`, `remote_count = 0`, `stand_ins = 0`, **`party_wanted = 0`**, **`local_wanted = 0`**, `rtt avg=2ms/max=5ms`. |

---

## 4. Honest Boundaries & Follow-Up Notes

1. **What this trial proved live on `2.0.0-beta.3.1`:** Real live Secondary `Mirror` mode (`4` mirrored peds incl. 1 armed police officer + `2` mirrored ground vehicles incl. damaged sedan), ambient population suppression + restoration (`2,519` swept, `0` unremovable), **`Mirror -> Owner` in-place adoption (`adopted 2 vehicles and 4 peds in place`)** with `0` crashes, and full `Wanted 0 -> 2 -> 0` sync on a real Secondary engine.
2. **Scoped difference vs. Session #1's pre-hotfix crash (`64`-vehicle dense `Owner -> Mirror`):** In `2.0.0-beta.3.1`, transitioning to a synthetic `sim_owner` (`has_real_engine == false`) skips the `2.5 s` adoption grace intentionally (sweeping local entities cleanly instead of echoing them back as ghosts, per [`HOTFIX_NETWORK.md`](HOTFIX_NETWORK.md)). Full dense-city `Owner -> Mirror` in-place adoption between two real game engines remains verified by the `4` DLL unit regressions (`336/336` Linux, `344/344` Wine MSVC) and the release `.text` audit (`0` `SetVehicleSteerBias` instructions, [`HOTFIX.md`](HOTFIX.md)).
3. **Upstream `qa-peer` `mirror-host` wanted-clear improvement candidate (future, not modified here):** Sending an explicit `CMD_HEAL_CLEAR_WANTED` (`WantedReport(0, 0)`) inside `bridge.rs` at `t = 23.0 s` (instead of `WantedReport(0, party_epoch)`) would let unmodified `run_free_roam_bot.py --scenario mirror-host` pass against a live Secondary game without needing an external bot-side `heal` trigger.
4. **Visual verification boundary:** Telemetry confirms `4/4` mirrored peds, `2/2` mirrored vehicles, `vis=Some(true)` on `QABot`, and `2 -> 0` native wanted clear, but human visual confirmation on screen is still the check for smooth traffic movement, visible vehicle damage on sedan `#2`, and peaceful-then-hostile-then-calm cop `#104` behavior.
