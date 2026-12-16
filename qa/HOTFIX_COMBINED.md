# Combined Story Mission + Police Wanted Isolated Network QA (`2.0.0-beta.3.1`)

**Date:** 2026-12-16  
**Workspace:** Isolated hotfix copy `.local-beta3-hotfix` (`version = "2.0.0-beta.3.1"`, `Wire v28` / `IPC v27`)  
**Test File:** `crates/coop-client/tests/combined_mission_police.rs` (test-only addition; **zero production edits**, zero game/bot launch, zero user-session or save interaction).

---

## 1. Execution & Result

- **Command:**  
  `cargo test --locked --offline -p coop-client --test combined_mission_police -- --nocapture`  
  `cargo clippy --locked --offline -p coop-client --test combined_mission_police -- -D warnings`
- **Result:** **PASS (`1 passed, 0 failed` in `6.33 s`)** | Clippy: **`0` warnings, `0` errors**.
- **Simulated Link Conditions:** In-process WAN (`65 ± 15 ms` one-way, measured `149–192 ms` avg / `295 ms` max RTT, `3%` random packet loss, `37` WAN packet drops + `452` blackout drops during Guest timeout/reconnect), `PopProfile::Full`, real `coop_server::server::Server`, two real `coop_client::client::Client` instances, and real `IPC v27` shared-memory files in isolated `CARGO_TARGET_TMPDIR`.

---

## 2. Verified End-to-End Stages & Invariants

| Stage | Action Exercised | Verified Invariants on Guest & Host |
| --- | --- | --- |
| **1. Initial Coupling & Authority** | Host (`Primary`) and Guest (`Secondary`) connect with real-engine telemetry (`ped=34%/30%`, `veh=28%/26%`, `script_veh_cap=100`). | Host becomes `Owner` (`Full`), Guest becomes `Mirror` (`solo=false`, `owner_id=Host`); both start in `StoryPhase::Idle`, `party_wanted=0`. |
| **2. Mission Start, Objective & Authority Guard** | Host raises `pflag::IN_MISSION` and sends `StoryCmd(SetObjective([420, -80, 14]))`; Guest spoofs `IN_MISSION` and sends `StoryCmd(ConfirmComplete)`. | Both reach `StoryPhase::Active`, `mission_seq=1`, `attempt_seq=1`, `objective=[420, -80, 14]`. Guest's spoofed `IN_MISSION` and `StoryCmd` are strictly ignored (Primary authority preserved). |
| **3. Simultaneous Wanted=3 + Differentiated Police vs. Mission Population** | Host escalates `party_wanted -> 3` while streaming 6 simultaneous entities: Police cruiser (`PopVehKind::Police`, `POLICE_UNIT \| SIRENS`), seated Police driver (`PopPedKind::Police`, `DRIVER_SEAT`, linked to cruiser), foot Police officer (`PopPedKind::Police`, `COMBAT`), `MissionHostile` NPC (`COMBAT`), `MissionFriendly` NPC (`MISSION_FRIENDLY`), and `MissionLocked` vehicle (`MISSION_LOCKED`). | Guest simultaneously holds `StoryPhase::Active` (`m=1, a=1, obj1`), `party_wanted == 3`, and all 6 replicated entities with distinct `kind`, flags, `model_hash`, and exact cruiser-driver link. Guest `PopEntityImpact` on `MissionFriendly` (`#202`) is **blocked by server**, while impacts on foot Police (`#102`) and `MissionHostile` (`#201`) forward cleanly to Host (`impacts_forwarded=2`). |
| **4. Cutscene + Attempt Retry (`1 -> 2`)** | Host enters brief cutscene (`pflag::IN_CUTSCENE`), returns `Active`, issues `ConfirmRetry`, and sets `obj2 = [510, -45, 15]`. | Guest observes `Cutscene -> Active` while Host keeps zone/mission authority and `party_wanted == 3` persists. `ConfirmRetry` advances `attempt_seq` `1 -> 2`, clears `obj1`, then replicates `obj2` while all 6 Police + Mission entities remain live. |
| **5. Guest Blackout & Lossy WAN Reconnect** | Guest link blacked out until timeout (`!server_connected`, stale `StorySnapshot` wiped), then restored under `~150–192 ms` RTT + `3%` loss. | Guest reconnects on same endpoint and recovers **all three subsystems simultaneously**: `StoryPhase::Active` (identical `session_id`, `m=1`, `a=2`, `obj2`), `party_wanted == 3`, and all 6 differentiated Police & Mission entities with valid `model_hash != 0`. |
| **6. Clear Wanted (`3 -> 0`) Without Resetting Mission** | Host clears wanted (`CMD_HEAL_CLEAR_WANTED` + `wanted_level=0`) and removes the 3 Police entities while keeping the 3 Mission entities active. | Guest sees `party_wanted == 0` and `0` Police vehicles/peds, **while `StorySnapshot` stays strictly `Active` with the exact same `session_id`, `mission_seq=1`, `attempt_seq=2`, `objective=obj2`**, and all 3 Mission entities (`MissionHostile`, `MissionFriendly`, `MissionLocked`) stay live and undisturbed. |
| **7. Mission Outcome & Clean Exit** | Host clears `IN_MISSION` (`PendingOutcome`), sends `ConfirmComplete`, then exits cleanly (`Goodbye`). | Guest observes `PendingOutcome` (never inferred) -> `Idle` (`StoryOutcome::Completed`, `last_outcome_mission_seq=1`, `last_outcome_attempt_seq=2`, `objective=None`). On Host exit, Guest sees `remote_count=0`, shifts cleanly to `Solo`, clears mirrored population to `0p/0v`, and records **`0` IPC queue drops** on all 4 rings. |

---

## 3. Coverage Boundary: What Is Verified vs. What Still Requires Live Visual Validation

### Verified with High Confidence (Without Launching the Game)
- Wire `v28` / `IPC v27` concurrency between `StoryState`, `WantedLevel`, `ZoneAssignment`, `PopVehBatch`/`PopPedBatch`, `PopDespawn`, and `PopEntityImpact` under WAN latency, jitter, `3%` loss, and blackout reconnect.
- Server authority invariants: Guest cannot hijack Story state, spoof `IN_MISSION`, or damage `MISSION_FRIENDLY` mission allies; Host keeps authority across brief cutscenes.
- Complete isolation between clearing Wanted stars (`3 -> 0`, despawning Police) and active Story Mission state (`session_id`, `mission_seq`, `attempt_seq`, `objective`, and Mission NPCs/vehicles remain untouched).
- Clean reconnect resynchronization and clean session teardown with `0` IPC drops.

### Cannot Be Verified Without Live In-Game Visuals & Engine Runtime
1. **Native Police AI, Dispatch & Siren Audio/Lights:** Whether the guest's local game engine avoids spawning duplicate local cops on top of mirrored `PopPedKind::Police` units, whether siren audio/lightbars render cleanly, and whether local HUD wanted stars flicker or clear smoothly on the guest.
2. **Real Mission Script Interactions & Cutscene Cameras:** How the engine's story scripts behave when a guest shoots a mirrored `MissionHostile` (forwarded via `PopEntityImpact` to Host), whether mission-scripted doors/props/cutscene fades stay synchronized visually, and whether real in-game cutscenes (`>= 4 s`) interact cleanly with zone authority and ambient sweeps.
3. **Visual Differentiation, Blips, & Collision Feel:** Visual HUD/radar blips (police vs. mission enemies vs. mission allies), live aiming/cover/combat animations, pathing around street obstacles, and pool headroom under heavy simultaneous 3–5 star chases inside an active mission.
4. **Live Campaign Save Integrity:** Real mission completion/retry triggers from the title's own scripts and save-file progression (outside the scope of synthetic IPC flags).
