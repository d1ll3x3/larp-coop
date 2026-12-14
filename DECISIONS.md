# Architecture Decisions & Dead Ends

Living engineering ledger for this repository. Read this file before starting any new phase, major rework, or architectural pivot so new sessions never regress working systems or repeat failed experiments. Keep entries short (2-4 lines each), factual, English-only, and title-agnostic.

---

## Proven Working Architectures (Do Not Regress)

- **Shared Vehicles (Cars, Bikes, Boats, Planes, Helicopters)**: Owner simulates natively; remote proxies follow smooth physics/kinematics without aggressive angle snapping. Wheelies, aircraft banking, boat waves, and standing on moving boat decks work smoothly when collision/ragdoll guards are scoped accurately.
- **Ped Animation & Combat Sync**: Engine-native tasks, movement clipsets, and a single-owner per-tick arbiter (`PedAnimArbiter`) keep all secondary engine systems (clothing, hair, facial expressions, physics, hitboxes, audio) 100% intact and scalable to world NPCs.
- **OneSync World Population**: Single cell owner per shared cell with ownership dwell hysteresis and debounced ambient suppression prevents rapid border flip-flopping and duplicate ambient traffic.
- **Release Packaging & Auto-Updater**: Release packages must include `PACKAGES-SHA256SUMS.txt` alongside platform archives so the launcher's built-in updater verifies and applies updates cleanly.
- **Stability & Entity-Cap Foundations (`alpha.47`)**: In-place stand-in gap recovery (`LargeGapRecovery`) eliminates recreate loops; secondary protagonist parking uses safe sky elevation (`PARK_Z = 1800 m`) with invisibility/invincibility (never negative-Z void/water kill planes); mission vehicles release cleanly via same-tick `SetEntityAsMissionEntity` + `SetEntityAsNoLongerNeeded` with read-only pending-vehicle (`cap 100`) and script-ref pool monitors plus 1-per-tick collision scheduling.
- **Studio Launcher UI & Safe Character Selector (`alpha.48`)**: Left-rail 6-section desktop layout with HiDPI vector icons; custom character switching reuses `LocalRoleSwitch` (single owner per tick, preserves original story ped across swaps, rejects invisible/no-outfit MetaPeds, auto-restores on mission start) with live `CModelInfo` ped discovery, nearby NPC adoption, MurmurHash3 key hashing, persisted Favorites roster, and Test Bot character sync.

---

## Confirmed Dead Ends (Do Not Re-Attempt)

- **Post-Expressions Raw Skeleton Bone Injection (`crSkeleton` hook)**: Writing only primary humanoid bones after procedural expressions left hundreds of secondary clothing/meta-rig bones and cloth physics posed for idle, folding and distorting garments even at `0 m/s`. Permanently retired.
- **Pre-Expressions Animation Frame Hook (`crFrame` hook)**: Injecting raw bone DOFs before procedural expressions propagated corrupt transforms through expressions and culling bounds, collapsing characters into a floating ball and causing visibility flicker. Permanently retired.
- **Aggressive Vehicle Tilt/Yaw Snapping**: Hard-snapping vehicle orientation on lean/pitch angles caused upward teleport glitches during motorcycle wheelies, boat bow pitch, and aircraft banking. Replaced by smooth angular convergence.
- **Direct Stationary `TaskAimGunAtCoord` on Target Build `1.0.2.1`**: Leaves `CTaskGun` weapon slot uninitialized (`-1`), causing a null-pointer crash when task snapshots read the weapon manager. Always verify safe gun task paths against the binary before use.
- **Motion-Tree Clip Scraping + `TASK_PLAY_ANIM` Replay ("Layer 2")**: Picking one "active" clip out of the local motion tree and replaying it on stand-ins grabbed additive/partial layers (deadlift posed sideways), idle weapon gestures (cancelled remote draw/aim), and nothing at all for procedural actions (ladders, dives). The motion tree is the engine's blend output, not its intent. Permanently retired; replicate the task layer instead.
- **Reusing the Title's Own Network Task-Clone Machinery**: On build `1.0.2.1` the network script commands are compiled-out stubs (entity-is-networked always false, has-control always true, request/unregister/exists-on-all-machines are no-ops), and no task class family adds clone/serialization virtuals over the base task (132 virtuals). There is no engine-side task replication to piggyback on; replicate tasks ourselves through native task commands.
- **Driving a Stand-In Through the Player-Control Tasks (input puppeting)**: Player-only moves (melee actions on props, dives, swim control) hang under the player root tasks, which read input from the single local player ped. That ped is one global object (the one the player-ped command returns), and about 1,650 code paths branch on "is this the local player ped" (the player root task, melee, aim and scenario included). A second ped can never be a "player" without patching that global or those paths (Tier 3, unbounded). Retired. Stand-ins stay AI peds: exact for actions an AI command produces, approximated from the player's recorded intent (action result, anim) for player-only moves.
- **Accepted Limit — Melee Against Props (punching bag)**: An AI melee task only picks a swing for a ped target; against a prop it holds guard. The swing task is built internally from an engine settings struct (clip stored as a registry index; no clip names in the binary), so the exact bag swing would need Tier-3 internal task creation. Not pursued: stand-ins hold guard facing the prop; swings at peds stay fully native.
- **Reload Mirror**: stand-ins hold an infinite clip (so they never reload alone); a rising edge of the player's reload task (`0x154`, live-identified, ~1.8 s child of aim-fire) turns the clip off for 3 s and asks for a native reload (`MAKE_PED_RELOAD`, else `TASK_RELOAD_WEAPON`). Switch: `LARP_COOP_MIRROR_RELOAD=0`. Pending live validation.

---

## Active Direction

- **Native Task-Tree Replication (in progress)**: Step 1 ships a strictly read-only probe of the local ped's four task trees (holder `+0x650/+0x658/+0x660/+0x668`, layout verified against the title's own task finder) that logs active task type ids per action. Next steps map each action to a native task command with that evidence.
- **Task Mirror, measuring step**: every client sends a compact task signature (distinct task type ids, all four trees, max 12) on `PlayerState` (protocol v23, IPC v23, Bot recordings `LCRBOT05`); each stand-in probes its own trees and logs a per-type coverage report (time reached, runs reached, latency). Tables come from the binary: the motion-task family (67 types, never commanded) and the task command that constructs each type (79 types). Nothing is commanded yet; families get enabled one by one only with coverage evidence.
- **Hands Off Native Tasks (live evidence)**: the first coverage run showed the stand-in natively starting the deadlift chain (scenario -> anim scene), melee combat and a jump into water, each then cancelled by our own legacy controllers (scenario exit on a dropped flag, clear + retry per swing, per-tick swim position/velocity pushes). Rule: when the stand-in's own task trees show the engine doing the action, legacy controllers step aside. Three switchable families (`LARP_COOP_HANDS_OFF_SCENARIO/MELEE/SWIM=0` restores the old path); they need the task probe on. Every hands-off rule must require that *both* sides run the action (live regression: swim hands-off keyed only on the stand-in swimming left it stuck in the water after its player climbed out).

- **Animation Coverage Ceiling (phase closed, 2026-12-09)**: A stand-in is an AI ped, so it can only show what an AI-commandable task produces. Exact and native: locomotion, crouch, vaults/fences, vehicles, aim/fire, scenarios started by the player, swim motion, jump into water. Out of reach by construction (verified in the binary and in coverage runs): moves built by the single player-control task from the pad (melee on props, head-first dive, player swim controller) and activities a game script stages only for the player (gym anim scenes such as the deadlift). Known open issue: mounting a ladder from the water (the ladder command does not take on the stand-in; the 3D track fallback glides it). Do not reopen these without a new capability (e.g. an engine network layer); new work goes through the coverage report first.

---

## Maintenance Rule

- When a major phase is validated in live play, add a 2-3 line summary under **Proven Working Architectures**.
- When an approach is abandoned after failing live tests or hitting kill criteria, add a 2-3 line summary under **Confirmed Dead Ends** explaining *what failed and why*.
