# Local Live QA & Crash Forensic Report (`2.0.0-beta.3`)

- **Build under test:** `2.0.0-beta.3` (protocol `v28`, IPC `v27` / `LARPC27`, `309_952` B, `PopProfile::Full = 4`), packaged locally from `dist/linux/coop-client` (SHA-256 `4ef20895...`) and `dist/shared/larp_coop.dll` (SHA-256 `3d4b6394...`, `1,747,456` B, bit-identical to `target/x86_64-pc-windows-msvc/release/larp_coop.dll`).
- **Scope & constraints:** Strictly read-only live QA, binary symbolization, static call-site audit, and isolated temporary deterministic regression modeling. Zero production source edits, zero test edits, zero package rebuilds, zero commits/pushes, zero game launches/terminations, zero mutations to user saves or launcher `.ini`.
- **Scenario classification:** **P0 Live Crash Blocker — `Full` `Owner -> Mirror` In-Place Vehicle Adoption Unchecked Native Fallback (`0xc0000005` reading `0x28` with `rcx=0` at `title+0x4ec2f65`, called from `larp_coop.dll+0x51e7a` -> `world.rs:3455`).**
- **Outcome:** **BLOCKED BY REAL LIVE CRASH** during `movement-matrix` at `224,088 ms` (`68 ms` after `Owner -> Mirror` handover grace). All remaining live bot scenarios (`follow-owner`, `anim-matrix`, reconnect loops) were immediately halted per safety policy.

---

## 1. Live Pre-Flight & Execution Timeline

| Step | Result | Observed Evidence |
| --- | --- | --- |
| Live IPC header & attach check | **PASS** | `magic: "LARPC27"`, `version: 27`, `struct_size: 309952`, `attach_state: "Attached"`, `server_connected: true`, `assigned_role: "primary"`, `pop_profile: 4` (`Full`), `natives: 299/299`, `local.valid: true`, `local_anim.valid: true` (layer 3 active scenario `0x978f91cc`), `story.phase: "Idle"`, `in_mission: false`, `in_cutscene: false`, `paused: false`, `remote_count: 0`, `rtt_ms: 2`. |
| Continuous `>= 10 s` safety gate | **PASS** | `12.02 s` continuous (`7` samples): `game_heartbeat` `5081 -> 5533` (~`37.6 Hz`), `client_heartbeat` `25481 -> 27344`, `ped_pool_pct: 80..82%`, `veh_pool_pct: 53..78%`, `script_veh_used: 8`, `0` remotes, `0` missions/cutscenes/pauses. |
| `qa/run_free_roam_bot.py --scenario movement-matrix --duration 36 --dry-run` | **PASS** | `secret_source: "launcher-ini"`, `secret_delivery: "stdin-pipe"` (zero CLI/log secret exposure), `server: "127.0.0.1:27060"`, `game_role: "primary"`, `bot_role: "secondary"`, `feature_flags: 63999`, `combat_enabled: true`. |
| `qa/run_free_roam_bot.py --scenario movement-matrix --duration 36` (live) | **FAIL (LIVE GAME CRASH)** | `QABot` (`#2`, `secondary`) joined cleanly (`211.491 s`), stand-in spawned (`212.179 s`), completed phases 1–3 and entered phase 4 (`13.7 s`). At `224,088 ms` (`68 ms` after `Owner -> Mirror` handover grace), the title faulted with `0xc0000005` (`read 0x28: nothing mapped there`, `rcx = 0x0`) at `title+0x4ec2f65`. Four seconds later, `qa-peer` detected frozen owner heartbeats (`owner stopped publishing valid positions`), exited cleanly, and cleaned up only its own temporary bot (`remote_count` returned to `0`). |
| `follow-owner` (`25 s`), `anim-matrix` (`40 s`), reconnect loop | **NOT RUN (ABORTED FOR SAFETY)** | Immediately halted after the fatal crash; no further bots or game instances were launched. |

### Observed Session Metrics Before Crash (`t = 0 .. 224.088 s`)

- **Periodic health (`2.0 m` solo baseline, `t = 141.384 s`):** `tps/min=0.00 (ped=0 stuck=0 veh=0 max_jump=0.0m)`, `relocs=0`, `zones=0 (role_flips=0)`, `col_hold=0(to=0)`, `peaks script_veh=9/100 (cur 8,+1req)`, `veh=555/700 (cur 367)`, `ped=501/600 (cur 484, limit 600)`, `frag=4%`, `pend_veh=0/100`, `ref_pool=64% (cur 55%) [POOL_WARN]`.
- **During `QABot` overlap (`211.491 .. 224.088 s`):**
  - `1` stand-in stuck-recovery relocate (`213.033 s`, `gap 6.6 m`) during phase 1 sprint.
  - Rapid server-driven zone ownership oscillation on cell `(15, 12)`: `ep=2` (`#1 -> #2 OwnerPoolPressure`), `ep=3` (`#2 -> #1 OwnerPaused`), `ep=4` (`#1 -> #2 OwnerPoolPressure`) — `role_flips=2 (rapid<=10s=2)`.
  - Ambient sweeper during `ep=2` Mirror window (`211.798 .. 217.772 s`): `912` queued (`73` pending, `0` unremovable, `107` deduped).
  - Frozen IPC `pop_funnel` snapshot at crash (`ep=4 -> 5`): `vehs_materialized=64`, `peds_materialized=50`, `script_veh_used=67` (header), `ped_pool_used=456/600` (`76%`), `veh_pool_used=441/700` (`58%`), `defer_asking_vehicle=1`, `defer_ped_pool_watermark=1`, `defer_spawn_rate_queued=1`, `create_failures_total=0`, `g2c_dropped=0`, `c2g_dropped=0`.
  - No `anim_cov` summary had flushed before `224.088 s` (session ended mid-phase 4 before the periodic/disconnect summary).
- **Private forensic evidence preserved outside repo:** Crash log, host play-log crash stack/register dump, current-session DLL log slice, redacted client/server log tails, and frozen IPC JSON snapshot were copied read-only into an owner-only (`0700`/`0600`) temporary scratch directory outside the workspace.

---

## 2. Exact Symbolized Call Stack & Binary Proof (`+0x4ec2f65` / `DLL+0xc5781` / `DLL+0x51e7a`)

Note: `dist/shared/larp_coop.dll` is a stripped release PE (`larp_coop.pdb` not generated in the release profile), so every DLL stack frame below was symbolized directly via x86-64 disassembly (`objdump -d -M intel`, `ImageBase = 0x180000000`) cross-checked against `crates/larp-coop-dll/src/` and the `1.0.2.1` decompilation.

### 2.1 Complete Symbolized Stack (`#0 .. #10`)

- **Faulting state (from host play log):** `0xc0000005` (`read 0x28: nothing mapped there`), machine bytes `8b 41 28` (`mov eax, dword ptr [rcx+0x28]`), `rcx = 0x0`, `rdx = 0x74d5e09100000000` (`VEH_PROP_STEERING << 32`), stack native-arg cells at `r14`: entity handle `[0x305aea2362077106, 0x000200146b22818b]`, `steer_bias = 0.0f32`.

| Frame | Exact Offset | Symbolized Function & Exact Instruction Proof |
| --- | --- | --- |
| `#0` | `title+0x4ec2f65` | `FUN_144ec2f60 + 0x5` — `mov eax, dword ptr [rcx+0x28]` (`if (*(int *)(param_1 + 0x28) != 0)`) with `rcx = 0x0` -> **`0xc0000005` reading `0x28`**. |
| `#1` | `title+0x5299cd6` | `FUN_145299ca0 + 0x36` — calls `FUN_144ec2f60(param_1 = 0, param_2 = 0x74d5e09100000000)`. |
| `#2` | `title+0x5299a70` | `FUN_145299a50 + 0x20` (`SetVehControlProp` wrapper) — tail/call into `FUN_145299ca0`. |
| `#3` | `title+0x4a9c293` | `FUN_144a9c210 + 0x83` (`SetVehicleSteerBias` inner) — resolves `lVar1 = FUN_140d35050(&vid)` (non-null live `CVehicle*`), calls `uVar2 = FUN_144ec2d10(*(u32*)(lVar1 + 0x9c))` (`GetVehControlComp`), receives **`0`**, **omits any NULL check**, and passes `0` directly to `FUN_145299a50(0, 0x74d5e09100000000, &local_38, 0x1002, 0)`. |
| `#4` | `title+0x4a94938` | `FUN_144a94900 + 0x38` (`SetVehicleSteerBias` script native handler, hash `0x1611b03c7b2551ee`). |
| `#5` | `larp_coop.dll+0xc5781` | `win::rt::call` — return address immediately after `0x1800c577e: call r15` (`movaps xmm0, [rsp+0x40]`). |
| `#6` | `larp_coop.dll+0x51e7a` | **`win::world::steer_mirror_vehicle` (`crates/larp-coop-dll/src/win/world.rs:3455`)** — exact machine-code sequence at `0x180051d81..0x180051f45`: checks `MirrorVehStage::Here` (`cmp dword [rax-0x60], 2`) -> calls `rt::set_vehicle_controls` (`0x1800c1e60`) -> tests `al` -> on `false`, loads `dx = 0xa8` (`Native::SetVehicleSteerBias`, enum index `168`) and calls `rt::call` (`0x1800c55e0`, returning to **`+0x51e7a`**) -> immediately followed at `0x180051e81..0x180051f45` by `mv.handbrake` check (`cmp al, 2` for `None`) -> `mov dx, 0x81` (`Native::SetVehicleHandbrake`, enum index `129`) -> `call rt::call`! |
| `#7` | `larp_coop.dll+0x5c227` | `win::world::World::tick` — return address of `call 0x18004ce80` (`tick_mirror_vehicles`), followed immediately by `call 0x180044c50` (`tick_mirror_peds`). |
| `#8` | `larp_coop.dll+0xe1918` | `win::game::tick` — return address of `call 0x180057a10` (`World::tick`). |
| `#9` | `larp_coop.dll+0x1091ad` | Script-thread lock wrapper (`LockEnter` `+0x4b40` -> `call 0x1800c8990` -> `LockLeave` `+0x4d9dab0`). |
| `#10` | `larp_coop.dll+0x10c33f` | Script-thread ride callback trampoline (`call 0x180108ee0`). |

### 2.2 Proven by Stack & Binary vs. Bounded Hypothesis

| Fact | Evidentiary Status | Exact Proof / Limit |
| --- | --- | --- |
| Faulting read is `0x28` with `rcx = 0` (`mov eax, [rcx+0x28]`) inside `FUN_144ec2f60+0x5`, reached from `SetVehicleSteerBias` (`#4 +0x4a94938`) via `rt::call` (`#5 DLL+0xc5781`). | **PROVEN (Stack + Registers + Decomp)** | Play log register/instruction dump (`8b 41 28`, `rcx=0`, `rdx=0x74d5e09100000000`) + `1.0.2.1` decompilation. |
| The exact DLL call site that crashed is `crates/larp-coop-dll/src/win/world.rs:3455` (`steer_mirror_vehicle`), NOT `vehicles.rs:307/1228/1362`. | **PROVEN (Stack `#6` + Disassembly)** | Frame `#6` (`DLL+0x51e7a`) sits inside `steer_mirror_vehicle` right after `call 0x1800c1e60` (`rt::set_vehicle_controls`) -> `mov dx, 0xa8` (`SetVehicleSteerBias`) -> `call 0x1800c55e0` (`rt::call`), inside `World::tick` (`#7 +0x5c227`). |
| The crashing vehicle handle `[0x305aea2362077106, 0x000200146b22818b]` was a live `CVehicle*` in the engine handle table whose `GetVehControlComp(entity_num)` returned `0` (`NULL`). | **PROVEN (Decomp + Stack)** | `FUN_144a9c210` only enters `FUN_145299a50` when `lVar1 = FUN_140d35050(&vid) != 0`; `rcx = 0` at `#0` proves `FUN_144ec2d10(*(u32*)(lVar1 + 0x9c))` returned `0`. |
| Breadcrumbs `[50..63]` prove this vehicle was adopted in place on the same tick during `Owner -> Mirror` handover grace (`world.rs:2576-2599 -> 2767 -> 3455`). | **PROVEN (VEH Breadcrumbs + Disassembly)** | `[50] SetEntityAsMissionEntity`, `[51] SetEntityLoadCollisionFlag`, `[58] SetVehicleSiren` (`mv.siren == None`), `[60] IsVehicleOnAllWheels`, `[63] SetVehicleSteerBias` all within `224,088 ms`. |
| `SetVehicleHandbrake` (`world.rs:3459`, `DLL+0x51f3a`) would have crashed immediately on the very next instruction if `SetVehicleSteerBias` had been skipped. | **PROVEN (Decomp + Disassembly)** | `FUN_145e8b6b0` omits NULL check on `FUN_144ec2d10` before `FUN_145299b00 -> FUN_144fcf9d0 / FUN_145299a50`, and `DLL+0x51e85` branches into `mov dx, 0x81` whenever `mv.handbrake == None` (always true on freshly adopted vehicles). |
| Exact vehicle subtype/model behind handle `0x000200146b22818b` (e.g., trailer, rail car, unpowered/static vehicle, or mid-teardown vehicle). | **HYPOTHESIS (Unlogged in crash dump)** | Adoption does not log per-entity model hash or `vehicle_type`. Notably, `VehicleKind::from_vehicle_type` maps unknown/trailer/train types to `None`, which `world.rs:1971` defaults to `VehicleKind::Ground` (`on_wheels() == true`, matching `[60] IsVehicleOnAllWheels`). The safe fix guards on `GetVehControlComp` directly and does not rely on model allow/deny lists. |

---

## 3. Exhaustive Static Audit of ALL `SetVehicleSteerBias` & `SetVehicleHandbrake` Sites

### 3.1 Decomp Audit of All `60` Vehicle Natives in `crates/larp-coop-dll/src/native.rs`

Checking all `60` vehicle-related natives (1-level and 2-level call chains) in the `1.0.2.1` decompilation proves **exactly two** natives call `FUN_144ec2d10` (`GetVehControlComp`) without a NULL check:
- `SetVehicleSteerBias` (`+0x4a94900` -> `FUN_144a9c210` -> `FUN_145299a50` -> `FUN_144ec2f60+5`) — **UNSAFE ON `comp == 0`**.
- `SetVehicleHandbrake` (`+0x4a93540` -> `FUN_145e8b6b0` -> `FUN_145299b00` -> `FUN_144fcf9d0` / `FUN_145299a50`) — **UNSAFE ON `comp == 0`**.
- `IsVehicleInBurnout` (`+0x4a8a220` -> `FUN_144aa76a0`), `SetVehicleBrakeLights`, `SetVehicleSiren`, `SetSirenWithNoDriver`, and `SetVehicleForwardSpeed` all check component pointers against `0` inside the title binary.

### 3.2 Complete Static Audit of All `10` Call Sites Across `crates/` (`0/10` Guarded in `2.0.0-beta.3`)

| # | Call Site | Native | Preceded by `set_vehicle_controls`? | Component `0x0C` Guard? | Comparison & Risk Assessment |
| --- | --- | --- | --- | --- | --- |
| 1 | `crates/larp-coop-dll/src/win/world.rs:3455` | `SetVehicleSteerBias` | Yes (fallback on `false`) | **NO** | **CRASHED HERE (`#6 DLL+0x51e7a`).** `bool` return conflates `NoControlComponent` with `SitesUnavailable`. |
| 2 | `crates/larp-coop-dll/src/win/world.rs:3459` | `SetVehicleHandbrake` | Yes (runs unconditionally on state change) | **NO** | **NEXT INSTRUCTION (`DLL+0x51f3a`).** Redundant when ECS succeeded; fatal when `comp == 0`. |
| 3 | `crates/larp-coop-dll/src/win/vehicles.rs:303` | `SetVehicleHandbrake` | No (runs BEFORE line 305) | **NO** | `let_go(id)` on shared vehicle release; fatal if a non-`0x0C` vehicle is ever bound/released. |
| 4 | `crates/larp-coop-dll/src/win/vehicles.rs:307` | `SetVehicleSteerBias` | Yes (line 305, return ignored!) | **NO** | `let_go(id)` calls `SetVehicleSteerBias(0.0)` **unconditionally** even when `set_vehicle_controls` ran or returned `false`! |
| 5 | `crates/larp-coop-dll/src/win/vehicles.rs:1228` | `SetVehicleSteerBias` | Yes (line 1224, return ignored!) | **NO** | `local_driver` handoff calls `SetVehicleSteerBias(0.0)` unconditionally whenever `p.steer_bias != 0.0`! |
| 6 | `crates/larp-coop-dll/src/win/vehicles.rs:1362` | `SetVehicleSteerBias` | Yes (`if !wrote_controls`) | **NO** | **Identical buggy fallback pattern to `world.rs:3455`** for shared vehicle proxies! |
| 7 | `crates/larp-coop-dll/src/win/vehicles.rs:1579` | `SetVehicleHandbrake` | No (`set_handbrake` helper; called at `1245`, `1252`, `1364`) | **NO** | Runs right after line `1362` and during boarding; fatal on any Component-`0x0C`-less shared vehicle proxy. |
| 8 | `crates/larp-coop-dll/src/win/game.rs:4723` | `SetVehicleHandbrake` | No | **NO** | `restore_muted_entities`: unfreezes local vehicle on mute release; fatal if player is in/on a non-`0x0C` vehicle. |
| 9 | `crates/larp-coop-dll/src/win/game.rs:5450` | `SetVehicleHandbrake` | No | **NO** | Mute vehicle transition (`old_veh`); same latent risk. |
| 10 | `crates/larp-coop-dll/src/win/game.rs:5456` | `SetVehicleHandbrake` | No | **NO** | Mute vehicle freeze (`veh`); same latent risk. |

### 3.3 Secondary Lifecycle & Trigger Findings

1. **Historical logs (`26,858` lines):** `full_pop: Owner -> Mirror handover grace active` appeared for the **very first time** at line `26,855` (`224.020 s` in this Beta.3 run). Earlier `alpha.56` / `beta.1` sessions used capped `Light` profiles (`<= 12` vehicles) and never performed Full-pool `Owner -> Mirror` in-place adoption.
2. **Secondary trigger (`coop-server` `OwnerPoolPressure` under `QABot`):** `crates/coop-server/src/server.rs:684-689` marks only `"TestBot"` (`HEADLESS_BOT_NAME`) as `is_headless_bot`, not `"QABot"`. Because Host `#1` naturally sat at `ped_pool_pct = 80..82%` (`> OWNER_POOL_PRESSURE_PCT = 75%`) while headless `QABot` reported `0%`, `coop-server` migrated cell `(15, 12)` ownership `#1 -> #2 -> #1 -> #2` in `13 s`, exposing `Owner -> Mirror` during a 1-instance trial. **This was only the trigger:** any real 2-player `Full` session performing legitimate `Owner -> Mirror` handover (or mirroring/sharing any non-`0x0C` vehicle) hits the exact same fatal crash until all 10 DLL sites are guarded.
3. **Exact-ID adoption slot check (`win/world.rs:2553`):** `owner_id_to_veh_rec` checks `exists(prev_id)` and `rt::model_key(prev_rec) == Some(slot.model_hash)` but does not re-verify `rt::script_id(prev_rec) == Some(prev_id)`. While not the cause here (`FUN_144a9c210` resolved `vid` fresh), verifying `script_id(prev_rec) == Some(prev_id)` closes latent pool-slot reuse mismatches.
4. **Breadcrumb handle visibility (`win/rt.rs:215`):** `Entity` is `[u64; 2]` where `id[0]` (`0x305aea2362077106`) is shared across world entities and `id[1]` (`0x000200146b22818b`) identifies the instance. Logging `id[1]` in entity breadcrumbs would make future forensic dumps identify distinct entities directly.

---

## 4. Isolated Temporary Deterministic Regression (Executed Offline, Zero Game Calls)

Without modifying any production or test file in the repository, an isolated temporary Rust regression binary was compiled and executed in `/tmp` modeling both the exact `2.0.0-beta.3` unchecked fallback path and the proposed 3-state `VehControlWrite` guard across all required scenarios (zero real game calls):

| Case | Scenario Modeled | Result | Verified Assertions |
| --- | --- | --- | --- |
| `CASE_0_BETA3_REPRO` | Exact `2.0.0-beta.3` `world.rs:3454-3460` model on a `has_comp_0c = false` vehicle | **PASS (REPRODUCED)** | `ecs_writes = 0`, `steer_bias_calls = 1`, `handbrake_calls = 1`, `null_deref_crashes = 2` (deterministically reproduces BOTH unchecked NULL dereferences). |
| `CASE_1_NO_COMP_0C` | Entity without ECS Component `0x0C` (`slot = 0xffff` AND non-`0x40000` archetype) | **PASS** | `ecs_writes = 0`, `steer_bias_calls = 0`, `handbrake_calls = 0`, `null_deref_crashes = 0`, `velocity_calls = 2` (velocity/rotation steering continues cleanly). |
| `CASE_2_SITES_UNAVAILABLE` | Unknown / unavailable ECS sites (`sites_ok = false`) on a valid vehicle | **PASS** | `ecs_writes = 0`, `steer_bias_calls = 1`, `handbrake_calls = 1`, `null_deref_crashes = 0` (native fallback preserved cleanly when ECS sites are unavailable). |
| `CASE_3_VALID_COMP_0C` | Valid Component `0x0C` vehicle (`sites_ok = true`, `has_comp_0c = true`) | **PASS** | `ecs_writes = 1`, `steer_bias_calls = 0`, `handbrake_calls = 0`, `null_deref_crashes = 0` (no redundant native handbrake call). |
| `CASE_4_OWNER_TO_MIRROR_ROTATION` | `64`-vehicle `Owner -> Mirror` in-place adoption rotation with 63 normal cars, 1 non-`0x0C` vehicle (`0x000200146b22818b`), and 1 stale reused `prev_rec` slot | **PASS** | `64/64` adopted cleanly, stale reused slot rejected and rebound to live record, `63` ECS writes, `0` `SetVehicleSteerBias` calls, `0` `SetVehicleHandbrake` calls, `0` crashes, `64/64` velocity updates. |

---

## 5. Minimal Safe Fix Proposal (Not Applied Yet — Awaiting Approval)

Zero wire or IPC ABI changes are required:

1. **DLL — 3-state ECS control writer + read-only Component `0x0C` probe (`crates/larp-coop-dll/src/win/rt.rs`):**
   - Return `VehControlWrite::{Applied, NoControlComponent, SitesUnavailable}` from `rt::set_vehicle_controls(...)`.
   - Provide `rt::has_vehicle_control_comp(veh_ptr: usize) -> Option<bool>` and `rt::entity_has_vehicle_control_comp(id: Entity) -> Option<bool>` (`Some(false)` = confirmed absent, `Some(true)` = confirmed present, `None` = sites unavailable).
2. **DLL — Guard ALL `10` call sites (`world.rs:3455/3459`, `vehicles.rs:303/307/1228/1362/1579`, `game.rs:4723/5450/5456`):**
   - On `Applied`: skip both `SetVehicleSteerBias` and `SetVehicleHandbrake` (handbrake is already written via `VEH_PROP_HANDBRAKE`).
   - On `NoControlComponent`: skip both `SetVehicleSteerBias` and `SetVehicleHandbrake` unconditionally; continue velocity/rotation steering cleanly.
   - On `SitesUnavailable` (or handle-only callers like `vehicles.rs::let_go` and `game.rs` mute): call either native only if `entity_has_vehicle_control_comp(id) != Some(false)`.
3. **DLL — Exact-ID adoption hardening (`crates/larp-coop-dll/src/win/world.rs:2553`):**
   - Require `rt::script_id(prev_rec) == Some(prev_id)` before adopting `(prev_rec, prev_id)` directly from `owner_id_to_veh_rec`.
4. **Server — Prevent unattached/headless bots from stealing ownership (`crates/coop-server/src/server.rs` / `zones.rs`):**
   - Treat non-`sim_owner` peers that have not reported live attached pool telemetry (including `"QABot"`) as ineligible to trigger `OwnerPoolPressure` away from an attached Primary Host.
5. **Post-fix verification:** Add the 4 deterministic unit tests above to `larp-coop-dll` (and 1 `OwnerPoolPressure` test to `coop-server`), rebuild & re-package, then re-test live `Owner -> Mirror` in `Full` followed by `movement-matrix` (`36 s`), `follow-owner` (`25 s`), and `anim-matrix` (`40 s`).
