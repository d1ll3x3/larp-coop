# Project Engineering Rules

## 1. Mandatory Pre-Design Gate (New Phases, Major Changes & Architecture)

Before designing or writing code for a new phase, a new gameplay/sync subsystem, a meaningful rework of an existing system, or an architectural pivot:

1. Load and follow the `engine-phase-design` skill (`.agents/skills/engine-phase-design/SKILL.md`).
2. Read `DECISIONS.md` (when present in the repo) and review real-world precedents (proven multiplayer solutions on similar engines, known dead ends, and this project's own prior logs/experiments) so we never design blind or repeat failed attempts.
3. Present a concise Phase Brief covering the target native feel, engine-first analysis, real-world precedents, conflict audit, verified binary/log evidence, 2-3 options with trade-offs, and explicit kill criteria.
4. Wait for explicit user approval before editing code.

Skip this gate only for isolated bug fixes, small localized tweaks, or pure read-only questions.

## 2. Engine-First Priority Ladder

Always prefer solutions in this strict order:

1. **Native Engine APIs & Systems**: Use the engine's own tasks, clipsets, controllers, physics, and state transitions so secondary systems (cloth, expressions, ragdoll, collision, audio, AI) stay intact.
2. **Verified State Replication**: Mirror compact authoritative inputs/states and let the engine synthesize visuals and kinematics locally.
3. **Low-Level Hooks / Private Memory Patching (Last Resort)**: Only when native paths are proven insufficient against the binary, only with an explicit dependency map, and only with pre-agreed kill criteria.

## 3. Evidence & Real-World Precedents Over Guessing

- Never design blind: before implementing something new or changing an existing subsystem, check real-world precedents (how mature multiplayer projects on similar engines solved it, what approaches failed in production, and what our own past logs/builds already proved).
- Never copy blindly from another project or engine version: use precedents to choose the right strategy, then verify every concrete detail against our own target binary and live runtime logs.
- Never guess native hashes, handler signatures, RVAs, struct offsets, pool layouts, or network behavior.
- Mark unverified items explicitly as **Unverified / Blocked** rather than shipping speculative code.

## 4. Architecture, Safety & Verification Discipline

- Separate pure, deterministic, unit-tested logic (state machines, arbiters, interpolation, decision logic) from thin OS/engine FFI layers.
- Ensure every competing controller (e.g., locomotion, combat, climbing, vehicles, world population) has a single clear owner per tick to prevent task fighting or regressions.
- Never silently revert unrelated working subsystems during a pivot or rollback, and never stack multiple risky experimental changes into a single test build.
- Live environment safety: always verify the target process is not running before replacing deployed binaries, never launch duplicate instances, and never run destructive bulk kills (`pkill`) or privilege escalation (`sudo`).
- Always pass the project's full automated checks (tests, linters, cross-platform packaging, runtime smoke tests, and Zero-Leak audit) before delivering a build, and finish every deliverable with a short 2-minute in-game test checklist (2-4 concrete actions and what confirms success).
- Update `DECISIONS.md` (2-3 lines) whenever a phase is validated or a technical approach is retired.

## 5. Plain-Language Communication (Non-Programmer Friendly)

- Explain root causes, plans, trade-offs, and test results in **clear, everyday language** for an IT-savvy user who is not a programmer.
- Lead with **what happens in the game and why** (real symptoms, plain-language cause, practical effect of the fix), using simple analogies whenever helpful.
- Avoid dumping raw hex addresses, struct offsets, internal function names, or code jargon into user-facing explanations. When a technical term is unavoidable, explain it in plain words right next to it.
- Keep option comparisons focused on practical decisions: *How native will it feel? Could it break working features? Does it hold up over high ping? How easy is it to undo?*
- Keep full engineering rigor and binary/log verification behind the scenes — simplify the **explanation**, never the **verification**.

## 6. Session Hygiene (When to Suggest a Fresh Chat)

- Stay silent about session length during normal work within the same phase or build.
- Proactively add a short, optional 1-2 line recommendation to start a fresh conversation ONLY when:
  1. A full phase or milestone is wrapped up and the user is about to start a new, unrelated phase.
  2. A major technical approach has just been abandoned in favor of a different strategy (so old context does not pollute the new design).
  3. The conversation has gone through heavy context compaction and is about to enter a delicate architectural change where a clean slate helps.
- Whenever recommending a fresh chat, include a concise 2-3 line copy-paste handoff prompt (current branch, latest version/state, and next goal) so the user can switch effortlessly without losing context.

## 7. Repository Hygiene

- Keep all repository code, comments, documentation, and agent customizations strictly in English, title-agnostic, and free of host-specific paths or third-party identifiers.
- Never run `git commit` or `git push` unless explicitly requested.
