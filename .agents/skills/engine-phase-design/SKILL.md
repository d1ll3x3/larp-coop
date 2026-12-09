---
name: engine-phase-design
description: >-
  Structured pre-design engineering methodology for starting a new development
  phase, multiplayer synchronization subsystem, or architectural pivot in a
  game-engine or native-mod project. Activate BEFORE designing or editing code
  for any new phase, major feature, or rework when evaluating native engine
  APIs, state replication, or low-level hooks.
---

# Engine-First Phase Design Protocol

Use this workflow **before** designing architecture or writing code for any new phase, major subsystem, or rework. Its purpose is to replace trial-and-error coding with a disciplined, engine-aware, evidence-backed engineering decision.

## When to Use This Skill

- Starting a new roadmap phase or major feature.
- Designing a new multiplayer synchronization subsystem (movement, animations, vehicles, combat, world population, missions).
- Modifying or reworking an existing working subsystem in a meaningful way (not just a small localized bug fix).
- Pivoting away from an approach that is fighting the engine, regressing other features, or failing under real network latency.
- Evaluating native engine systems vs. custom hooks or memory patching.

Do **not** invoke this full protocol for trivial bug fixes, tiny value tweaks, formatting/refactors, or simple read-only questions.

---

## The 6-Gate Pre-Design Workflow

Complete Gates 1 through 6 **in order** before editing project files.

### Gate 1 — Define the Target & "Native Feel" Bar

Establish clarity before touching implementation details:

1. **Player-Visible Goal**: Describe exactly what "works and feels native" looks like in live gameplay.
2. **Operating Envelope**: Explicitly account for:
   - Local / low-latency play (`< 20 ms`).
   - Real WAN play (`120-250 ms` RTT, packet jitter, FPS variance `20-60+ FPS`).
   - Target scale (2 players, 4+ players, or dozens of replicated world NPCs/vehicles).
3. **Explicit Non-Goals**: State what is *out of scope* for this phase so unrelated work does not creep in.

### Gate 2 — Engine-First Research & Real-World Precedents

Before inventing a custom mechanism or changing an existing system, study BOTH how the target engine works natively AND how real-world projects have solved the same problem:

1. **Check Real-World Precedents (Never Fly Blind)**:
   - Look up how mature multiplayer mods and open-world games on similar engines solve this exact problem in production (especially under `120-250 ms` WAN ping and high entity counts).
   - Explicitly note **approaches that failed in the wild** (known dead ends, desync traps, or engine limitations) so we never repeat them.
   - Review `DECISIONS.md` (when present) along with our own project history, notes, and prior session logs to see what already worked or failed here.
   - **No Blind Copying**: Precedents guide architectural direction only — never copy hashes, offsets, or assumptions from another engine version without verifying them on our target binary in Gate 4.
2. **Map the Native Pipeline**: Trace the engine's real execution order and upstream/downstream dependencies (for example: input/tasks -> locomotion/clipsets -> animation graph -> procedural expressions -> skeleton -> cloth/physics/collision/culling bounds).
3. **Identify Hidden Dependents**: Ask what breaks if you bypass or overwrite a stage (e.g., clothing simulation, facial/secondary bones, bounding boxes, hitboxes, audio triggers, physics contacts, or vehicle suspension).
4. **Apply the Priority Ladder**:
   - **Tier 1 (Preferred)**: Native engine APIs, tasks, clipsets, controllers, and event triggers.
   - **Tier 2**: Compact authoritative state/input replication driving native local simulation.
   - **Tier 3 (Last Resort)**: Inline hooks or private engine struct writes — permitted *only* when Tiers 1-2 are proven infeasible and all downstream dependents are accounted for.

### Gate 3 — Conflict & Regression Audit

Inspect the existing codebase before proposing anything new:

1. **Competing Owners**: Check every existing state machine, task issuer, hook, or timer that touches the same entity or resource (e.g., locomotion vs. aim/melee/scenario/climb, cutscene/pause gates vs. vehicle/world sync).
2. **Single-Owner Check**: Confirm how the new subsystem integrates cleanly into existing arbiters so two systems can never cancel each other on alternating ticks.
3. **Preservation List**: Explicitly list working subsystems that must remain **100% untouched** during this phase.

### Gate 4 — Empirical Verification (Binary & Real Logs First)

Never design an architecture on top of an unverified assumption:

1. **Binary Verification**: Confirm native hashes, exact argument counts/types, struct layouts, offsets, and thread/pool/allocator safety constraints directly against the target binary before relying on them.
2. **Live Log Verification**: When addressing desync, stutter, crashes, or broken playback, inspect the latest real session logs (client, server, runtime/DLL) first to isolate measured root causes instead of guessing.
3. **Honest Risk Marking**: Any dependency not yet verified in the binary or logs must be flagged as **Unverified / Needs Spike** before committing the phase to it.

### Gate 5 — Trade-Off Matrix & Kill Criteria

Present **2 to 3 concrete architectural options** (never just a single forced path unless only one viable option exists) and compare them across:

- **Native Fidelity**: Does it preserve physics, cloth, expressions, audio, and transitions?
- **Fragility / Engine Coupling**: How many private internals or undocumented invariants does it depend on?
- **WAN Resilience**: How does it degrade at `150-200 ms` RTT with jitter and low FPS?
- **Scalability**: Does it scale cleanly to multiple players and ambient world entities?
- **Rollback Cost**: How cleanly can it be disabled or removed without hurting unrelated features?

Then define explicit **Kill Criteria** for the recommended option:
- State the concrete failure signals that trigger an immediate stop/pivot (e.g., *"If a minimal prototype corrupts secondary bones/cloth, drops below target FPS, or requires patching additional private engine stages, abort immediately and fall back to Option B"*).

### Gate 6 — User Approval & Minimal Vertical Slice

1. **Present the Phase Brief in Plain Language** using the concise structure in [phase-brief-template.md](./references/phase-brief-template.md). Do all deep binary, memory, and code checks behind the scenes, then explain findings in clear, everyday language (what the player sees, why it breaks, and what each option means practically — no raw hex dumps or unexplained programming jargon).
2. **Wait for Approval**: Do not modify code until the user selects or approves an option.
3. **Build Vertical Slice First**:
   - Implement deterministic state/decision logic in pure, unit-tested modules separated from OS/engine FFI.
   - Wire the smallest end-to-end slice through the verified engine adapter (avoid mixing multiple risky experiments in one build).
   - Run all automated checks before delivery, give the user a short 2-minute plain-language in-game test checklist, and record validated architectures or retired dead ends in `DECISIONS.md`.

---

## Anti-Patterns to Reject

- **Coding before mapping dependencies**: Writing hooks or tasks without checking what upstream/downstream engine stages rely on that data.
- **Layering band-aids on a broken foundation**: Stacking suppression flags, timers, or workarounds around a fundamentally conflicting approach instead of auditing logs and revisiting the architecture.
- **Designing on guessed internals**: Assuming native signatures, struct offsets, or flag semantics without binary verification.
- **Dual ownership**: Allowing two modules to issue competing engine commands on the same entity without a single per-tick arbiter.
- **Sunk-cost spirals**: Continuing to patch an experiment after it violates its kill criteria.
