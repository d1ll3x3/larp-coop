# Passive Guest Observer Evaluation for `Story` & `Wanted` (`2.0.0-beta.3.1` — Ephemeral Loopback E2E)

- **Question evaluated:** Can police (`Wanted`) and story missions (`Story`) be tested using a passive guest observer bot without modifying production code, touching the live user session/port `27060`, launching a game, or touching campaign saves?
- **Binaries tested:** Unmodified `.local-beta3-hotfix/dist/linux/coop-server` and `.local-beta3-hotfix/dist/linux/coop-client` (`2.0.0-beta.3.1`, Wire `v28`, IPC `v27` / `LARPC27`, `PopProfile::Full = 4`).
- **Isolation:** Strictly ephemeral loopback (`127.0.0.1:44348`, never `27060`), random ephemeral secret, owner-only `0700` temp IPC directory, temporary simulated primary host driver built outside the repository (cleaned up immediately after the run). Zero production edits, zero live-game contact, zero save access.
- **Verdict:** **VIABLE FOR `Story` TELEMETRY (100% passive, zero host interference); PARTIALLY VIABLE FOR `Wanted` WITH ONE CRITICAL SERVER-SIDE CAVEAT** — an unmodified bare `coop-client` receives `0 -> 2` and explicit `2 -> 0` clears, **but pins natural police escape (`2 -> 0`) on the host while connected** because `WantedBook` counts any un-reporting connected peer as still wanted at the current party level.

---

## 1. Does Unmodified `coop-client` Suffice as a Passive Observer?

Launching unmodified `coop-client --server <addr> --secret-stdin --name PassiveObserver --role secondary --ipc <temp.ipc>` with **no attached game** and **no `--fake-pos`** satisfies almost every passive-observer requirement out of the box:

| Requirement | Result | Verified Code & E2E Proof |
| --- | --- | --- |
| Does `--no-save` exist / is save auto-sync touched? | **Not needed (safe)** | `coop-client` has no `--no-save` flag because it **never** reads, writes, or auto-syncs campaign save files (save auto-sync lives strictly inside `coop-launcher`). |
| Does it avoid publishing invalid `[0,0,0]` positions or NPCs? | **PASS** | `client.rs:2325` gates `PlayerState`, `VehicleState`, `WantedReport`, and `LocalPopSnapshot` on `live && loc.valid != 0` (or `--fake-pos`). With no attached game (`attach_state="None"`, `game_heartbeat=0`, `local.valid=false`), it sends **0** positions and **0** NPCs (`host.remotes_with_pos = 0`). |
| Does it avoid inviting players, changing roles, or disrupting zones? | **PASS** | Joined strictly as `secondary` (`world_pop_capable=false`); host kept `assigned_role="primary"`, `owner_id=1`, `is_owner=true`, **`solo=true`**, `pop_epoch=1`, `zone_updates=0`, `role_flips=0`. Because the observer sends no `PlayerState`, the host never spawns a stand-in ped and is not even pulled out of `solo` mode. |
| Does it receive real `Story` and `Wanted` updates in `inspect --json`? | **PASS** | `client.rs:2109`, `1960–1966`, and `3251` write `StorySnapshot` (`ipc.write_story`) and `party_wanted` / `wanted_epoch` (`hdr.party_wanted` + `ipc.write_client`) unconditionally on reliable messages, even with `attach_state="None"`. |
| Does it interfere with natural host police escape (`2 -> 0`)? | **CONFLICT (REAL CAVEAT)** | `coop-server/src/wanted.rs:83` adds every connected player to `WantedBook` (`reports[2] = None`) and evaluates `max(r.unwrap_or(self.party))`. Because the bare observer never sends `WantedReport`, natural host escape (`WantedReport(0, epoch)`) stays **pinned at `2`** until either an explicit clear (`WantedReport(0, 0)`) or observer disconnect! |

---

## 2. End-to-End Ephemeral Loopback Evidence (`127.0.0.1:44348`)

All snapshots below were captured directly via `coop-client inspect --ipc <observer.ipc> --once --json` (and cross-checked against `<host.ipc>` and `server.log`):

### 2.1 Authoritative `Story` Lifecycle Observed Passively (`0` Interference)

| Stage | Host Action (Ephemeral Driver) | Observer `inspect --json` (`attach_state="None"`, `local_valid=false`) | Host Side-Effect Check |
| --- | --- | --- | --- |
| `0` Baseline | Host attached, `flags=0` | `server_connected=true`, `player_id=2`, `role="secondary"`, `story.phase="Idle"`, `host_id=1`, `session_id=1978795736`, `rev=2`, `host_connected=true` | `solo=true`, `owner_id=1`, `remotes_with_pos=0`, `role="primary"` |
| `1` Active | Set `pflag::IN_MISSION` | `story.phase="Active"`, `mission_seq=1`, `attempt_seq=1`, `rev=3`, `objective=null` | `solo=true`, `owner_id=1`, `remotes_with_pos=0` |
| `2` Cutscene | Set `IN_MISSION \| IN_CUTSCENE` | `story.phase="Cutscene"`, `mission_seq=1`, `attempt_seq=1`, `rev=4` | `solo=true`, `owner_id=1` |
| `3` Objective | Clear `IN_CUTSCENE`, push `story_set_objective([1950.5, 2240.25, 4.0])` | `story.phase="Active"`, `rev=6`, **`objective=[1950.5, 2240.25, 4.0]`** | Server logged `SetObjective` `rev=6` |
| `4a` PendingOutcome | Clear `IN_MISSION` | `story.phase="PendingOutcome"`, `rev=7`, `objective=null`, `last_outcome="None"` (never fabricates victory) | — |
| `4b` Retry Armed | Push `story_confirm_retry` | `story.phase="PendingOutcome"`, `rev=8`, **`retry_armed=true`**, **`attempt_seq=2`** | Server logged `ConfirmRetry` `attempt=2` |
| `4c` Retry Active | Re-assert `IN_MISSION` | `story.phase="Active"`, `rev=9`, **`mission_seq=1`**, **`attempt_seq=2`**, `retry_armed=false` | Resumed same mission cleanly |
| `5` Outcome (`Completed`) | Clear `IN_MISSION`, push `story_confirm_complete` | `story.phase="Idle"`, `rev=11`, **`last_outcome="Completed"`**, `last_outcome_mission_seq=1`, `last_outcome_attempt_seq=2` | Server logged `ConfirmComplete` `rev=11` |
| `6` Outcome (`Abandoned`) | Mission 2 `Active -> PendingOutcome -> story_confirm_abandon` | `story.phase="Idle"`, `rev=14`, **`last_outcome="Abandoned"`**, `last_outcome_mission_seq=2`, `last_outcome_attempt_seq=1` | Server logged `ConfirmAbandon` `rev=14` |

### 2.2 Party `Wanted` Lifecycle (`0 -> 2 -> 0`) & Proven Natural-Escape Pin

| Stage | Host / Observer Action | Observer `inspect --json` | Host `inspect --json` | Server Log & Mechanism |
| --- | --- | --- | --- | --- |
| `7a` `0 -> 2` | Host sets `wanted_level=2, wanted_epoch=1` | **`party_wanted=2`**, `party.wanted_epoch=2` (`c2g_len=4`, `c2g_dropped=0`) | `party_wanted=2`, `wanted_epoch=2`, `solo=true` | `party wanted level -> 2 (epoch 2, after player #1)` |
| `7b` Natural escape `2 -> 0` (while observer stays connected) | Host sets `wanted_level=0, wanted_epoch=2` (waited `1.2 s`) | **`party_wanted=2` (PINNED)**, `wanted_epoch=2` | **`party_wanted=2` (PINNED)**, `wanted_epoch=2` | **No server broadcast:** `WantedBook::recompute` treats un-reporting observer `#2` (`None`) as `self.party = 2`. |
| `7c` Explicit clear `2 -> 0` | Host submits `sandbox::CMD_HEAL_CLEAR_WANTED` (`WantedReport(0, 0)`) | **`party_wanted=0`**, `party.wanted_epoch=3` (`c2g_len=5`, `c2g_dropped=0`) | `party_wanted=0`, `wanted_epoch=3`, `solo=true` | `party wanted level -> 0 (epoch 3, after player #1)` (`wanted.rs:65-73` bypasses `recompute`). |
| `8` Unpin on disconnect | Second cycle `0 -> 2` (`epoch=4`), Host reports natural escape `(0, 4)` (pinned at `2`), then Observer disconnects (`Goodbye`) | Disconnected cleanly (`zone_updates=0`, `role_flips=0`, `rtt 2–3 ms`) | Immediately cleared **`party_wanted=2 -> 0`**, `wanted_epoch=4 -> 5`, `remote_count=0` | `WantedBook::remove_player(2)` recomputes `max` over remaining host (`0`). |

### 2.3 Simultaneous `Story` + `Wanted` Reception During an Active Mission (`127.0.0.1:48868`)

A second ephemeral loopback E2E run verified **concurrent** `Story` phase transitions and `Wanted` escalations/clears while the mission remained live (observer started in an empty working directory to confirm zero files/saves created):

| Stage | Simultaneous Host State | Observer `inspect --json` (`attach="None"`, `game_hb=0`, `local_valid=false`, `g2c_len=0`) | Host Invariants & Isolation |
| --- | --- | --- | --- |
| `1` | Mission `Active`, `Wanted=0` | `story.phase="Active"`, `mission=1`, `attempt=1`, `rev=3`, `party_wanted=0 (ep=1)` | `role="primary"`, `owner=1`, `solo=true`, `pop_epoch=1`, `remotes_with_pos=0` |
| `2` | **Raise `Wanted 0 -> 2` DURING `Active`** | `story.phase="Active" (rev=3)` **AND** **`party_wanted=2 (ep=2)`** | `solo=true`, `remotes_with_pos=0` (`Story` rev untouched) |
| `3` | **Enter `Cutscene` WHILE `Wanted=2`** | **`story.phase="Cutscene" (rev=4)`** **AND** **`party_wanted=2 (ep=2)`** | `solo=true`, `remotes_with_pos=0` |
| `4` | **`Active` + `Objective` WHILE `Wanted=2`** | **`story.phase="Active"`, `objective=[1950.5, 2240.25, 4.0]` (`rev=6`)** **AND** **`party_wanted=2 (ep=2)`** | `solo=true`, `remotes_with_pos=0` |
| `5` | Natural escape `2 -> 0` DURING `Active+Objective` | **`party_wanted=2` (PINNED)**; `story.phase="Active"`, `objective` intact (`rev=6`) | Confirms natural-escape pin holds equally during live missions |
| `6` | **Explicit clear `2 -> 0` DURING `Active+Objective`** | **`party_wanted=0 (ep=3)`** **WHILE** **`story.phase="Active"`, `objective=[1950.5, 2240.25, 4.0]` (`rev=6`) stay intact** | Orthogonal channels: clearing wanted never disturbs mission phase or objective |
| `7a` | **`Retry` (`attempt=2`) `Active` + `Wanted 0 -> 3`** | **`story.phase="Active"`, `attempt=2` (`rev=9`)** **AND** **`party_wanted=3 (ep=4)`** | `solo=true`, `remotes_with_pos=0` |
| `7b` | **Explicit clear `3 -> 0` DURING `attempt=2`** | **`party_wanted=0 (ep=5)`** **WHILE** **`story.phase="Active"`, `attempt=2` (`rev=9`) stays intact** | `solo=true`, `remotes_with_pos=0` |
| `8` | **`ConfirmComplete`** | `story.phase="Idle"`, `last_outcome="Completed" (rev=11)`, `party_wanted=0 (ep=5)` | `observer_cwd_files=[]` (`0` files/saves written), `g2c_len=0`, `c2g_dropped=0`, `zone_updates=0`, `role_flips=0`, `rtt 2 ms`, clean `Goodbye` |

---

## 3. Operational Safety Policy & Read-Only Host IPC Mode (Zero Server Connection)

### 3.1 Hard Safety Policy: Never Connect a Bare Peer Observer to a Live User Session

Because server `WantedBook` (`wanted.rs:83`) pins natural police escape (`N -> 0`) whenever an un-reporting peer is connected, **connecting a bare `coop-client` observer to a live user session is prohibited** until a deliberate protocol/server observer flag exists. In the staged scratch script (`run_beta31_spectator.py`), `--mode live` (peer attach) now **fails closed and exits immediately** (`peer_spectator_blocked=true`).

### 3.2 Safe Alternative: Pure Read-Only Host IPC Inspection (`--mode host-ipc-readonly`)

For zero-interference live observation of a single user session, `run_beta31_spectator.py` provides `--mode host-ipc-readonly`, which invokes **only** `coop-client inspect --ipc <host_ipc> --once --json` in a read-only loop:
- **Zero server connection / zero UDP sockets** (never touches port `27060` or `coop-server`).
- **Zero IPC writes, zero remote peers added (`remote_count` stays `0`), zero save access, zero forced stars or missions.**
- **Isolated fixture verification (`--mode host-ipc-fixture-test`, ephemeral port `54298`, `guest_peer_connected=false`):** Captured all **`12` consecutive state transitions** cleanly in JSONL (`remote_count=0`, `solo=true` on every sample):
  - `Idle (w=0)` -> `Active (w=0)` -> **`Active + Wanted 2 (ep=2)`** -> **`Cutscene + Wanted 2`** -> **`Active + Objective [1950.5, 2240.25, 4.0] + Wanted 2`** -> **NATURAL police escape `WantedReport(0, ep=2)` cleared UNPINNED to `Wanted 0 (ep=3)` while `Active + Objective` stayed intact** -> `PendingOutcome` -> `Retry (attempt=2, retry_armed=true)` -> `Active (attempt=2)` -> `PendingOutcome` -> `Idle (last_outcome="Completed")`.

### 3.3 Distinction: Host Read-Only IPC Observation vs. Real Guest Reception Evidence

| Dimension | Read-Only Host IPC (`host-ipc-readonly`) | Ephemeral Loopback Passive Peer (Sections 2.1–2.3) | Real 2nd Attached Game Instance |
| --- | --- | --- | --- |
| Connects to user's live server? | **NO (`0` sockets, `remote_count=0`)** | Ephemeral test server only (blocked on live user server) | Yes (full player `#2`) |
| Natural host police escape (`2 -> 0`) | **100% UNPINNED / unaffected** | Pinned while connected (unpins on disconnect) | Shared party escape (clears when both evade) |
| Proves Host DLL -> Host `coop-client` -> `coop-server` -> Host IPC roundtrip (`Story` & `Wanted`)? | **YES** | **YES** | **YES** |
| Proves UDP Wire `v28` delivery to a separate Guest `coop-client` & Guest IPC? | **NO (host-side only)** | **YES** (verified in Sections 2.1–2.3) | **YES** |
| Proves Guest-side engine rendering, police AI/spawning, Mission Wingman guard, HUD/cutscene & saves? | **NO** | **NO** | **YES (only full proof)** |

---

## 4. What This Achieves vs. Strict Limitations

### What a Passive Guest Observer **CAN** Verify (Even Against a Single Real Game)
1. **Live `Story` protocol & host telemetry verification (100% safe, zero side effects):**
   - Verifies that a real Primary host's mission entry (`Active`), cutscene transitions (`Cutscene`), manual F1 objective placement (`Objective`), falling-flag guard (`PendingOutcome`), checkpoint retry (`Retry` + `attempt_seq`), and explicit outcomes (`Completed` / `Abandoned`) serialize cleanly over Wire `v28` and appear identically on a secondary client's IPC (`inspect --json`), without pulling the host out of `solo` mode or spawning any bot/NPC.
2. **Partial `Wanted` verification (`0 -> N` and explicit `N -> 0`):**
   - Verifies that a real Primary host raising wanted (`0 -> 2`) propagates immediately to a secondary client (`party_wanted=2`), and that an explicit clear (`Clear Wanted` / Trainer Heal) propagates `2 -> 0`.

### What a Passive Guest Observer **CANNOT** Verify (and Why Real Police/Mission Play Needs 2 Game Instances)
1. **Breaks natural police escape (`2 -> 0`) while attached:** Do **not** leave a bare passive `coop-client` attached during a real host session where the player expects to lose stars naturally by evading cops — `WantedBook` will hold the party wanted level pinned until the observer disconnects or the host uses an explicit clear. (Fixing that cleanly would require a deliberate protocol/server change — e.g. excluding non-attached observer peers from `WantedBook`, which is out of scope here.)
2. **Zero guest-side engine / AI / visual validation:** Because no second game engine is attached, a passive observer **cannot** test:
   - Police NPC streaming/materialization (`PopPedKind::Police`), pursuit AI, or arrest/death sync on a guest screen.
   - Guest-side mission wingman protection (friendly-fire guard on mission allies), mission objective HUD/blips, cutscene camera behavior, or mission script stability on a guest client.
   - Real two-player shared police escape coordination (both players evading independently until both clear).
   - Campaign save compatibility or save auto-sync behavior (lives in `coop-launcher`, untouched by `coop-client`).
3. **Undrained `client_to_game` ring on very long runs:** Because no DLL pops `client_to_game` on the observer IPC, `c2g_len` increments by 1 per reliable game event (`3 -> 5` in this test, `c2g_dropped = 0`). Over a long session it may eventually fill and increment `c2g_dropped` harmlessly; seqlock `StorySnapshot` and atomic `party_wanted` updates remain unaffected.
