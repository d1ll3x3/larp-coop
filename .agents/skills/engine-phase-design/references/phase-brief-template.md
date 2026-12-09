# Phase Brief Template

Use this concise, **plain-language** structure when presenting Gate 6 to the user before editing code.
- Write for an IT-savvy user who does **not** program: focus on what happens in the game, why it happens in simple terms, and the practical pros/cons of each choice.
- Perform all deep binary/log/code checks behind the scenes, but keep raw hex addresses, struct offsets, and internal symbol names out of the main explanation (unless the user explicitly asks for them).

---

## Phase: `<Short Name>`

### 1. What We Want to Achieve (In-Game Feel)
- **What "Done" Looks Like**: Plain description of how it should look and feel while playing.
- **Real-World Conditions**: Local play, long-distance online play (`150-200 ms` ping + unstable connection), low/variable FPS, and future scaling to many NPCs/vehicles.
- **Not Included Right Now**: What we are intentionally leaving for later so we stay focused.

### 2. How the Game Handles This & What Worked in Real Projects
- **How the Game Does It Natively**: How the game engine itself handles this (in 2-3 everyday sentences, using a clear analogy if useful).
- **What Breaks If We Bypass It**: Secondary features that depend on it (e.g., clothes, hair, physics, collisions, AI reactions).
- **Real-World Precedents**: What proven multiplayer projects on similar engines do (and which approaches failed in practice so we avoid them), plus lessons from our own previous builds.

### 3. Conflict Check (Protecting What Already Works)
- **What Could Clash**: Existing mod features that touch the same thing and need to cooperate.
- **What Stays Untouched**: Working features we guarantee will not regress.

### 4. What We Verified (No Guessing)
- Bullet list of what was actually checked in the game files and recent session logs (in plain words: *Verified* vs. *Not yet proven / risky*).

### 5. Options to Choose From

| Practical Question | Option A (Recommended) | Option B | Option C (Optional) |
| :--- | :--- | :--- | :--- |
| How it works (1 plain line) | | | |
| Feels native in-game? | | | |
| Risk of breaking other things | | | |
| Holds up at high ping (`150-200 ms`)? | | | |
| Scales to traffic & NPCs later? | | | |
| Easy to undo if it fails? | | | |

**My Recommendation**: `<1-2 plain sentences explaining why this option is the safest and most effective choice.>`

**When We Stop & Pivot (Kill Criteria)**: `<Clear, visible warning sign in-game that tells us to stop immediately instead of wasting multiple builds on a dead end.>`

### 6. First Small Step & What You Will Test
1. **First Milestone**: `<Smallest working piece we build first>`
2. **How We Verify**: `<Automated checks + exact 2-minute in-game test for the user>`
