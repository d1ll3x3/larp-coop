# Stage 0 Opt-In Observational Story Probe (`LARP_COOP_STORY_PROBE=1`)

**Status:** Implemented (Offline Automated Verification Complete — Live 2-Mission In-Game Observation Pending)
**Design Alignment:** `qa/STORY_DESIGN.md` (Option B — Safe Degradation) + `qa/STORY_CONTRACT.md` (IPC v25 / Protocol v26)

---

## 1. Purpose & Hard Safety Boundaries

`LARP_COOP_STORY_PROBE=1` (alias `COOP_STORY_PROBE=1` for Windows launch wrappers that strip `LARP_*` environment variables) enables a strictly **read-only, opt-in** diagnostic log stream in `larp_coop.dll` designed to observe two consecutive real story missions live without altering gameplay.

### Hard Guarantees
- **Off by default:** Unless `LARP_COOP_STORY_PROBE=1` (or `COOP_STORY_PROBE=1`) is explicitly set, the probe performs zero work, emits zero log lines, and executes zero extra entity checks.
- **Zero new natives or hashes:** Reuses **only** already-verified build `1.0.2.1` script commands already read in safe paths (`GetMissionFlag`, `IsGameplayCamRendering`, `IsCinematicCamRendering`, `IsScreenFadedOut`, `IsScreenFadingOut`, `GetIsLoadingScreenActive`, `IsPlayerSwitchInProgress`, `IsPedInAnyVehicle`, `IsEntityDead`, `IsPedDeadOrDying`, `IsWaypointActive`/`GetWaypointCoords`, `IsEntityAMissionEntity`, `GetBlipFromEntity`, `GetRelationshipBetweenPeds`, `GetPedRelationshipGroupHash`, `IsPedInCombat`).
- **Zero gameplay, economy, memory, or save mutations:** Never writes story globals, never queries or mutates cash/inventory (`CashBalance`/`GrantCash` remain completely unwired), never touches save files, never modifies HUD, and never changes cutscene or mission control.
- **Stage-0-dependent features stay disabled:** Automatic autosave-based victory inference, static non-entity blip enumeration, script-thread enumeration, and live cash mirroring remain strictly **disabled** under Option B safe degradation until live Stage 0 logs provide direct evidence.

---

## 2. Observed Signals & Structured Log Format

When enabled, `larp-coop.log` emits a single startup confirmation:

```text
story probe: enabled (LARP_COOP_STORY_PROBE=1, strictly read-only Stage 0 telemetry on already-read signals)
```

During play, `StoryProbe` logs compact `story-probe[<reason>]: ...` lines **only on real transitions** (state edge, relocation `>= 20.0 m` during a mission/fade/load, map waypoint toggle or `>= 5.0 m` move, or rate-limited `>= 2.0 s` mission-entity summary change):

```text
story-probe[state+ents]: mf=1 m=1 cs=0 raw_cs=0 gcam=1 ccam=0 fade=0/0 load=0 sw=0 pause=0 veh=0 dead=0 pos=(120.4,-45.2,12.1) contract=Active(m1#1 out=None obj=0) mveh=1/b1 mped=3(H2/b2,F1/b1,unk=0,ally_cb=1) peds=[F(r=0/0,sg=1,cb=1/0,b=1),H(r=5/3,sg=0,cb=1/1,b=1)]
```

### Field Reference

| Field | Meaning |
| --- | --- |
| `reason` | Trigger tag(s): `state`, `reloc`, `wp`, `ents`. |
| `mf` / `m` | Raw `GetMissionFlag` (`0`/`1`) and debounced `StoryWatch::in_mission`. |
| `cs` / `raw_cs` | Debounced `StoryWatch::in_cutscene` and un-debounced `Signals::cutscene_now()`. |
| `gcam` / `ccam` | Raw `IsGameplayCamRendering` and `IsCinematicCamRendering` (gated by `mission_flag`). |
| `fade` / `load` / `sw` / `pause` | `IsScreenFadedOut`/`IsScreenFadingOut`, `GetIsLoadingScreenActive`, `IsPlayerSwitchInProgress`, pause/frontend flag. |
| `veh` / `dead` / `reloc` | Local player in vehicle, dead/dying, and sudden `>= 20.0 m` jump during mission/fade/load. |
| `wp` | Host's active map waypoint (`wp=(x,y,z)` or `wp=off` on clear). |
| `contract` | Frozen authoritative `StorySnapshot` when connected: `phase(m<mission_seq>#<attempt_seq> out=<last_outcome> obj=<0|1>)`. |
| `mveh` | Nearby `IsEntityAMissionEntity` vehicles: `<total>/b<blipped>`. |
| `mped` | Nearby `IsEntityAMissionEntity` peds: `<total>(H<hostile>/b<blipped_hostile>,F<friendly_protected>/b<blipped_friendly>,unk=<unknown_rel_fail_closed>,ally_cb=<allies_fighting_others>)`. |
| `peds=[...]` | Up to 4 compact per-ped samples: `<H|F|N>(r=<ped->host>/<host->ped>,sg=<same_rel_group>,cb=<combat_any>/<combat_vs_host>,b=<has_blip>)`. |

---

## 3. Friendly Mission NPC Protection Audit (Verified Offline, To Confirm Live)

Before Stage 0 live play, the confirmed blipped-ally misclassification bug in `crates/larp-coop-dll/src/win/world.rs` was replaced by pure fail-closed classification (`mission::classify_mission_ped` + `mission::mirror_ped_is_aggressive`):

- **Both relationship directions checked:** Queries `GetRelationshipBetweenPeds(ped, host)` and `GetRelationshipBetweenPeds(host, ped)` plus `same_rel_group`, decoding strictly `0..=2 => Friendly`, `3 => Neutral`, `4..=5 => Hostile`, and all other values (`None`, `255 = NO_RELATIONSHIP`, `-1`, out-of-range) => `Unknown`.
- **Targeted combat direction checked:** Uses `IsPedInCombat(ped, host)` (ped targeting Host) separately from `IsPedInCombat(ped, [0, 0])` (fighting anyone) so a friendly story ally fighting enemies stays `mission_friendly = true`, never publishes `pop_pflag::COMBAT`, is blocked from Guest damage in `on_entity_impact`, and is barred from `TaskCombatPed` on Guest mirrors.
- **Fail-closed defaults:** Unknown relationships (`None` / `255`), neutral blipped mission NPCs (potential VIPs/escorts/contacts without positive hostility), and unverified combat targets (`in_combat_any && in_combat_with_host.is_none()`) default safely to `mission_friendly = true` rather than `MissionHostile`.

Stage 0 `peds=[...]` samples directly confirm real build `1.0.2.1` return values for `r=<ped->host>/<host->ped>` and `cb=<any>/<vs_host>` on real mission companions and enemies.

---

## 4. Two-Mission Live Observation Protocol (When Ready for Live Play)

> **Reminder:** Live game testing is deferred until final visual QA. Do **not** treat offline tests as live visual validation.

### Setup
1. Keep a clean backup of any real campaign saves (never test with irreplaceable unbacked-up saves; on Linux you can isolate game autosaves via `LARP_DATA_DIR=<isolated-data-copy>`).
2. Enable `LARP_COOP_STORY_PROBE=1` on the **Host** instance (on Linux, launch `LARP_COOP_STORY_PROBE=1 ./coop-launcher` so `play.sh` inherits it; on Windows launch wrappers that strip `LARP_*`, set `COOP_STORY_PROBE=1`). Works both solo (1 Primary Host instance + `coop-client inspect`) and in 2-player co-op. Do **not** run `qa/run_free_roam_bot.py` during missions (it intentionally blocks missions/non-`Idle` story phases; see `qa/LIVE_CHECK.md` Sections 0 & 2 for what 1 instance covers vs. what requires a second real player).
3. Keep all other experimental flags at defaults.

### Mission 1 Checklist (Start, Friendly Combat, Fail+Retry, Fail+Abandon, Cutscene, Completion)
1. **Start Mission 1:** Trigger Mission 1 natively on the Host.
   - Check log for `story-probe[state]: mf=1 m=1 ... contract=Active(m1#1 ...)`.
   - Record `mveh` and `mped` samples when friendly story companions (with or without blips, idle and fighting enemies) and mission enemies spawn. Confirm `ally_cb` and `F(r=...)` stay protected (`mission_friendly`) while real enemies report `H(r=4..5/...)` or `cb=1/1`.
2. **Optional Host Objective Marker (F1 Row 13):** Place a manual map waypoint on the Host -> open `F1` -> `OBJ:<MARK>` -> confirm Guest sees `"MISSION OBJ <d>M"` card, radar blip, and `"OBJ <d>M"` 3D marker; clear with `OBJ:<CLEAR>` -> confirm immediate cleanup on Guest.
3. **Deliberate Fail + Checkpoint Retry:** Intentionally fail Mission 1 and choose **Retry Checkpoint**.
   - Record exact `mf`, `fade`, `load`, and `reloc=...m` sequence in `larp-coop.log`.
   - Confirm via Host `F1` -> `STORY:<RETRY>` -> verify `attempt_seq` increments (`m1#2`), Guest receives neutral `"RETRY ATTEMPT 2 / F1 REGROUP <d>M"` prompt (never victory, never auto-warp), and voluntary `F1` regroup lands cleanly (or beside a full mission vehicle).
4. **Deliberate Fail + Abandon:** Fail again and choose **Exit/Abandon**.
   - Confirm `mf=0` moves session strictly to neutral `PendingOutcome` (`"MISSION ENDED / WAITING FOR HOST"` on Guest, `"MISSION ENDED / F1 TO CONFIRM"` on Host) — **never** `"MISSION COMPLETE"`.
   - Confirm via Host `F1` -> `STORY:<ABORT>` -> verify Guest sees `"MISSION ABANDONED / CONFIRMED BY HOST"` (never claiming save written) and returns to `Idle`.
5. **Restart & Complete Mission 1:** Play through a cutscene (confirm Guest remains unblocked in free roam with `"HOST IN CUTSCENE / FREE ROAM - WAIT"` and `"CUTSCENE ENDED / F1 REGROUP <d>M"` after) and complete Mission 1 natively.
   - When `mf=0`, confirm neutral `PendingOutcome`, then confirm via Host `F1` -> `STORY:<DONE>` -> verify Guest sees `"MISSION COMPLETE / CONFIRMED BY HOST"` once (no save-file claim).

### Mission 2 Checklist (Same Live Session Generalization)
1. Without restarting the game, travel to a **second, different story mission** unlocked natively on the Host.
2. Start Mission 2 -> verify `contract=Active(m2#1 ...)` allocates fresh `mission_seq=2`, `attempt_seq=1` with zero stale Mission 1 markers or outcomes.
3. Repeat objective mark/clear, cutscene + voluntary `F1` regroup, and explicit Host `F1` completion confirmation.
4. Inspect `larp-coop.log` for all `story-probe[...]` lines to answer the remaining Stage 0 questions (actual `r=<p2h>/<h2p>` values for companions/VIPs/enemies, whether `mf` drops during checkpoint retries, and whether any mission auto-sets `wp`).

---

## 5. Offline Verification Status vs. Pending Live Visual Checks

- **Automated offline verification (completed):**
  - Pure unit regressions in `crates/larp-coop-dll/src/{mission.rs,menu.rs,hud.rs}` verifying:
    - friendly blipped NPCs, allies fighting other NPCs, bidirectional `GetRelationshipBetweenPeds`, targeted `IsPedInCombat(ped, host)`, fail-closed `Unknown`/`255`/neutral-blipped guards, and `MISSION_FRIENDLY` mirror combat block;
    - opt-in `StoryProbe` silence when disabled and structured transition/relocation/rate-limited entity logging when enabled;
    - single-Primary-Host F1 permission enforcement (Guest denied all 5 actions, phase table enforcement matching `qa/STORY_CONTRACT.md` §2.3, waypoint coordinate validation, honest non-save labels);
    - Guest HUD phase cards, verified objective badge/radar target, zero fabricated objectives, voluntary regroup preservation, Phase 4 activity priority preservation, and `MAX_RECTS_PER_FRAME = 350` budget headroom across all 14 F1 rows.
  - Strict Linux & Windows MSVC (`x86_64-pc-windows-msvc`) compilation and Clippy (`-D warnings`).
- **Pending live visual / in-game verification (not yet executed):**
  - Live Stage 0 log capture across 2 real missions with `LARP_COOP_STORY_PROBE=1`.
  - Live visual confirmation of F1 rows 12-13, Guest HUD cards, objective radar blip, voluntary regroup around full mission vehicles, and real companion/enemy combat behavior in-game.
