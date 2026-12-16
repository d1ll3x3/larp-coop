# Beta.1 Story Co-op IPC & Network Contract (Option B — Safe Degradation)

**Status:** Frozen Contract for Parallel DLL / Network Implementation (Hardened Rev 2 — `coop_proto::VERSION = 26`, `coop_ipc::VERSION = 25` / `LARPC25` unchanged)
**Design Mode:** Option B from `qa/STORY_DESIGN.md` (verified signals + explicit Primary host F1 confirmations; Stage-0-only signals disabled; zero cash/balance/reward fields; zero story-global or save-file mutations).

> **DLL Coordination Notice (Rev 2 Hardening — Same `v26` / `IPC v25` / `74_816` B Layout):**
> 1. **`coop-ipc` vs. `coop-proto` leaf crates:** `coop-ipc` and `coop-proto` are independent leaf crates with identical `u8` discriminants. DLL code consuming `StorySnapshot` / `EventKind::StoryCmd` should import `StoryPhase`, `StoryOutcome`, `StoryAction`, `StoryCmdEvent`, and `story_flag` from **`coop_ipc`**.
> 2. **Attempt + revision binding on `EventKind::StoryCmd`:** To eliminate double-click `ConfirmRetry` jumps and prevent delayed commands from an earlier attempt from affecting a newer attempt, `EventKind::StoryCmd` now packs `attempt_seq` (low 32 bits) and `expected_revision` (high 32 bits) into the existing unused `IpcEvent::u64_a` field (zero change to `IpcEvent` size `80` B or `FILE_SIZE` `74_816` B).
> 3. **Updated DLL helper signatures in `coop_ipc::IpcEvent`:**
>    - Recommended 1-call helper: `IpcEvent::story_cmd_for(snap: &StorySnapshot, action: StoryAction, objective_pos: Option<[f32; 3]>) -> IpcEvent`
>    - Explicit constructors now take `(session_id, mission_seq, attempt_seq, expected_revision[, pos])`:
>      `story_cmd`, `story_confirm_retry`, `story_confirm_abandon`, `story_confirm_complete`, `story_set_objective`, `story_clear_objective`.
>    - `IpcEvent::decode_story_cmd(&self) -> Option<StoryCmdEvent>` returns a typed `StoryCmdEvent { action, session_id, mission_seq, attempt_seq, expected_revision, objective_pos }`.

---

## 1. Coordinated Versions & Incompatibility Rejection

| Layer | Previous | Frozen | Incompatibility Behavior |
| --- | --- | --- | --- |
| Wire protocol (`coop_proto::VERSION`) | `25` | **`26`** | `coop-server` refuses any `Hello` with `client_ver != 26` using `ReliableMsg::Refuse { reason: RefuseReason::BadVersion }`, and BLAKE3 packet opening rejects mismatched header versions (`OpenError::Version`). |
| Shared-memory IPC (`coop_ipc::VERSION`, `MAGIC`) | `24` (`"LARPC24\0"`) | **`25` (`"LARPC25\0"`)** | `Ipc::open_existing` rejects v24 / wrong magic / wrong `struct_size` with `InvalidData`. `Ipc::open` resets stale layouts cleanly. |
| `IpcFile` total size (`coop_ipc::FILE_SIZE`) | `74_688` B | **`74_816` B** | All v24 region offsets (`header`..`veh_look_c2g`) stay byte-identical; `pub story: Region<StorySnapshot>` (`128` B) is appended at byte offset `74_688`. |
| Feature flags (`coop_ipc::feature::DEFAULT`) | Unchanged | **Unchanged** | Reuses existing `feature::MISSION_WINGMAN` without altering `feature::DEFAULT`, keeping launcher and free-roam defaults intact. |

---

## 2. Shared Enumerations (Identical `u8` Discriminants in `coop-ipc` and `coop-proto`)

### 2.1 `StoryPhase` (`#[repr(u8)]`)

| Value | Variant | Meaning (Authoritative for Both Host & Guest GUIs) |
| --- | --- | --- |
| `0` | `StoryPhase::Idle` | Free roam; no active mission and no pending outcome. Free-roam activities work normally. |
| `1` | `StoryPhase::Active` | Live authoritative `Primary` host reports `IN_MISSION = 1`, `IN_CUTSCENE = 0`, `PAUSED = 0`. |
| `2` | `StoryPhase::Cutscene` | Live authoritative `Primary` host reports `IN_MISSION = 1`, `IN_CUTSCENE = 1`. |
| `3` | `StoryPhase::Paused` | Live authoritative `Primary` host reports `IN_MISSION = 1`, `IN_CUTSCENE = 0`, `PAUSED = 1`. |
| `4` | `StoryPhase::PendingOutcome` | Authoritative `Primary` host's `IN_MISSION` dropped `1 -> 0`. **Neutral state — NEVER infers victory.** Waits for explicit Host F1 confirmation or a new mission start. |

Helpers: `StoryPhase::from_u8(u8) -> Option<StoryPhase>`, `StoryPhase::name(self) -> &'static str`, `StoryPhase::is_live_mission(self) -> bool` (`Active | Cutscene | Paused`).

### 2.2 `StoryOutcome` (`#[repr(u8)]`) — Manual Confirmed Outcome Only (No Cash / Balance)

| Value | Variant | Meaning |
| --- | --- | --- |
| `0` | `StoryOutcome::None` | No confirmed outcome recorded for the current/latest session state. |
| `1` | `StoryOutcome::Completed` | Explicitly confirmed completed by the live `Primary` host via F1 (`StoryAction::ConfirmComplete`) while in `PendingOutcome`. |
| `2` | `StoryOutcome::Abandoned` | Explicitly confirmed abandoned/exited by the live `Primary` host via F1 (`StoryAction::ConfirmAbandon`) while in `PendingOutcome`. |
| `3` | `StoryOutcome::HostLeft` | Active or pending mission closed cleanly because the authoritative `Primary` host disconnected, timed out, or left. |

Helpers: `StoryOutcome::from_u8(u8) -> Option<StoryOutcome>`, `StoryOutcome::name(self) -> &'static str`.

### 2.3 `StoryAction` (`#[repr(u8)]`) — Explicit Host F1 Commands

| Value | Variant | Allowed Server Phases | Effect (Requires Exact `session_id`, `mission_seq`, `attempt_seq`, `expected_revision`) |
| --- | --- | --- | --- |
| `1` | `StoryAction::ConfirmRetry` | `Active`, `Cutscene`, `Paused`, `PendingOutcome` (if not already `RETRY_ARMED`) | Increments `attempt_seq` (wrap-safe non-zero), clears any explicit objective (`objective_active = 0`), bumps `revision`. If in `PendingOutcome`, sets `story_flag::RETRY_ARMED` so the next `IN_MISSION` `0 -> 1` resumes the **same** `mission_seq` at the bumped `attempt_seq`. Double-clicks against the prior `(attempt_seq, revision)` are rejected. |
| `2` | `StoryAction::ConfirmAbandon` | `PendingOutcome` only | Transitions `phase -> Idle`, records `last_outcome = Abandoned`, `last_outcome_mission_seq = mission_seq`, `last_outcome_attempt_seq = attempt_seq`, resets active `mission_seq = 0`, `attempt_seq = 0`, clears `RETRY_ARMED` and objective, bumps `revision`. |
| `3` | `StoryAction::ConfirmComplete` | `PendingOutcome` only | Transitions `phase -> Idle`, records `last_outcome = Completed`, `last_outcome_mission_seq = mission_seq`, `last_outcome_attempt_seq = attempt_seq`, resets active `mission_seq = 0`, `attempt_seq = 0`, clears `RETRY_ARMED` and objective, bumps `revision`. |
| `4` | `StoryAction::SetObjective` | `Active`, `Cutscene`, `Paused` only | Sets `objective_active = 1` and `objective_pos = pos` (must be finite and within `±MAX_COORD`, sourced by DLL strictly from the Host's explicitly placed map waypoint). Bumps `revision` if changed. |
| `5` | `StoryAction::ClearObjective` | `Active`, `Cutscene`, `Paused`, `PendingOutcome` (when `objective_active != 0`) | Clears `objective_active = 0`, `objective_pos = [0.0; 3]`, bumps `revision`. |

Helpers: `StoryAction::from_u8(u8) -> Option<StoryAction>`, `StoryAction::name(self) -> &'static str`.

### 2.4 `story_flag` Bitmask (`u8`)

| Bit | Constant | Meaning |
| --- | --- | --- |
| `1 << 0` | `story_flag::RETRY_ARMED` | Set only while `phase == PendingOutcome` after an explicit Host `ConfirmRetry`; cleared when `IN_MISSION` rises or on settle/reset. |
| `1 << 1` | `story_flag::HOST_CONNECTED` | `1` whenever `host_id != 0` (authoritative `Primary` peer is live). |
| `0x03` | `story_flag::KNOWN` | Mask of all valid bits; any other bit is rejected on wire decode. |

---

## 3. Exact IPC Contract (`crates/coop-ipc/src/lib.rs`)

### 3.1 Coherent Seqlock Snapshot: `coop_ipc::StorySnapshot` (`64` bytes, `#[repr(C, align(8))]`)

Stored in `IpcFile::story: Region<StorySnapshot>` at byte offset **`74_688`** (`size_of::<Region<StorySnapshot>>() == 128`).
Accessed through:
- `Ipc::read_story(&self) -> Option<StorySnapshot>` (DLL GUI for both Host and Guest, plus `coop-client inspect`)
- `Ipc::write_story(&self, value: &StorySnapshot)` (`coop-client` writer)

| Offset | Size | Rust Field | Type | Description |
| --- | --- | --- | --- | --- |
| `0` | `1` | `valid` | `u8` | `1` when connected and synced with server; `0` when disconnected or reset. |
| `1` | `1` | `host_id` | `u8` | Authoritative `Primary` host `player_id` (`0` if no `Primary` connected). |
| `2` | `1` | `phase` | `u8` | `StoryPhase` code (`0..=4`). |
| `3` | `1` | `last_outcome` | `u8` | `StoryOutcome` code (`0..=3`). |
| `4` | `1` | `objective_active` | `u8` | `1` iff an explicit Host-marked waypoint objective is active (`0` otherwise). |
| `5` | `1` | `flags` | `u8` | `story_flag::*` bitmask. |
| `6` | `2` | `_pad0` | `[u8; 2]` | Always `[0, 0]`. |
| `8` | `4` | `session_id` | `u32` | Non-zero server story session ID (fresh entropy per server start; advances wrap-safely on Primary host change). |
| `12` | `4` | `mission_seq` | `u32` | Active/pending mission number (`0` when `phase == Idle`; `1`, `2`, ... for consecutive missions, wrap-safe non-zero). |
| `16` | `4` | `attempt_seq` | `u32` | Attempt counter within `mission_seq` (`0` when `phase == Idle`; starts at `1`, incremented by explicit `ConfirmRetry`, wrap-safe non-zero). |
| `20` | `4` | `revision` | `u32` | Non-zero monotonic server revision bumped wrap-safely (`u32::MAX -> 1`) on every authoritative story state transition. |
| `24` | `4` | `last_outcome_mission_seq` | `u32` | `mission_seq` that produced `last_outcome` (`0` when `last_outcome == None`). |
| `28` | `4` | `last_outcome_attempt_seq` | `u32` | `attempt_seq` that produced `last_outcome` (`0` when `last_outcome == None`). |
| `32` | `12` | `objective_pos` | `[f32; 3]` | Explicit Host-marked waypoint `[x, y, z]` when `objective_active != 0`, else `[0.0, 0.0, 0.0]`. |
| `44` | `20` | `_reserved` | `[u8; 20]` | Always zeroed. Strictly no cash/balance/reward fields. |

Helper methods on `StorySnapshot`:
- `is_valid(&self) -> bool`
- `story_phase(&self) -> StoryPhase`
- `story_outcome(&self) -> StoryOutcome`
- `objective(&self) -> Option<[f32; 3]>` (`Some` iff `objective_active != 0` and all 3 coords are finite)
- `is_host(&self, local_player_id: u8) -> bool` (`valid != 0 && host_id != 0 && host_id == local_player_id`)
- `retry_armed(&self) -> bool`
- `host_connected(&self) -> bool`

### 3.2 Host F1 Command Event: `EventKind::StoryCmd = 35` (`game_to_client` SPSC Queue)

Pushed by the DLL (Host F1 menu only) into `ipc.game_to_client()`, drained by `coop-client`, validated locally against the live `StorySnapshot`, and sent reliably to `coop-server`.

Field mapping inside the 80-byte `IpcEvent`:
- `kind`: `EventKind::StoryCmd as u8` (`35`)
- `flags`: `StoryAction as u8` (`1..=5`)
- `u32_a`: `session_id` (copied from current `StorySnapshot::session_id`, non-zero)
- `u32_b`: `mission_seq` (copied from current `StorySnapshot::mission_seq`, non-zero)
- `u64_a`: `u64::from(attempt_seq) | (u64::from(expected_revision) << 32)` (both non-zero, copied from current `StorySnapshot`)
- `f32_a`: `[x, y, z]` for `StoryAction::SetObjective`, `[0.0; 3]` for all other actions
- All other fields: `0`

Decoded struct:
```rust
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoryCmdEvent {
    pub action: StoryAction,
    pub session_id: u32,
    pub mission_seq: u32,
    pub attempt_seq: u32,
    pub expected_revision: u32,
    pub objective_pos: Option<[f32; 3]>,
}
```

Typed constructors and decoder on `IpcEvent`:
- `IpcEvent::story_cmd_for(snap: &StorySnapshot, action: StoryAction, objective_pos: Option<[f32; 3]>) -> IpcEvent`
- `IpcEvent::story_cmd(action: StoryAction, session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32, objective_pos: Option<[f32; 3]>) -> IpcEvent`
- `IpcEvent::story_confirm_retry(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent`
- `IpcEvent::story_confirm_abandon(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent`
- `IpcEvent::story_confirm_complete(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent`
- `IpcEvent::story_set_objective(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32, pos: [f32; 3]) -> IpcEvent`
- `IpcEvent::story_clear_objective(session_id: u32, mission_seq: u32, attempt_seq: u32, expected_revision: u32) -> IpcEvent`
- `IpcEvent::decode_story_cmd(&self) -> Option<StoryCmdEvent>`

#### DLL Usage Rules (Host & Guest)

- **Reading state (both roles):** Poll `ipc.read_story()` alongside `ipc.read_client()`. Use `snap.is_host(local_id)` to render Host F1 confirmation actions vs. Guest mission/objective/regroup cards. Never fabricate objectives when `snap.objective()` is `None`.
- **Sending commands (Host only):** Only offer/emit `EventKind::StoryCmd` when `snap.is_host(local_id)` is `true` and the current `snap.story_phase()` permits the action (see §2.3). Use `IpcEvent::story_cmd_for(&snap, action, pos)` (or pass `snap.session_id, snap.mission_seq, snap.attempt_seq, snap.revision`) so every command is bound end-to-end to the exact attempt and revision displayed to the Host. For `SetObjective`, source `pos` strictly from the Host's active map waypoint (`IS_WAYPOINT_ACTIVE` + `GET_WAYPOINT_COORDS`); never guess or invent coordinates.

---

## 4. Wire Protocol Contract (`crates/coop-proto/src/story.rs` & `lib.rs`, `VERSION = 26`)

Both messages travel on the existing BLAKE3-sealed reliable ACK lane (`ReliableChannel` + `ReplayGuard`, guaranteed delivery, duplicate suppression, MTU-safe):

### 4.1 `ReliableMsg::StoryCmd(StoryCmd)` (`kind::STORY_CMD = 55`, Host Client -> Server)

| Field | Wire Type | Validation |
| --- | --- | --- |
| `action` | `u8` | Must decode to `StoryAction` (`1..=5`). |
| `session_id` | `u32` (LE) | Must be `!= 0`. |
| `mission_seq` | `u32` (LE) | Must be `!= 0`. |
| `attempt_seq` | `u32` (LE) | Must be `!= 0`. |
| `expected_revision` | `u32` (LE) | Must be `!= 0`. |
| `cmd_seq` | `u32` (LE) | Must be `!= 0` (client-monotonic per connection run, wrap-safe `u32::MAX -> 1`). |
| `objective_pos` | `3 × f32` (LE, present iff `action == SetObjective`) | Finite and `|c| <= MAX_COORD` (`20_000.0`). |

Total payload: `21` bytes (`33` bytes for `SetObjective`).

### 4.2 `ReliableMsg::StoryState(StoryState)` (`kind::STORY_STATE = 56`, Server -> All Clients)

| Field | Wire Type | Validation |
| --- | --- | --- |
| `host_id` | `u8` | `0` iff `flags & HOST_CONNECTED == 0`. |
| `phase` | `u8` | Must decode to `StoryPhase` (`0..=4`). |
| `last_outcome` | `u8` | Must decode to `StoryOutcome` (`0..=3`). |
| `flags` | `u8` | `flags & !story_flag::KNOWN == 0`; `RETRY_ARMED` allowed only in `PendingOutcome`. |
| `session_id` | `u32` (LE) | Must be `!= 0`. |
| `mission_seq` | `u32` (LE) | Must be `0` in `Idle`, `> 0` in all non-`Idle` phases. |
| `attempt_seq` | `u32` (LE) | Must be `0` in `Idle`, `> 0` in all non-`Idle` phases. |
| `revision` | `u32` (LE) | Must be `!= 0` (strictly monotonic per server run, wrap-safe `u32::MAX -> 1`). |
| `last_outcome_mission_seq` | `u32` (LE) | Must be `0` when `last_outcome == None`, `> 0` otherwise. |
| `last_outcome_attempt_seq` | `u32` (LE) | Must be `0` when `last_outcome == None`, `> 0` otherwise. |
| `has_objective` | `u8` | `0` or `1`; must be `0` when `phase` is `Idle` or `PendingOutcome`. |
| `objective_pos` | `3 × f32` (LE, iff `has_objective == 1`) | Finite and `|c| <= MAX_COORD`. |

Total payload: `29` bytes (`41` bytes when objective active).

---

## 5. Server Authority, Ordering, Wrap & Anti-Replay Invariants

1. **Live Primary authority only:** Only the connected peer assigned `Protagonist::Primary` may drive mission phases (from validated `PlayerState` flags) or submit `StoryCmd`. Secondary/Guest `IN_MISSION` flags and `StoryCmd` frames are strictly ignored.
2. **Validated flags, no timestamp betting:**
   - Only `PlayerState` frames passing BLAKE3 authentication, `ReplayGuard`, `hdr.run == peer.run`, and wrap-aware per-run `accept_player_state_pkt(pkt_num)` update `StoryCoordinator`.
   - Placeholder loading-screen peds (`model_key == PLACEHOLDER_MODEL_KEY`) are ignored.
   - No wall-clock or `time_ms` auto-completion, auto-expiration, or packet ordering is ever used.
3. **Falling `IN_MISSION` never infers victory:** `Active | Cutscene | Paused` with `IN_MISSION == 0` transitions strictly to `PendingOutcome`, clears any active objective, and waits for explicit Host action or next mission start.
4. **Attempt + revision CAS (zero double-click Retry / zero stale-attempt mutation):**
   - `StoryCmd` must match live `host_id`, `session_id`, `mission_seq`, `attempt_seq`, `expected_revision`, wrap-aware strictly increasing `cmd_seq` (`seq_gt`), and the phase table in §2.3.
   - A double-click `ConfirmRetry` submits two commands bound to `(attempt_seq, revision)`: the first advances `(attempt_seq + 1, revision + 1)`, so the second is rejected immediately.
   - A delayed `ConfirmComplete`, `ConfirmAbandon`, `SetObjective`, or `ClearObjective` created against Attempt 1 can never apply once Attempt 2 (or a newer revision) is active.
5. **Cross-session & wrap-aware client `StoryState` filtering:**
   - `StoryCoordinator` maintains a single server-run-monotonic non-zero `revision` (`u32::MAX -> 1`) across all host handovers.
   - `coop-client` tracks `story_last_rev: Option<u32>` per server connection and accepts incoming `StoryState` only when `prev.is_none_or(|p| seq_gt(st.revision, p))`, rejecting delayed snapshots from a previous `session_id` even after host handover and handling `u32::MAX -> 1` wrap cleanly.
6. **Non-reused `session_id` across server restarts & host handovers:**
   - `coop-server` seeds `StoryCoordinator` with a fresh non-zero entropy ID from `coop_proto::new_run()` on every server startup (never a constant `1`).
   - Host handover advances `session_id` wrap-safely (`u32::MAX -> 1`) and resets `next_mission_seq = 1`.
   - Same-endpoint Host resume preserves `host_id`, `session_id`, `mission_seq`, `attempt_seq`, `phase`, and `objective_pos`, resets per-run `last_cmd_seq`, and replays `StoryState` immediately. Old-run packets remain blocked by `retired_runs` and `hdr.run != peer.run`.
   - Host disconnect / timeout / quit closes active or pending missions cleanly to `Idle` with `host_id = 0` and `last_outcome = HostLeft`.
7. **Second (and Nth) mission generalization:** When the Host enters another mission after settling (or leaving unconfirmed) Mission 1, `IN_MISSION` rising `0 -> 1` (without `RETRY_ARMED`) allocates the next `mission_seq` (`2`, `3`, ...), resets `attempt_seq = 1`, clears `last_outcome`, and runs the exact same generic flow with zero per-mission hardcoding.
8. **Free-roam & Phase 4 activity coexistence:**
   - While `phase == Idle`, free roam and Phase 4 co-op activities operate identically to prior builds.
   - When a live mission starts (`Active | Cutscene | Paused`), any active Phase 4 mini-activity is cancelled cleanly.
   - While `phase != Idle`, `activity::ACTION_START` is ignored (`ACTION_CLAIM_SIM_OWNER`, `ACTION_STOP`, and `ACTION_STATUS` continue functioning normally). Once `phase` returns to `Idle`, activities are immediately available again.

---

## 6. `coop-client inspect --json` Schema Extension

`coop-client inspect --json` adds a top-level `"story"` object derived directly from `Ipc::read_story()`:

```json
"story": {
  "valid": true,
  "host_id": 1,
  "phase": "Active",
  "phase_code": 1,
  "session_id": 2918471042,
  "mission_seq": 1,
  "attempt_seq": 1,
  "revision": 3,
  "retry_armed": false,
  "host_connected": true,
  "objective": [120.000, 240.000, 15.000],
  "last_outcome": "None",
  "last_outcome_code": 0,
  "last_outcome_mission_seq": 0,
  "last_outcome_attempt_seq": 0
}
```

When disconnected or before initial sync, `"valid"` is `false`, `"phase"` is `"Idle"`, `"objective"` is `null`, and all numeric counters are `0`.
