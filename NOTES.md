# NOTES — larp-coop engineering log

Rule followed throughout: *verify, then claim*. Every statement is in one of three lists: **verified by tests that
ran**, **verified in a real `larp.exe` run**, or **still to confirm**. Unknowns are written as `unknown`.

## 0. v2.0.0-alpha.2 — Phase 2 (shared vehicles, network ownership) + Phase 3 (impacts, ragdoll, revive, wanted, held clock)

Status: **verified by tests that ran** (below); **not yet run live** in `larp.exe`. Ambient traffic / pedestrian
mirroring (Phase 4) stays OFF.

### Script commands added (build 1.0.2.1, read only)

Each id was searched in the target binary's `.text` as the handler's own id write (`mov rcx, imm64 ; mov [rax], rcx`
in the negative-count branch after `cmp dword [rcx+10h], 0`), and each was found **exactly once**, in exactly one
`RUNTIME_FUNCTION` of the exception directory. The same scan finds the known `GET_GAME_TIMER` at `+0x3e85810` and
`HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY` at `+0x3c0d1a0`, as the table already had them. At run time every handler is still
checked by its id before use (`native::is_handler`).

| Command | Id | Handler | Cells (as the handler reads them) |
|---|---|---|---|
| `APPLY_DAMAGE_TO_PED` | `0x29c0e72b968ea831` | `+0x4bd88b0` | ped (2), amount, bone, source entity (2), bool, weapon (8) |
| `GET_PED_LAST_DAMAGE_BONE` | `0x42615b6328a69f09` | `+0x4bdcfe0` | ped (2), `*mut i64` -> bool |
| `PAUSE_CLOCK` | `0x6d40c881b2e5a6f3` | `+0x3cd53c0` | paused, int |
| `NETWORK_RESURRECT_LOCAL_PLAYER` | `0x557c530415dc3b61` | `+0x4c15360` | vector (2), heading (radians), int, unused, vector (2), bool |
| `IS_PED_GETTING_UP` | `0x0d0ff113d58b1e2a` | `+0x44c0660` | ped (2) -> bool |
| `GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS` | `0xea19d1f9563aa0e3` | `+0x4a84370` | vehicle (2) -> int |
| `SET_ENTITY_MAX_HEALTH` | `0x7a68274ae9918309` | `+0x3c14790` | entity (2), int |

The cell layouts of `APPLY_DAMAGE_TO_PED`, `PAUSE_CLOCK` and `NETWORK_RESURRECT_LOCAL_PLAYER` follow the
GPL-3.0-or-later `sixm` mod's live-verified notes for this build (see NOTICE.md); its crate is **not** a dependency.

### What changed

- **Protocol v21** (`coop-proto`): `PlayerState` carries `vehicle_net_id` + `seat` (only while `IN_VEHICLE`), a
  wrapping `shots` count and the `RAGDOLL` flag; unreliable `VehicleState` (51 B body); reliable `VehicleRegister`,
  `VehicleSpawned`, `VehicleRequestControl`, `VehicleOwnerChanged`, `VehicleDespawn`, `Impact`, `ReviveState`,
  `WantedReport`, `WantedLevel`, `Explosion`. Every message round-trips under the 1100 B MTU; bad seats, damage over
  1000, wanted over 6, unknown vehicle flags and absurd velocities are refused.
- **IPC v21** (`coop-ipc`, 14 976 B, offsets pinned by `const` asserts): header telemetry (`vehicle_count`,
  `local_revive`, `revive_pct`, `party_wanted`), `LocalSnapshot` 968 B (seat, wanted, up to 4 owned vehicles),
  `ClientState` 3216 B (party state + 8 jitter-buffered `VehicleSlot`s), new SPSC events. Feature flags `REVIVE`
  (bit 11) and `SHARED_WANTED` (bit 12); `feature::DEFAULT` = Phase 1 + vehicles, combat, revive, shared wanted.
- **coop-server**: `VehicleRegistry` (canonical ids, dedup within 3 m of the same model, atomic `request_control`
  refused while the owner drives, migration to the driver / an occupant / the nearest player on disconnect or past
  150 m with 10 m hysteresis, stale cleanup after 120 s, owner-only state relay); `ImpactGate` (target exists, not
  self, reach 12 m melee / 40 m vehicle / 300 m bullet and explosion, 30 per second per attacker); `ReviveBook`
  (Alive / Downed / Reviving / Dead from the players' own states: a crouching teammate within 2.5 m for 4 s, bleed-out
  45 s, an interrupted revive falls back to Downed, a 3 s grace after a revive); `WantedBook` (party = max of reports
  at the current epoch; clears only when everyone cleared); explosions relayed (8 per second per player).
- **coop-client**: vehicle book with a `VehicleTrack` jitter buffer per vehicle (100 ms delay, restarts on owner
  change), owned vehicles streamed at 30 Hz, all Phase 2/3 events carried both ways, `inspect --json` shows them.
- **larp_coop.dll**: `vehicle.rs` (collision gate, suspension-friendly steering with the 15° full-rotation rule,
  downward speed floor on wheels, handbrake below 0.35 m/s, `someone_ahead` yield, boarding guard, handoff, adopt
  before spawn), `combat.rs` (health buffer, impact kinds, 600 ms impact hold, damage cells; weapon/aim/gunfire and
  explosion visuals adapted from earlier GPL-3.0 code, weapons given by script commands only), `party.rs` (paused
  clock set once a second, revive & clean respawn with retry and a 60 s orphan fallback, wanted applied once per
  epoch); `win/vehicles.rs` and `win/fight.rs` on the script thread, every phase recorded for the VEH crash guard
  (`VEHICLE_OWNED`, `VEHICLE_PROXY`, `VEHICLE_SEAT`, `COMBAT_HITS`, `COMBAT_APPLY`, `WEAPONS`, `REVIVE`, `WANTED`,
  `CLOCK_HOLD`). Proxies respect the `RequestModel` cap (≤ 2), the vehicle pool ceiling (< 80 %), one new proxy per
  750 ms, and pause during cutscenes and character switches. Clones are never tasked while ragdolled or getting up.
- **coop-launcher**: toggles `Vehicles`, `Combat & Impacts`, `Revive`, `Shared Wanted`; live line
  `Vehicles: N shared · Revive: … · Wanted ★…`.

### Verified by tests that ran (2026-12-07)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | all green: proto 18, ipc 4 + 3, server 13 + CLI 1, client 2 end-to-end (Phase 1 lifecycle; Phase 2/3: register, zero-duplication register, driver handoff, impact routing and reach drop, explosion relay, revive, shared wanted, despawn), dll 103, launcher 17 |
| `cargo clippy --offline --locked --all-targets -- -D warnings` | clean on `x86_64-unknown-linux-gnu` and `x86_64-pc-windows-msvc` |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK` (DLL imports only `kernel32`, `ntdll`, `api-ms-win-core-synch`) |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK` (IPC v21 inspect verified in the extracted package) |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (dll 107 + `load_dll` under Wine; Linux↔Wine v21 header 14 976 B) |
| Zero-leak audit | forbidden-term and Spanish grep over the repository: 0 matches; `strings -a` on all 7 binaries: 0 matches (launchers: only the known third-party Unicode script table) |

### Unknown until a live run

- Whether a proxy's `SET_ENTITY_VELOCITY` steering with the handbrake rule looks smooth on this title's wheel
  physics; whether `IS_VEHICLE_ON_ALL_WHEELS` is reliable for bikes.
- Whether `APPLY_DAMAGE_TO_PED` with the attacker's clone as source plays the stagger / knockdown on the owner (the
  `sixm` notes say yes for health and attribution).
- Whether `NETWORK_RESURRECT_LOCAL_PLAYER` is clean after the title's own death sequence started (it is retried every
  5 s; the role switch's 500 ms post-respawn restore still applies).
- Whether `RAISE_PLAYER_WANTED_LEVEL` to the party's level brings police as expected on the second game.
- Seat indices above 2 on large vehicles.

## 1. Target identity

| Field | Value | How it is used |
|---|---|---|
| Target | The target title binary, **build 1.0.2.1**, as mapped by `larp` (`larp-image-b99f876b74d4a77f.dll`) | Module-name hint |
| BLAKE3 of the binary (what `larp` checks) | `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93` | Logged |
| PE `TimeDateStamp` / `SizeOfImage` | `0x6AF783D4` / `0x0B06D000` | Image search fallback |
| Two ridden script commands | ids `0x582c0998b0981713` @ `+0x3e85810`, `0xd1f0e9882bd42914` @ `+0x3c07510` | Build check (`title_by`) and the ride |
| Protagonist model keys | primary `0xfbf1dae41545b75d`, secondary `0x6b13b6b43f959856` | Seen live (section 6) |
| SHA-256 of the binary | `unknown` (not needed) | — |

## 2. Architecture

```
larp-coop/
├── Cargo.toml / Cargo.lock / rust-toolchain.toml (1.98.1, both targets)
├── env-msvc.sh        MSVC cross-compilation (MSVC_SYSROOT), path remapping, reproducible PE flags
├── build-all.sh       3 release binaries → dist/ (+ file, SHA-256, imports, strings check)
├── package-all.sh     Windows zip + Linux tar.gz, verified
├── test-chaos.sh      network chaos QA through the coop-anything relay (CHAOS_PY)
├── test-wine.sh       Windows tests under Wine, Linux↔Wine shared file, package .bat files
├── qa/chaos_check.py  assertions of test-chaos.sh
├── packaging/         sources of the player packages (English, CRLF applied for Windows)
├── LICENSE            GPL-3.0 (verbatim)      NOTICE.md  third-party material
└── crates/
    ├── coop-proto/    protocol v2 (no unsafe): messages (incl. layered Appearance, Waypoint, Revive, WorldNpcs, NpcHit, PartyReward), combat/stance/mission bits in every state, Protagonist, BLAKE3 seal, replay window, adaptive interpolation, bot
    ├── coop-ipc/      7936-byte shared file (v6), two seqlock regions, mmap (Linux) / CreateFileW+MapViewOfFile (Windows)
    ├── coop-bridge/   binary: host | join | bot | inspect (+ hidden qa-track); revive & reward relays; tests/{revive,block3}.rs (two real bridges)
    └── larp-coop-dll/ cdylib larp_coop.dll: pure logic (tested on Linux) + win/ (cfg(windows))
```

Flow: `larp.exe` (no network) ⇄ `larp_coop.dll` ⇄ **shared file** ⇄ `coop-bridge` ⇄ sealed UDP ⇄ the other player's
`coop-bridge`.

### 2.1 coop-proto
- `Protagonist { Any = 0, Primary = 1, Secondary = 2 }`; `parse` accepts `primary`/`p1`/`a`/`1`,
  `secondary`/`p2`/`b`/`2`, `auto`/`any`/`0`. `assign_role`: a free request is granted; `auto` or a clash with the
  host gets the complement; with both taken (a third player) the request stands.
- Messages: `Hello`, `Welcome`, `State`, `World`, `Ping`/`Pong`, `Roster`, `Leave`, `Refuse`, `Appearance` (layered clothing items + palette swatches, capped at 64 items: 527 bytes of body, one datagram), `Waypoint` (kind 11: `player`, `active`, and the position only while active — 2 or 14 bytes; finite coordinates within `±20 000 m`, `active` 0/1, no trailing bytes); strict decoding. **Version 2** (Block 2): every `State` also carries `weapon` (u32), `shots` (a wrapping u8 counter), `health_pct` (u8, refused above 100) and `pose` (u16 bits `DUCKING` 1, `CLIMBING` 2, `VAULTING` 4, `DIVING` 8, `AIMING` 16, `DOWNED` 32, reserved `IN_MISSION` 64 and `IN_CUTSCENE` 128; unknown bits refused), then `aim_at` (12 bytes, within `±20 000 m`) only while `AIMING`: 8 or 20 bytes more per state; `Revive { from, target, seq }` (kind 12, 6 bytes). Bridges of version 1 and 2 refuse each other (`Refuse(Version)` / `bad_version`).
- Seal: 12-byte clear header, body XORed with a BLAKE3 XOF keyed stream, 16-byte BLAKE3 tag compared in constant
  time; replay window of 64 per `(sender, run)`.
- Interpolation: 32 samples per remote, skew from the least-delayed packet, lerp + short-way angles, coasting ≤ 250 ms,
  snap > 25 m, stale after 3.5 s; never blended across getting into/out of a vehicle (`IN_VEHICLE` differs) or a
  change of character model: the nearer state is shown whole (`Shown::Boundary`); weapon, shot counter, health
  percentage and pose bits always come from the nearer state (never blended, so the counter only moves forward), and
  the aim point is blended only between two aiming states. **Adaptive delay** (default): lateness against the 10th percentile of the last
  2.5 s of transit times, target `2.5·p90 + 110 ms`, clamped 100–260 ms, slewing +30/−10 ms/s, starting at 160 ms.
  (A strict minimum as baseline let one reordered packet inflate the delay to 260 ms — seen in a chaos run.)
- Bot: deterministic by Unix time; on foot (walk 5 s, run 4 s, still 2 s) or `vehicle_demo` (walk 2 s, run 2 s,
  drive 4 s, driver's seat); `Follow` re-centres the orbit on a wandering player (> 25 m, 4 m/s).

### 2.2 coop-ipc (version 8, 9344 bytes, offsets pinned by `const` asserts)
`Header` (64 B: `"LARPCOOP"`, version 8, size) · `Region<GameToBridge>` at 64 (written by the DLL only) ·
`Region<BridgeToGame>` at 2304 (written by the bridge only). Seqlock: CAS even→odd, `fence(Release)`, word copies with
relaxed `AtomicU64`, even store with `Release`; readers retry 64 times and never block; a writer that finds an odd
sequence left by a dead writer takes it over. Flags: `SPAWN_ENABLED` 1, `CLOCK_SYNC` 2, `BESIDE_HOST` 4,
`MAP_BLIPS` 8, `DEDUP_SECONDARY` 16, `COMBAT_MIRROR` 32, `SHARE_CASH` 64. Version 6 (Block 3) appends to
`GameToBridge` (1472 B) and `BridgeToGame` (6224 B): `mirror_npcs` (`[MirrorNpcSnapshot; 12]`, 32 B each) +
`mirror_npcs_seq`/`mirror_npcs_count`, `npc_hits` (`[NpcHitSnapshot; 8]`, 8 B each, ring indexed by `hit_slot`) +
`npc_hit_seq` (plus `npc_hit_from: [u8; 8]` on `BridgeToGame`), `party_reward_seq`/`party_reward_amount` (cumulative
running total), `local_cash: i64` (`-1` while unknown) and `cutscene_hold: u8` on `GameToBridge`. Whichever side opens
a file with another version's header lays it out anew (version 6, 7936 bytes); a side of the old version that is still
running does not notice and keeps its old layout, so **restart the bridges after updating the DLL** (and the reverse).

### 2.3 coop-bridge
`host` (default role primary, name Player1), `join` (secondary, Player2), `bot` (secondary, CoopBot). Spawn, map
blips and companion dedup are on by default; a joining game also gets clock sync and beside-host; each has a `--no-*`
switch. Local state from the game sent as soon as each new 30 Hz sample is read (at most one per 30 ms, 40 ms with
more than 4 players, at least one per 50 ms; synthetic sources keep 20 Hz), ping/roster/world at 1 Hz, `LOST_MS` 8 s with `Hello` every 500 ms, remotes written to
the shared file at 50 Hz, `--status-json` every 500 ms. Waypoints: the local one (from the file while the DLL is live
and the player in the world; `--fake-waypoint x,y,z` with `--fake-pos` for headless tests; none for a bot) is sent
when set, moved > 2 m on the map, or cleared, at once to a newcomer (the host also sends it the others' set
waypoints), and every 5 s; the host relays each client's; every remote's goes into its slot; `inspect` (text and
JSON) and `--status-json` show them. Revives (`revive.rs`): a change of the DLL's `revive_target_seq` (the first
reading only sets the start, and a game that went away starts afresh) is sent as `Revive` at once and twice more
250 ms apart; the host takes one aimed at itself, or relays it to the target client; each `(from, seq)` is taken
once and bumps `revive_received_seq`. `inspect` shows weapon, shots, health %, pose bits, aim point, name tags and
both revive counters; `--status-json` the remotes' combat fields and `revives_received`.

### 2.4 larp-coop-dll
- Pure modules (Linux tests): `native` (124 command ids/offsets, handler table of 160 + PE exception-directory scans for secondary ped, visibility, waypoint, and `CHANGE_PLAYER_PED`), `layout` (30 engine
  sites incl. `GetPedInventoryComp`/`SubmitWeaponAcq` with 0x90-byte `WeaponAcqRequest`, `GetLocalPlayerInventory`/`CashBalance`/`GrantCash` with 0x40-byte `CashGrantRequest`, layered MetaPed outfit helpers `ModelSex`/`ItemHandle`/`ItemHandlePalette`/`LayerPriority`, records, vehicle & ped pool checks), `title` (PE64 parsing, `title_by`, signatures), `walk` (walking plan, model
  choice, death transitions, `foot_plan` stand/turn/walk, `StuckWatch`), `stance` (`StanceTracker`: copied jumps, walking held 800 ms, level check 1 s after a move, `off_level`; pose bits: climbs/vaults copied with the walk held 1.2 s, still crouches and downed players re-crouched every second), `combat` (`joaat`, camera aim point in radians, `ShotCounter`, `GunfirePacer`, `aim_order`/`aim_retask`, 12/13-cell layouts, `WeaponSync`), `down` (`DownState`, `ReviveWatch`, `health_pct`, `DOWN_CONTROLS`), `mission` (`StoryWatch` debouncing, `role_switch_gate`, `dedup_allowed`, `CutsceneHold`), `mirror` (`HostMirror`, `IdBook`, `GuestMirror`, `plan_mirrors`, `mirror_move`, `HitTrap`, `HitQueue`), `economy` (`PayoutWatch`, `GrantQueue`), `vehicle` (`Car` state machine over a `CarWorld` trait, `steer` capped glide with gravity on the ground, `blend_rotation`, `warp_limit`, seats, `plan_drive` share/adopt/range, `LeaveTimer`,
  `SeatCheck`/`seat_fix` with the seat-free wait), `outfit` (`OutfitSync`: lacking items within the 24-layer cap, batches, read-back), `protagonist` (`SecondaryDedup`, `LocalRoleSwitch`, known models, outfit probe, appearance hash), `map` (blip styles, keeper script, `WAYPOINT_BLIP_STYLES`, `plan_waypoint_blips`), `beside`, `tune`.
- `win/`: `DllMain` (keep handle, disable thread calls, start the worker — nothing else under the loader lock); log
  with flush; worker: 250 ms polling (module list + `title_by`, else a `VirtualQuery` sweep for the PE stamp/size),
  read-only wait for the script thread count > 0 (or `LARP_COOP_ATTACH_DELAY_MS`), then the ride (a trampoline page
  within ±2 GiB, other threads suspended and checked by `Rip`, one 8-byte store in one cache line,
  `FlushInstructionCache`, `BUSY` guard, 10 ms pacing, `catch_unwind`); `game::tick` does sampling, stand-ins,
  vehicles, blips, beside-host, clock/weather, companion dedup, live tuning.
- It never opens a socket and imports only `kernel32`, `ntdll`, `api-ms-win-core-synch` (static CRT).

## 3. Decisions
1. The DLL does not link `coop-proto` (no BLAKE3 C code inside it).
2. The bot follows the wall clock so `qa-track` can measure convergence against the true orbit.
3. Pure state machines over traits/closures, tested with pretend worlds; `win/` only translates to script commands.
4. Reproducible Windows binaries: `/Brepro` and no PDB (its GUID depends on a randomly named linker response file).
5. No local paths in binaries: `--remap-path-prefix` (repository → `/src`, `$HOME` → `/home/user`, `$CARGO_HOME` →
   `/cargo`, MSVC sysroot → `/msvc`), `-ffile-prefix-map` for C code, no debug info, stripped Linux binary.
6. The companion is parked only when the player could see it (≤ 250 m, playable height, outside the game's holding
   area) and the game always wins (growing pause 20/60/180 s).
7. Character switching is the game's own; nothing forces it.
8. `python3 -I -B` for the chaos relay (no `__pycache__` written into the external tool).

## 4. Milestone history (verified by tests that ran)
- **Core**: protocol, seal, IPC (including a second process writing, a writer dying mid-write, both sides restarting),
  bridge, DLL start-up and ride (under Wine on a synthetic handler), chaos QA 6/6.
- **Gameplay**: adaptive delay, vehicles (driver and passenger), map blips, beside-host, clock/weather, companion
  dedup, live tuning; chaos QA with a second bot that drives.
- **Packaging**: Windows zip and Linux tar.gz with the byte-identical DLL, verified contents, `.bat` files run under
  Wine and `.sh` scripts run from the extracted package; reproducible packages.
- **After live run 1**: parking-loop fix, known-role model choice, outfit diagnosis, role-mismatch warning.
- **Public release preparation**: English everywhere, neutral role names (primary/secondary), no third-party or
  personal names in sources or binaries, `LICENSE`/`NOTICE.md`, `MSVC_SYSROOT`/`CHAOS_PY` instead of fixed paths.

## 5. Latest verification (2026-12-07, live-session hotfixes: vehicles kept, pause kept, fast re-switch)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **290 tests, 0 failures** (bridge 36 + `revive`, `block3`, `phase3`, `phase45` and the new `pause` real-session tests, ipc 10 + 8, proto 48, dll 172, launcher 11; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` / `./package-all.sh` | `BUILD: OK` / `PACKAGE: OK` |
| `CHAOS_PY=… ./test-chaos.sh` | `RESULT: PASS`, 6/6 phases |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (dll 176+1 under Wine; the pause bit read across the boundary) |
| Zero-leak audit | repository text: **0**; `strings -a` on `coop-bridge`, `coop-bridge.exe`, `larp_coop.dll`: **0**; reference repositories (3): **0 dirty** |

## 5a. Previous verification (2026-12-07, Phases 4 & 5: shared wanted level, street traffic & passers-by, the sky)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **281 tests, 0 failures** (bridge 35 + `revive`, `block3`, `phase3` and the new `phase45` real-session tests, ipc 10 + 8, proto 48, dll 165, launcher 11; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK` |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK` |
| `CHAOS_PY=… ./test-chaos.sh` | `RESULT: PASS`, 6/6 phases (26 corrupted packets rejected in the bit-flip phase) |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (Windows tests under Wine: ipc 10+8, proto 48, dll 169+1; Linux↔Wine v8 header 9344 bytes; host flags `0b11111001`, join `0b11111111` with `WORLD_TRAFFIC`; v8 sky/traffic/party fields read across; a v4 wanted level crossed UDP into the Wine-written file) |
| Zero-leak audit | repository text: **0 matches**; the reference naming prefix (any case) anywhere in the repository text: **0**; `strings -a` on `coop-bridge`, `coop-bridge.exe`, `larp_coop.dll`: **0 matches**; adjacent `Native` variant names (158): 0 matches; reference repositories (3): **0 dirty** |
| Datagram size | every message at its largest, sealed, under 1150 B (`no_message_ever_needs_ip_fragmentation`): `WorldVehicles` 387 B body, `WorldNpcs` (16) 515 B, `Appearance` (64 items) 527 B |

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s):

| Phase | Dropped by the relay | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|
| high_latency_130ms | 20 | 151 ms | 0.004 / 0.014 m | 0.019 / 0.088 m |
| transatlantic | 9 | 143 ms | 0.001 / 0.007 m | 0.009 / 0.021 m |
| bad_wifi | 63 (33 burst) | 214 ms | 0.004 / 0.080 m | 0.042 / 0.082 m |
| 5 % bit flips | — | — | 26 packets rejected, session intact | |
| 3 s outage | 430 (411 by the cut) | 145 ms | 0.007 / 0.032 m | 0.023 / 0.183 m |
| 9 s outage | 1107 (1080 by the cut) | 149 ms | 0.010 / 0.035 m | 0.006 / 0.030 m |

## 5a. Previous verification (2026-12-07, Phase 3: weapons of every kind, 4-state revive, curb climb)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **254 tests, 0 failures** (bridge 28 + `revive`, `block3` and the new three-bridge `phase3` tests, ipc 10 + 8, proto 44, dll 150, launcher 11; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK` |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK` |
| `CHAOS_PY=… ./test-chaos.sh` | `RESULT: PASS`, 6/6 phases (24 corrupted packets rejected in the bit-flip phase) |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (Windows tests under Wine: ipc 10+8, proto 44, dll 154+1; Linux↔Wine v7 header 8320 bytes; v7 revive and explosion fields read across; a v3 revive state crossed UDP into the Wine-written file) |
| Zero-leak audit | repository text: **0 matches**; `strings -a` on `coop-bridge`, `coop-bridge.exe`, `larp_coop.dll`: **0 matches**; adjacent `Native` variant names (148): 0 matches; no melee task command in the table; reference repositories (3): **0 dirty** |

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s):

| Phase | Dropped by the relay | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|
| high_latency_130ms | 20 | 151 ms | 0.005 / 0.051 m | 0.006 / 0.055 m |
| transatlantic | 9 | 141 ms | 0.007 / 0.016 m | 0.005 / 0.013 m |
| bad_wifi | 61 (31 burst) | 214 ms | 0.008 / 0.021 m | 0.035 / 0.118 m |
| 5 % bit flips | — | — | 24 packets rejected, session intact | |
| 3 s outage | 433 (413 by the cut) | 154 ms | 0.002 / 0.016 m | 0.008 / 0.072 m |
| 9 s outage | 1113 (1086 by the cut) | 147 ms | 0.003 / 0.024 m | 0.025 / 0.081 m |

## 5a. Previous verification (2026-12-07, Phase 1 polish + Phase 2: vehicle ownership, all vehicle kinds, start-up camera)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **234 tests, 0 failures** (bridge 25 + `revive` + `block3` two-process tests, ipc 7 + 8, proto 41, dll 140, launcher 11; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK`; DLL imports only `kernel32`, `ntdll`, `api-ms-win-core-synch`; no local paths |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK` |
| `./test-chaos.sh` | `RESULT: PASS`, 6/6 phases (22 corrupted packets rejected in the bit-flip phase) |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (Windows tests under Wine: ipc 7+8, proto 41, dll 144+1; Linux↔Wine v6 header 7936 bytes) |
| Zero-leak audit | forbidden-term grep over repository text: **0 matches**; `strings -a` on `coop-bridge`, `coop-bridge.exe`, `larp_coop.dll`: **0 matches**; adjacent `Native` variant names checked pairwise: 0 matches; reference repositories found next to this one (3): **0 dirty** |

Known, not from this repository's text: `strings -a` on the two **launcher** binaries matches the forbidden-term
pattern by accident, where two Unicode script codes (Tagalog, Tagbanwa) sit end to end in a text-shaping
dependency's table and, in the Windows launcher only, where two words (rows, paint) sit end to end in a font
dependency's. Both are third-party data tables of the GUI stack, not names.

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s). The chaos bots are synthetic
sources, so they keep the fixed 20 Hz cadence; the heartbeat-triggered 30 Hz game path is covered by unit tests only:

| Phase | Dropped by the relay | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|
| high_latency_130ms | 20 | 149 ms | 0.006 / 0.028 m | 0.012 / 0.033 m |
| transatlantic | 9 | 138 ms | 0.004 / 0.012 m | 0.008 / 0.031 m |
| bad_wifi | 61 (31 burst) | 214 ms | 0.008 / 0.059 m | 0.026 / 0.119 m |
| 5 % bit flips | — | — | 22 packets rejected, session intact | |
| 3 s outage | 426 (406 by the cut) | 151 ms | 0.003 / 0.014 m | 0.025 / 0.087 m |
| 9 s outage | 1117 (1087 by the cut) | 155 ms | 0.002 / 0.023 m | 0.013 / 0.106 m |

## 5a. Previous verification (2026-12-07, Block 3: missions/cutscenes, combat mirror, shared mission cash)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **200 tests, 0 failures** (bridge 19 + `revive` + `block3` two-process tests, ipc 7 + 8, proto 38, dll 126; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK`; DLL imports only `kernel32`, `ntdll`, `api-ms-win-core-synch`; no local paths or forbidden words |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK` (Windows zip + Linux tar.gz, identical DLL SHA-256, CRLF/permissions/Linux smoke verified) |
| `./test-chaos.sh` | `RESULT: PASS`, 6/6 phases (protocol v2 + IPC v6 host flags `0b1111001`; 23 corrupted packets rejected in bit-flip phase) |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (Windows tests under Wine: ipc 7+8, proto 38, dll 130+1; Linux↔Wine v6 header 7936 bytes; v6 game/bridge fields read across; `join-secondary.bat` runs; `host-primary.bat` skipped: UDP 27060 held by a running bridge) |
| Zero-leak audit | forbidden-term and Spanish grep over repository text: **0 matches**; `strings -a` on all 3 binaries: **0 matches**; all 6 reference repositories: **0 dirty** |

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s):

| Phase | Dropped by the relay | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|
| high_latency_130ms | 20 | 148 ms | 0.012 / 0.084 m | 0.011 / 0.041 m |
| transatlantic | 9 | 142 ms | 0.004 / 0.016 m | 0.008 / 0.027 m |
| bad_wifi | 61 (31 burst) | 216 ms | 0.007 / 0.033 m | 0.025 / 0.111 m |
| 5 % bit flips | — | — | 23 packets rejected, session intact | |
| 3 s outage | 430 (411 by the cut) | 146 ms | 0.001 / 0.053 m | 0.023 / 0.137 m |
| 9 s outage | 1111 (1084 by the cut) | 146 ms | 0.005 / 0.012 m | 0.037 / 0.123 m |

Final hashes (SHA-256):
```
571b36aad94522a8ff1595ce9b4720865e0bbf4f45abbeb8e17eeefe637fd0e7  dist/larp-coop-windows-x86_64.zip
df22d84a173cec06004ecc1c0f764050794d5860008d75fefbea6e8ec174764d  dist/larp-coop-linux-x86_64.tar.gz
bbadfd60f3ecd55e650df3e884e562b54537e8be48cf595ca7c2f61c5b71ef56  dist/shared/larp_coop.dll  (= mods/larp_coop.dll in both packages)
64f60577d7c56f57f185a2bdf0a252c41e0b2d533acbb2777f59d0b4f41587a1  dist/windows/coop-bridge.exe
2902d19c084677f87e309ba3a78229872901135562f8470a59ee67f64dd51c3d  dist/linux/coop-bridge
```

## 5a. Previous verification (2026-12-06, Block 2: combat, stance, down state and revive, name tags)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **162 tests, 0 failures** (bridge 14 + 1 two-process revive test, ipc 5 + 8, proto 36, dll 98; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK`; DLL imports only `kernel32`, `ntdll`, `api-ms-win-core-synch`; no local paths |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK`, 40/40 checks |
| `./test-chaos.sh` | `RESULT: PASS`, 6/6 phases (protocol v2 states through every phase; 22 corrupted packets rejected in the bit-flip phase) |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (dll 102 + 1 under Wine; Linux↔Wine file with the v5 header, 6976 bytes; the bot's and the host's v2 combat fields crossed UDP into the Wine-written file; name tags and revive counters read across; `join-secondary.bat` really runs; `host-primary.bat` skipped: UDP 27060 was taken by a running bridge) |
| Zero-leak audit | forbidden-term and Spanish grep over the repository: 0 matches; `strings -a` on the 3 binaries: 0 matches (after reordering two stance command names whose Debug strings ran together into a match); the reference repositories: clean |
| Deploy | `coop.sh activar` (game closed): `larp_coop.dll` SHA-256 `27dcb0fb…496c` in both `mods/` folders |

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s):

| Phase | Dropped by the relay | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|
| high_latency_130ms | 20 | 150 ms | 0.008 / 0.038 m | 0.019 / 0.066 m |
| transatlantic | 9 | 144 ms | 0.005 / 0.011 m | 0.005 / 0.018 m |
| bad_wifi | 61 (31 burst) | 212 ms | 0.009 / 0.039 m | 0.026 / 0.079 m |
| 5 % bit flips | — | — | 22 packets rejected, session intact | |
| 3 s outage | 428 (409 by the cut) | 145 ms | 0.001 / 0.006 m | 0.042 / 0.110 m |
| 9 s outage | 1111 (1084 by the cut) | 151 ms | 0.007 / 0.069 m | 0.005 / 0.023 m |

Final hashes (SHA-256):
```
e72ea551ce906c8e2a2aca77d22af6e51e8b36b97aa3b1c1eacf64deeb59acfa  dist/larp-coop-windows-x86_64.zip
babb2517fc53607cecee40d96b61fe9df453e1fa332f7d739d8ee3eeee04a7a4  dist/larp-coop-linux-x86_64.tar.gz
27dcb0fbe398915b098d22c3ef344fe05226dbc20b69c60a5e7c0b2f55e4496c  dist/shared/larp_coop.dll  (= mods/larp_coop.dll in both packages)
0588d0c15b665a74cd7baa284344cb0a29c02b735d1d29fce138ff1c0b3413c0  dist/windows/coop-bridge.exe
4ac61a045253c12e7e42a003fc6698e38554c071cf66386a42de949b17bcb174  dist/linux/coop-bridge
```

## 5a. Previous verification (2026-12-06, Block 1: movement, stance, vehicle polish, shared waypoints)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **138 tests, 0 failures** (bridge 11, ipc 5 + 8, proto 34, dll 80; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK`; DLL imports only `kernel32`, `ntdll`, `api-ms-win-core-synch`; no local paths |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK`, 40/40 checks |
| `./test-chaos.sh` | `RESULT: PASS`, 6/6 phases, now also asserting shared waypoints (Host's seen by join and bot, Joiner's by the host directly and by the bot through the host's relay, none for the bots, Joiner's in the host's shared file) in every phase, including after the 3 s and 9 s outages |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (dll 84 + 1 under Wine; Linux↔Wine file with the v4 header, 6720 bytes; the host's waypoint crossed UDP into the Wine-written file, Wine's waypoint reached the Linux host; `join-secondary.bat` really runs; `host-primary.bat` skipped because UDP 27060 was taken on this machine) |
| Zero-leak audit | forbidden-term and Spanish grep over the repository: 0 matches; `strings -a` on the 3 binaries: 0 matches; the reference repositories: clean |

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s):

| Phase | Dropped by the relay | Bot RTT | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|---|
| high_latency_130ms | 20 | 132 ms | 146 ms | 0.005 / 0.020 m | 0.030 / 0.082 m |
| transatlantic | 9 | 177 ms | 140 ms | 0.002 / 0.010 m | 0.008 / 0.025 m |
| bad_wifi | 61 (31 burst) | 101 ms | 217 ms | 0.010 / 0.066 m | 0.026 / 0.145 m |
| 5 % bit flips | — | — | — | 24 packets rejected, session intact, 4 bridges alive | |
| 3 s outage | 430 (411 by the cut) | 131 ms | 146 ms | 0.009 / 0.039 m | 0.021 / 0.133 m |
| 9 s outage | 1109 (1082 by the cut) | 131 ms | 148 ms | 0.009 / 0.025 m | 0.008 / 0.020 m |

Final hashes (SHA-256):
```
d793ce1988e68de37d0c407e7778be1e16496d4c2e28d39a44bfa49a2bf78073  dist/larp-coop-windows-x86_64.zip
8f08c81bbfcef86e938c220a5cd5f5b9a5ca3ce7fd5b112a38393b0e68cba9db  dist/larp-coop-linux-x86_64.tar.gz
10045283f8c644525d529a5209bbe7c90a68a72409dd60ea6137eec91ab8b3f8  dist/shared/larp_coop.dll  (= mods/larp_coop.dll in both packages)
2e50c84af14762a5ad9e0fc3b50125e37ba3b4f45680a1248c10566cb59eed09  dist/windows/coop-bridge.exe
97f68c3b75dcc67ffad83961d80bfa300cb33d898749a2aac8427ec8edd27939  dist/linux/coop-bridge
```

## 5b. Previous verification (2026-12-06, after the 2-window run 3 fixes)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **118 tests, 0 failures** (bridge 8, ipc 5 + 8, proto 32, dll 65; 1 ignored as before) |
| `cargo clippy --offline --locked --all-targets -- -D warnings`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK`; DLL imports only `kernel32`, `ntdll`, `api-ms-win-core-synch`; no local paths |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK`, 40/40 checks |
| `./test-chaos.sh` | `RESULT: PASS`, 6/6 phases |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (dll 69 + 1 under Wine; Linux↔Wine file with the v3 header, 6528 bytes; `join-secondary.bat` really runs; `host-primary.bat` skipped because UDP 27060 was taken by a running bridge) |
| Zero-leak audit | forbidden-term and Spanish grep over the repository: 0 matches; `strings -a` on the 3 binaries: 0 matches; the 5 reference repositories: clean |

The coop-ipc stress test now pauses ~2000 spins between writes (still ~24 000 writes/s per side; the real sides write
at 30–50 Hz): with the 5.5 KB version-3 payload, writers that never pause leave almost every read overlapped (a
seqlock reader skips those by design), which made the "> 1000 good reads" assertion fail without any torn read.

Chaos phases of the previous full write-up (this round re-ran all six: PASS; e.g. CarBot as seen by the host at
130 ms RTT: median 0.014 m, p90 0.11 m on foot and driving):

| Phase | Dropped by the relay | RTT | Adaptive delay | BotTest median / p90 error | CarBot median / p90 error |
|---|---|---|---|---|---|
| high_latency_130ms (65 ± 10 ms each way, 1 % loss, seed 42) | 20 | 126 ms | 152 ms | 0.006 / 0.062 m | 0.006 / 0.051 m |
| transatlantic (90 ± 8 ms) | 9 | 180 ms | 140 ms | 0.003 / 0.011 m | 0.006 / 0.017 m |
| bad_wifi (35 ± 25 ms, bursts) | 66 (36 burst) | 119 ms | 214 ms | 0.009 / 0.050 m | 0.022 / 0.074 m |
| 5 % bit flips | — | — | — | 28 packets rejected, session intact, 4 bridges alive | |
| 3 s outage | 424 (405 by the cut) | 127 ms | 162 ms | 0.015 / 0.074 m | 0.010 / 0.043 m; no re-handshake needed |
| 9 s outage | 1102 (1075 by the cut) | 127 ms | 150 ms | 0.001 / 0.015 m | 0.008 / 0.041 m; all 3 clients reconnected |

In every phase: `bad_auth == 0` outside the corruption phase; the host's shared file lists BotTest, CarBot and
Joiner with fresh positions on their orbits; CarBot is shown in a vehicle exactly when it drives (100 % of samples).

Final hashes (SHA-256):
```
070e768dc39d3d77db31bb3f0eba68877c20e4471e4dfdb01df59fc936f9f88a  dist/larp-coop-windows-x86_64.zip
88f5b8b5be5eae4526e1870d7e0b3f58eadfa09f4d209fe8a52861069628eb4c  dist/larp-coop-linux-x86_64.tar.gz
145f38b5dbae33cb99ecb657be40c82fbd7a02ecb0e33908a79deede1aa260ec  dist/shared/larp_coop.dll  (= mods/larp_coop.dll in both packages)
b5bbfc5e77f3bbde2bf60a07fe68b86c9dcb8b63fe9cfc409f50c2a292cbdf1e  dist/windows/coop-bridge.exe
0ec0c01cef1b7e6dee168ea527f6afd45febf580ce947af160db494882c4b052  dist/linux/coop-bridge
```

## 6. Live run 1 — verified in a real `larp.exe` run (2026-12-06)
Set-up (by the tester): `larp.exe` + Proton + AMD RX 7800 XT + `unshare -rnm`, story mode, `coop-bridge host` +
`coop-bridge bot` on the same PC, `LARP_COOP_SPAWN=1`, `LARP_COOP_IPC` on a path both sides see. Source: that
session's `larp-coop.log` (77 lines, read without modification). Log lines are quoted with the names used at the time
replaced by the neutral ones used now.

```
[     0.508] title found at 0x6ffff1080000 (0xb06d000 bytes) by module list after 507 ms
[     0.612] TLS holder offset 0x1478 (expected 0x1478)
[    25.380] scripts running: 32 script threads after 24767 ms waiting
[    27.514] GET_SECONDARY_PLAYER_PED handler at +0x4500980
[    27.557] riding the script thread: 71/71 commands, people true, secondary ped command found
[    27.770] <bot>: stand-in is here (Local)
[    28.721] other protagonist's NPC parked (was at [4000.0, 4000.0, 2500.0]): a remote player plays them
[    28.772] local character: model 0xfbf1dae41545b75d outfit 0x0 (was None); this player's role is 1
[    28.992] the game took the parked NPC back into play: left alone for a while
[    29.815] other protagonist in play: model 0x6b13b6b43f959856 outfit 0x0 (was None)
[    29.870] <bot>: stand-in is here (Secondary)
[    30.762] remote players on the map with blip style BLIP_STYLE_FRIENDLY
   ... parked + reclaimed every ~20.4 s until the end
[    87.604] alive: 1662 ticks on the script thread in the last minute, 1 stand-ins
[   478.298] (last line)
```

Verified in that run:
1. `larp` loads `mods/larp_coop.dll`; the deferred worker finds the image by the module list in **507 ms**.
2. TLS signature (`0x1478`) and script thread counter found; scripts running with **32 threads** after 24.8 s.
3. Ride on the script thread with the game running under Proton: **71/71 commands**, person sites found,
   `GET_SECONDARY_PLAYER_PED` resolved through the exception directory at **+0x4500980**.
4. About 1560–1790 ticks/min on the script thread for 478 s, no stop after a panic.
5. **Live IPC through `unshare -rnm`** (common `LARP_COOP_IPC`).
6. The bot's stand-in made and visible: the tester saw the secondary protagonist on screen, dressed via
   `PickOutfit` + `ApplyOutfit` + `ResetAlpha` (outfit `0x0`).
7. `BLIP_STYLE_FRIENDLY` exists in 1.0.2.1 and made a valid blip.
8. Real model keys: primary `0xfbf1dae41545b75d` (the local player, role 1), secondary `0x6b13b6b43f959856`.
9. Clean exit with code 0: **reported by the tester**; the log has no closing line.

Found in that run and fixed since (covered by tests, not yet re-run live):
- **Parking loop every ~20 s**: the game holds the inactive protagonist at `[4000, 4000, 2500]` / `[4000, 4000, 20]`,
  km from the player; the DLL parked it there and the game moved it back within ~250 ms. Now only a companion
  within 250 m, at `z ∈ [-100, 1500]` and outside 100 m of `[4000, 4000]` is parked; reclaim pauses 20/60/180 s.
- **Wrong provisional stand-in**: before the secondary ped was read, the bot's stand-in was made as a clone of the
  primary and remade 2 s later. Model choice is now `Remote` > `Secondary` (matching role) > `KnownRole` > `Local`
  (role `Any` only).
- **`outfit 0x0`**: the reading path was audited (identical to the recipe it was adapted from) and a read-only probe
  now logs the reason once per model (`named`, `layered (kind=3)`, `no layers`, `no MetaPed component`, …).
  Hypothesis, to be confirmed by the next log: free-roam clothes are layered (`kind=3`).

## 7. Live run 2 — local 2-window host + client (2026-12-06)
Two isolated `larp.exe` instances (`p1` host primary + `p2` join secondary, separate prefixes and saves, shared UDP
loopback) were run on the same Linux/Proton AMD machine:
- **Run 2a** caught a simultaneous `0x80000003` assert inside `RequestModel` when `p2` was still on the loading
  screen (reporting placeholder model `0xb7b4fc806678d5d2`) and triggered model requests before the world loaded.
- **Fix applied & verified in Run 2b**: `MODEL_PLACEHOLDER` filtering, `local_in_world` + `WORLD_SETTLE_MS = 2000 ms`,
  and `IsModelValid` check for non-protagonist models. Both instances ran crash-free and exited cleanly with code 0;
  the holding-area dedup fix was also confirmed live (`out of reach at [4000, 4000, 2500] (never parked there)`).
- **Issues diagnosed from Run 2b logs & fixed (pending Run 2c verification)**:
  1. `p1` entered at `[-2357.1, -5517.8, 6.0]` and `p2` at `[-2360.6, -5513.8, 3.2]` (`dz = 2.8 m`, different floor),
     so `Beside` skipped relocation (`NEAR_ALREADY_M = 30 m` was applied to Z too). Fixed via `NEAR_ALREADY_Z_M = 2.0 m`.
  2. `p2` had loaded a primary-protagonist save (`MODEL_PRIMARY`) with `outfit = 0x0`, causing `p1` to spawn a twin
     clone of `MODEL_PRIMARY` without visibility/dress diagnostics. Fixed via `ModelFrom::RoleOverride` (opt-out
     `LARP_COOP_EXACT_REMOTE_MODEL=1`), `DressOutcome` logging + cached named-outfit fallback (`0x2f6863dd` seen live),
     and `SET_ENTITY_VISIBLE` / `IS_ENTITY_VISIBLE` resolved in the single PE exception-directory scan.
  3. **Run 2c live verification**: Host (`p1`) visually saw `p2` right beside them as the dressed secondary protagonist
     (`dress AppliedPicked`, `vis Some(true)`, `dist 0.9 m`, `dz -0.1 m`), and `p2` visually saw `p1` (`dist 0.9 m`,
     `dz 0.0 m`). All 5 extra commands resolved in one scan of 299,257 functions (`+0x4500980`, `+0x3c14f80` / `+0x3c0e7d0`,
     `+0x44c0de0` / `+0x44be440`).
  4. **Automatic local role switch + dedup precision fix (implemented, pending Run 2d verification)**:
     - Disassembled `SET_PLAYER_MODEL` (`0x895CEAF912BFC7FF`, only enqueues to an inert ring buffer in free-roam) and
       `CHANGE_PLAYER_PED` (`0x0AB768C90340657C` @ `+0x44fcea0`, verified 5-arg signature `(u8, Entity, bool, bool, bool) -> bool`,
       where `arg4 = false` keeps the original story ped alive).
     - Implemented `LocalRoleSwitch` (`SwitchWorld` trait + unit tests): spawns the assigned protagonist MetaPed at the
       player's coords, calls `CHANGE_PLAYER_PED(0, new_id, false, false, false)`, safely parks/hides the original story ped,
       and restores it automatically on death, disconnect, loading screen, or game takeover (`LARP_COOP_AUTO_ROLE_SWITCH=0` to disable).
     - Fixed `should_dedup` so a companion NPC is only parked when its actual protagonist model matches either the local player
       or an active remote stand-in (previously `p2` parked the secondary NPC even while both players were primary).
  5. Added Phase 1 gameplay improvements: remote stand-in `DEAD`/respawn mirroring (`SetEntityHealth(..., 0, ...)`),
     vehicle `exists(vid)` hardening + single-shot fail log, and `IS_WAYPOINT_ACTIVE` / `GET_WAYPOINT_COORDS` polling.

## 7b. Live run 3 — local 2-window host + client (2026-12-06, 20:51–20:58) and what was done about it
Verified in that run (both logs): stable connection over IPC v2; the client switched to the secondary protagonist by
`CHANGE_PLAYER_PED`; both stand-ins visible at the same height; clock/weather and map blips synced; the four layered
outfit sites resolved (`outfit_items ok`), local items read and 32/32 handed over without a crash.

Found in that run:
1. **Outfits did not match** (the primary protagonist's stand-in in a white shirt, no cap) although the log said
   `applied 32/32`.
2. **Duplicated vehicles**: the stand-in's vehicle was never removed when its player got out; the local player got
   into it; the other side then made a second, identical vehicle on top of its own.
3. **Stand-in beside the vehicle** while `in_veh=true` (`dz +0.7..+1.2 m`): `SetPedIntoVehicle` was called once and
   never checked.
4. **Companion parked twice**: the dedup parked the story ped the role switch had just parked (taken back 260 ms later).

### Read in the binary (build 1.0.2.1, read only, `llvm-objdump`)
- `ApplyOutfit` (`+0x2797ae0`) only asks the streamer for the item's asset (`+0x7a0e80` → `+0x7a0f00` → `+0xb46a10`
  / `+0x1db4320`): one request per asset in a growable hash map, callbacks appended to a growable list; no per-frame
  or per-person limit there. The 5th argument is stored as the request's streaming class (`request + 0x3a`); byte
  `0xa` of the handle (`LayerPriority`) is the streaming priority (`+0x7a1090` sets `0xf`/`7`/`3`/`1`).
- When the asset is in, the callback (`+0x2797be0` → `+0x19e4e60` → `+0x2778520`) adds the item as **one new layer**.
  That function returns without doing anything when the person already has **more than 23 layers**
  (`MetaPed + 0x154 > 0x17`; `MetaPedComp` `+0x50a16e0` is the same code as `MetaPedData` `+0xfe83b0`), and when the
  title's pending-layer ring (`+0x7895adc`/`+0x7895ae0`, 256 entries shared by every person) is full. Both are silent.
- Mode 1 adds one item; mode 2 (what dressing uses) expands a whole outfit first (`+0x3999740`, outfit key
  `0x981b9524`).
- An entry of the item list (`+0x168`, 0x28 bytes) is `{material*, item*, ?, drawable*, extra*}`; colour comes from
  the material's hash at `+0x3c` (already sent as `palette`); the title walks the list through an index remap
  (`+0x4da2350`), which does not change the set read.
- So: the stand-in already had the `PickOutfit` base (~30 items, one layer); 32 items layered one by one hit the
  24-layer cap after 23; the refused ones were the top of the hash-sorted list (the 32-item snapshot had already cut
  the rest). The white shirt was the base outfit's.

### Fixed since (unit-tested; **not yet run live**)
- 64-item snapshots (proto, IPC v3 = 6528 bytes, bridge), `kept N/M items (L listed, K layers)` in the log.
- `OutfitSync`: only the remote items the stand-in lacks (absent, or present in another colour) are layered, at most
  `24 − 1 − layers`, 4 every 60 ms; no item is handed over at the cap; 1 s later the stand-in is read back:
  `verified M/N remote items present on stand-in (… in another colour), stand-in total=K, layers L`, with one retry.
- Vehicles: exit grace 1.5 s then removal (handed over if the local player sits in it), sharing the local player's
  vehicle instead of duplicating it, adopting an empty one of the model within 5 m, taking a late arrival, no request
  beyond 110 m, the local player's seat among `-1..2`, seat re-checks every 200 ms (`seated_ok`, `veh_pos`,
  `ped_pos`, `reseats` in the 30 s status line), vertical pull `0.5 × car_pull` within ±12 m/s,
  `SET_ENTITY_NO_COLLISION_ENTITY` between overlapping vehicles of the two players (its handler was read: two
  entities and a flag passed on as `flag + flag`; the flag's lifetime meaning is not verified, so it is only called
  while they overlap).
- `SecondaryDedup` ignores `LocalRoleSwitch::parked_orig()`.

### Still open on outfits
Items of the `PickOutfit` base that the remote player does not wear stay on (no verified "remove layer" path yet);
the read-back line of the next run says whether that matters.

## 7c. Block 1 — smooth movement, stance, vehicle polish, shared waypoints (tests only; not yet run live)

### Argument layouts read in build 1.0.2.1 before use (read only, `objdump -d` of the target binary)
Each handler begins `cmp dword [rcx+10h], 0 ; js` and its negative-count branch writes its own id (checked against
`native.rs`); the cells it reads are those loaded from the argument pointer (`[rax]` = `args`):

| Command | Id @ offset | Cells read | Notes |
|---|---|---|---|
| `TASK_JUMP` | `0xfb1f984ef51bf79e` @ `+0x44c6ef0` | entity (2 cells) | only `vmovups xmm0, [rax]`, then the task call with a pointer to that copy: no flag is read |
| `TASK_STAND_STILL` | `0x126ce6a66e641ec1` @ `+0x44c84e0` | entity, int32 at `+0x10` | called with `-1` (no time limit) |
| `SET_PED_DESIRED_HEADING` | `0xd557018f55a58131` @ `+0x4bd89b0` | entity, float at `+0x10` | radians: the callee wraps it with `±π` / `2π` constants, as `SET_ENTITY_HEADING` does |
| `IS_VEHICLE_SEAT_FREE` | `0x355b131b1fad3e4e` @ `+0x4a8a720` | entity, int32 seat at `+0x10` | two arguments only (`r8` never set); result byte zero-extended into `results[0]` |
| `IS_ENTITY_IN_AIR` | `0xb68dff497791c813` @ `+0x3c0ded0` | entity | result byte into `results[0]` |
| `GET_ENTITY_ROTATION` | `0x3cd34b701f635079` @ `+0x3c0a7b0` | entity, int32 order | radians: the matrix-to-angles routine (`+0x1b4f1d0`) uses only `π`, `π/2` and atan polynomial constants, no `180/π` |

Crouching, climbing, ragdoll and swimming animations are not mirrored: no command for them was read in this build.

### What changed
- `walk`: defaults `every_ms 200`, `lead_s 0.7`, `lead_min_m 1.5`, `retell_m 0.6` (`warp_m`, `car_warp_m` 15 and
  `car_pull` 4 unchanged; old tuning files still parse); `foot_plan`: a still player (`gait 0`, `< 0.35 m/s`) whose
  stand-in is within `0.6 m` gets one `TASK_STAND_STILL(-1)`, then nothing (idle animations play), turned only beyond
  `0.35 rad` (`SET_PED_DESIRED_HEADING` + the walk record to their place with their heading); `StuckWatch`: under a walk
  order, `≥ 1.5 m` short and `< 0.3 m` moved in `1.5 s` → put there, logged at most every 5 s.
- `stance`: rising `JUMPING` with the stand-in within `3.5 m` and nothing holding → `TASK_JUMP` and no walk orders for
  `800 ms`; a move (`JUMPING`/`IN_AIR`/`RAGDOLL`) that ended `1 s` ago → if `|dz| > 1.5 m` within `6 m` on the map, put
  beside them; after `1 s` without updates (in a vehicle) a move under way only sets the start.
- `vehicle`: `steer(want_pos, want_vel, here, current_vel, on_ground, tune)` — map speed capped at their speed +
  `15 m/s`; on the ground within `0.8 m` of their height the vehicle's own vertical speed, else `vz + dz · 0.5 ·
  car_pull` within `±12 m/s`; `blend_rotation` eases pitch/roll/yaw by `0.25` of the short-way difference per tick
  (snapped only with a warp); `warp_limit`: `40 m` while the local player rides in that vehicle; a vehicle the local
  player sits in is detached, never destroyed, on a model change or an adoption; `seat_fix` waits (up to 10 checks,
  2 s) on a seat `IS_VEHICLE_SEAT_FREE` calls taken with nobody in it.
- `interp`: `Shown::Boundary` (see 2.1).
- Waypoints end to end (2.1–2.3); in the DLL the local waypoint is read every 500 ms (logged when set, moved > 2 m,
  cleared) and published only while the world is settled; each remote waypoint gets a blip on the keeper script in
  the first `WAYPOINT_BLIP_STYLES` style that works other than the players' own style, moved when it moves > 1 m,
  removed when cleared, when the player leaves, with `MAP_BLIPS` off and when the bridge goes; blips the game removed
  are made again. The local player's waypoint is never written.

## 7d. Block 2 — combat, stance, down state, name tags (tests only; not yet run live)

### Read in build 1.0.2.1 before use (read only)
- All 34 new script commands were checked in the target binary with the same `is_handler` test the DLL runs at
  start-up (id written by the negative-count branch at the listed offset): 34/34 match; and the two engine sites by
  their first 12 bytes (`GetPedInventoryComp` `+0x4dd470` `48 83 ec 28 e8 17 00 00 00 48 85 c0`, `SubmitWeaponAcq`
  `+0x2ee4c60` `41 57 41 56 41 55 41 54 56 57 55 53`): both match. The DLL checks them again at every start.
- Cells as the handlers read them (from the byte-verified blueprint; three entries of the community database were
  wrong and are corrected by the disassembly): `GET_ENTITY_MAX_HEALTH`, `IS_PED_DEAD_OR_DYING` and `TASK_CLIMB` take
  the entity alone (2 cells); `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD` 13 cells; `SHOOT_SINGLE_BULLET_BETWEEN_COORDS`
  12; `SET_CURRENT_PED_WEAPON` 8; `HAS_PED_GOT_WEAPON` 5; `GET_GAMEPLAY_CAM_ROT(2)` returns radians.
- `GET_PLAYER_TARGET_ENTITY` (`+0x45014d0`) and `GET_ENTITY_PLAYER_IS_FREE_AIMING_AT` (`+0x44ff1e0`) disassembled
  here: the player index is read as a byte from cell 0 and cell 1 is passed on as the out-pointer (`rdx`), the bool
  result zero-extended into `results[0]`: the DLL passes a 16-byte entity id buffer.
- Never called (absent, unidentified or empty in this build): `GIVE_WEAPON_TO_PED`, `TASK_AIM_GUN_AT_COORD`,
  `SET_PED_SHOOTS_AT_COORD`, `GET_PED_STEALTH_MOVEMENT`, the database's `GET_PED_CROUCH_MOVEMENT` (a false positive),
  `IS_PED_GOING_INTO_COVER` and `IS_PED_AIMING_FROM_COVER` (empty stubs), `SET_PLAYER_CONTROL`, `SET_PED_TO_RAGDOLL`,
  `PAUSE_DEATH_ARREST_RESTART`, `DO_SCREEN_FADE_*`, `DRAW_TEXT`/`DRAW_RECT`.

### What changed
- Local player (every 33 ms; the shot counter every tick): weapon in hand, health % of `GET_PED_MAX_HEALTH`
  (`GET_ENTITY_MAX_HEALTH` if 0), pose bits from `IS_PED_DUCKING`/`_CLIMBING`/`_VAULTING`/`_DIVING` and the down
  state, and while aiming a gun the aim point (target's place unless within 1.5 m of the player, else 50 m along the
  camera).
- Stand-ins: weapon kept like the remote player's on foot every 250 ms (`WeaponSync`: the title's own inventory
  transaction, else the basic loadout collection, then equip + infinite clip; refused weapons backed off 30 s; every
  step logged once); aim orders while they aim; their new shots as zero-damage bullets 90 ms apart (at most 12
  queued), from the weapon entity (else 1.4 m up) to the aim point (else 30 m ahead), with the stand-in's gun or, if
  it has none, the remote player's; climbs/vaults copied; still crouches and downed players re-crouched.
- Down state and revive as in `ROADMAP.md` (Priority 3, Block 2): the hold is released whenever the bridge goes, the
  world is left or the session ends; the role switch and beside-host wait while down.
- Name tags: each stand-in's head (`+1.1 m`) projected with `IS_ENTITY_ON_SCREEN` + `GET_SCREEN_COORD_FROM_WORLD_COORD`
  every 33 ms, published with distance, health % and down state.
- Kill switches (game side): `LARP_COOP_COMBAT=0`, `LARP_COOP_DOWN_STATE=0`.
- Found by the Windows unit tests under Wine: the weapon request's last 8 bytes were struct padding (undefined); they
  are now an explicit zeroed field, so every byte handed to the title is defined.

### Unknown until a live run
Whether a stand-in has an inventory component for the transaction (else the collection fallback is used); whether
`SHOOT_SINGLE_BULLET_BETWEEN_COORDS` needs the weapon's asset loaded; which of the `INPUT_*` control hashes this build
knows (an unknown one disables nothing); the empty-hands hash (`weapon_unarmed` by name hash); how `TASK_DUCK` and
`TASK_CLIMB` look on a stand-in; whether `RESURRECT_PED` brings the local player back cleanly from the title's death.

## 7e. Block 3 — missions/cutscenes, lightweight combat mirror, shared mission cash (tests only; not yet run live)

### Read in build 1.0.2.1 before use (read only)
- All 17 new script commands (`GetMissionFlag` through `RequestCollisionAtCoord`) checked in the target binary via `is_handler` at their exact offsets (124/124 total commands); `HasEntityBeenDamagedByEntity` (`+0x3c0d1a0`) disassembled and confirmed **6 cells** `(entity, damager, bool, bool) -> bool`, `ClearEntityLastDamageEntity` (`+0x3c063a0`) **2 cells** `(entity)`.
- All 3 cash engine sites (`GetLocalPlayerInventory` `+0x2ede700`, `CashBalance` `+0xb1ef00`, `GrantCash` `+0x1bdfab0`) checked by their first 12 bytes (`SITES_FOUND` widened to `u64`, 30 sites total); `CashGrantRequest` (`0x40` B, entries at `+0x28`) verified by `const` layout assertions.
- `each_ped_at` reads the dynamic record stride from the `PED_POOL` (`+0xabb6918`) header, validating `0x100..=0x2000` and memory readability before walking.
- Story script globals are never read or written; raw inventory cash memory is never written.

### What changed
- `mission.rs` + `win/game.rs`: debounced `StoryWatch` (`400 ms` on / `750 ms` off) stamps `IN_MISSION` and `IN_CUTSCENE` pose bits; `role_switch_gate` holds through cutscenes and restores the original story protagonist on mission start; `dedup_allowed` releases parked companion NPCs during any mission or cutscene; guest `CutsceneHold` freezes/protects guests within `150 m` of a host in a cutscene (`cutscene_hold` byte in IPC v6) and warps behind the host (`RequestCollisionAtCoord` + `HasCollisionLoadedAroundEntity`, 10 s cap) when ended.
- `mirror.rs` + `win/game.rs`: host walks `PED_POOL` every `150 ms` and publishes up to 12 nearby (`<= 75 m`) on-foot human combat/mission/hostile people (`WorldNpcs` ~7 Hz, stable `u16` IDs, 3 s dead window); nearby guests (`<= 120 m`, drop `> 140 m`) thin ambient ped density, maintain mirrors (max 1 spawn/tick), mirror weapons/aim/zero-damage gunfire, trap local player hits (`HitTrap`, `HitQueue`) and forward `NpcHit` back to the host, who applies real `SetEntityHealth` damage attributed to the shooter's stand-in.
- `economy.rs` + `win/game.rs` + `coop-bridge/src/reward.rs`: host `PayoutWatch` monitors `CashBalance` every `500 ms` and shares positive mission deltas (plus 5 s post-mission tail, capped at `500,000`, never sharing self-granted cash or save loads) via `PartyReward` (3× `250 ms` retries); guest `GrantQueue` deduplicates by `seq`, submits `GrantCash` in `<= 100,000` batches, and confirms via `CashBalance` readback (`10 s` cap).
- Kill switches: `--no-combat-mirror` / `LARP_COOP_COMBAT_MIRROR=0`, `--no-share-cash` / `LARP_COOP_SHARE_CASH=0`.

## 7f. Phase 1 polish + Phase 2 — vehicle ownership, every vehicle kind, start-up camera (tests only; not yet run live)

### Read in build 1.0.2.1 before use (read only; from the byte-verified native reference)
- 16 new script commands, each checked by `is_handler` at its offset before any call (140 commands in all; the
  handler table now has room for 224): `SetVehicleOnGroundProperly` (5 cells), `IsVehicleOnAllWheels`,
  `SetVehicleGravity`, `SetVehicleHandbrake`, `IsPedGettingIntoAVehicle`, `GetVehiclePedIsEntering` (3 cells),
  `SetPedCanBeKnockedOffVehicle`, `SetEntityProofs` (a mask, registered only), `IsPlayerSwitchInProgress` (0 cells),
  and the seven `IsThisModelA*` (one 64-bit model cell each).
- The vehicle model record: kind in the low 3 bits of `+0x99` (5 = vehicle), vehicle type at `+0x1dc`; read only as
  the fallback when no `IsThisModelA*` command answers (types 0/2 ground, 7..8 two wheels, 9..11 water, 1/5 air;
  trains and unknown types fall back to the ground).

### What changed
- Phase 1, `coop-bridge`: a game source's state leaves as soon as the bridge reads a new heartbeat carrying a new
  sample (read every 16 ms), at most one per 30 ms (40 ms past 4 players), at least one per 50 ms: no more 30 Hz
  DLL vs 20 Hz timer beat. Synthetic sources keep 20 Hz. `interp` constants unchanged (`SEND_INTERVAL_MS = 50` still
  bounds the slowest sender: bots and older peers).
- Phase 1, ownership: the host's `VehicleRegistry` stamps a `net_id` on every occupied vehicle (wire: 3 extra bytes
  only with `VEHICLE_META`). Fixed: a driver is never matched onto a vehicle another player is driving right now
  (two same-model cars side by side were merged); the reconcile radius is the wider of the reporter's and the
  vehicle's kind. The host's own vehicle id is exact; a guest's bridge infers its own from the host-stamped states
  of whoever rides with it; either reaches the DLL as `BridgeToGame::local_vehicle_net_id` (IPC still v6, 7936 B: the
  field sits in the old tail padding, `kind`/`net_id` in the vehicle record's). `inspect` and the status file show
  `vehicle_kind`, `vehicle_net_id`, `local_vehicle_net_id` and `net_vehicles`.
- Phase 2, `vehicle.rs` (pure, tested): `VehicleKind` (ground, bike, boat, air) with per-kind `steer_typed`
  (wheels: parked deadband + handbrake, floor recovery only within 1 m so an overpass is never taken for the road;
  boat: soft buoyant height, never grounded; air: all three axes, up to 25 m/s vertically), `safe_warp_pos`
  (wheels ≥ ground + 0.5 m, air ≥ ground + 1 m, boats never) and `blend_rotation_typed`. Matching: two known ids
  decide (same id at any distance, different ids never), then the `VehicleBook` (ids learned for vehicles here),
  then distance: share/adopt 14 m (24 m boats/air), seat 18 m (30 m). `RideGuard` (350 ms) keeps a stand-in seated
  through a short in-vehicle flag drop. Leave grace 4 s, held while the local player stands by the vehicle or gets
  into it.
- Phase 2, `win/game.rs`: new vehicles on wheels are put on the ground once; warps use `safe_warp_pos` then
  `SetVehicleOnGroundProperly`; a handbrake set by steering is always let off the tick it is no longer wanted
  (never left on under the local player). The local player on foot near a remote vehicle (6 m, 14 m boats/air)
  never collides with it; while getting into it (`GetVehiclePedIsEntering`) the vehicle also holds still.
  Stand-ins are made never to be knocked off, are seated from where they are when already using that vehicle, and
  match its velocity first; a passenger whose report drifted out of reach stays in the vehicle it sits in.
- Phase 2, start-up camera (`beside.rs`): found and fixed: the old `enabled` included `world_settled`, so the very
  first sample (before the world settled, or before the bridge was up) turned `Beside` to `Done` for the whole
  session. Now `enabled` is false only when known (host, `BESIDE_HOST` off) and `ready` waits for the world, the
  gameplay camera, no character switch (title's or the automatic one, which comes first; given up after 20 s) and
  1 s after one ended. The player's own heading is kept (no `SetEntityHeading` with the host's), collision is
  requested at the spot while held, and they are let go 0.05 m above the ground (was 1 m: a drop and a camera bounce).

### Unknown until a live run
- That the `IsThisModelA*` answers match the vehicles in use (the log line `vehicle model … moves as …` says).
- That `SetVehicleOnGroundProperly` and the handbrake behave on stand-in vehicles as on script vehicles.
- The real cadence of the local player's states with the game attached (`packets_sent` per second in the status file).

## 7g. Phase 3 — weapons of every kind, the 4-state revive, curb climb (tests only; not yet run live)

### Read in build 1.0.2.1 before use (read only; from the byte-verified native reference)
- 8 new script commands, each checked by `is_handler` before any call (148 in all): `GetWeaponTypeGroup`,
  `IsWeaponMeleeWeapon`, `IsWeaponThrowable` (one cell each: the hash), `IsPedInMeleeCombat`,
  `IsPedPerformingMeleeAction` (4 cells), `GetMeleeTargetForPed`, `AddExplosion` (7 cells), `IsExplosionInSphere`
  (4 cells). The two melee tasks take one cell (a pointer to an unread parameter block): never added, never called.
- **Not done, on purpose**: the plan's stand-in swing through `TASK_COMBAT_PED` (called "already verified, 8 cells").
  No id or handler offset for it exists in this repository, the native reference or the plan (only another title's
  names, whose ids differ), so it cannot be checked with `is_handler`; calling a guessed handler with entity cells is
  exactly the crash the melee-task warning describes. The stand-in keeps the melee weapon and faces with the player;
  the swing waits for a verified id and offset.

### What changed
- Protocol 3 (`coop-proto`): `pose::MELEE`; the revive in every state (`RevivePhase`, progress, reviver, reviving;
  4 bytes behind the wire-only `REVIVE_META` flag, only while a revive goes on); `Message::Explosion { from, seq,
  position, exp_type }` (types 0..=127, positions on the map). Older peers are refused by version.
- Shared file 7 (`coop-ipc`): every player grows 8 bytes (state and progress in the old padding at 106, reviver and
  reviving at 120 as id + 1 so a zeroed record never names the host); both regions end with an explosion ring of 8
  (`explosion_seq`, `explosions`, and `explosion_from` on the bridge side); `revive_text` gives the HUD lines
  ("Reviving partner... 40%", "Being revived... 40%", "Partner downed - move close to revive"), shown by the launcher
  and `inspect`.
- `coop-bridge`: `ExplosionRelay` (each local explosion numbered and sent 3 × 250 ms; `(from, seq)` taken once; the
  host relays a guest's to the other guests, never back to its sender; queue bounded). The revive travels in the
  state (30 Hz), its completion in the existing `Revive` counter.
- `combat.rs`: `WeaponClass` (unarmed, melee, firearm, throwable, other; thrown before melee before gun, the empty
  hands' group as a melee fallback), `melee_pose`; `ExplosionWatch` armed only by a local throw (7 s) or shot (3 s),
  400 ms cooldown, one explosion per 6 m / 1.5 s, and an explosion shown from another game is never sent back;
  `locate_explosion` uses the yes-or-no sphere test as half-spaces (8 km spheres), 3 × 6 halvings + 1 tests, within a
  metre; the receiving game calls `ADD_EXPLOSION` with damage scale 0 (at most 4 per tick, within 400 m).
- `down.rs`: `DownState` is `Alive -> Downed -> BeingRevived -> Revived (2 s grace) -> Alive`, the bleed-out paused
  while being revived and resumed where it stopped; `Reviver` starts within 2.5 m, kneels every 500 ms, fills 0..100
  % over 3 s, keeps showing 100 % until the partner is up (no false interruption while the revive lands), and is
  interrupted by > 3 m, a vehicle, a shot, going down or a cutscene, the partner leaving or getting up, or another
  partner already reviving them; `RevivedBy` takes the furthest-along reviver and drops one whose progress or states
  stall for 1.5 s. While reviving, attack and sprint are disabled; while down, the weapon wheel too.
- `walk.rs` + `win/game.rs`: `CurbAssist` — under a walk order, within 1.5 m on the map, 0.25..=1.2 m up, slower than
  0.4 m/s: one `TASK_CLIMB` per 1.5 s before `StuckWatch` would teleport. Jump and climb/vault rising edges were
  already copied.

### Unknown until a live run
- Which explosion types the build numbers (the found type is the first of 0..=40 the sphere test confirms; 0 if
  none), and how a zero-damage `ADD_EXPLOSION` looks and sounds; the cost of the 19 sphere tests per explosion.
- Whether `IS_PED_IN_MELEE_COMBAT` / `IS_PED_PERFORMING_MELEE_ACTION (ped, 0, 0)` light up in a fist fight, and
  whether `input_select_weapon` is a control name this build knows (unknown names do nothing).

## 7h. Phases 4 & 5 — the party's wanted level, street traffic & passers-by, the sky (tests only; not yet run live)

### Read in build 1.0.2.1 before use (read only; from the byte-verified native reference)
- 10 new script commands, each checked by `is_handler` before any call (158 in all): `GetPlayerWantedLevel`,
  `RaisePlayerWantedLevel`, `ClearPlayerWantedLevel` (the player's person: an entity, two cells, never a player
  number), `SetCreateRandomCops` (one cell), `GetWindSpeed`, `SetWindSpeed`, `SetWindDirection`, `GetRainLevel`,
  `SetRain`, `GetSnowLevel`. No variant name carries any prefix of the reference's naming.
- **Honest limits**: no cloud-hat commands exist in this build (volumetric clouds come from weather, time of day and
  wind) and no command reads the wind's direction, so the host derives one (`sky::wind_dir`, from its clock and
  weather, a quarter turn a day) and sets it on itself and every guest; snow is read and shown, never set (no
  verified setter); no verified siren query (the traffic `SIREN` bit is on the wire, never set yet); mirrored traffic
  carries no driver person.

### What changed
- Protocol 4 / shared file 8: every state may carry its wanted level (1 byte behind `WANTED_META`); `WorldState`
  carries wind speed (0..=50), direction (wrapped round), rain (-1..=1), the party's level and the traffic switch
  (writer sanitises, reader refuses non-finite numbers); `WorldNpcs` holds 16 (12 in a fight, then
  `npc_flag::AMBIENT` passers-by); `WorldVehicles` carries up to 8 street vehicles (48 B each); `BridgeToGame`
  gains the traffic list, `party_wanted` and the `WORLD_TRAFFIC` flag (bit 7); `WorldSnapshot` grows to 32 B
  (wind, direction, rain, snow); the player's wanted level sits in the old padding at 122.
- `coop-bridge`: `PartyWanted` (the host's own and the guests' within 150 m; a fall only after 1.5 s) sent in every
  `World` and at once when it changes; `HostClock` measures the host's clock pace between `World`s and moves the host
  clock on by its age plus half the round trip before a guest's game compares it; `WorldVehicles` at most 5 Hz,
  dropped after 2 s of silence; `--no-world-traffic` / `LARP_COOP_WORLD_TRAFFIC=0`; a guest's switch is its own
  and the host's together.
- DLL: `wanted.rs` (`WantedApplier`: a rise of the party's level raises once per level, so a player who loses the
  police is never pulled back to the same level and the party can escape; the party's drop to 0 clears; 500 ms;
  guests beyond 150 m keep their own chase; `CopsGate`: no police of its own within 120 m of the host until 150 m,
  always given back on disconnect); `traffic.rs` (`HostTraffic`: 8 nearest within 65 m, moving first, stable
  numbers, never a player's or a stand-in's vehicle; `TrafficPlanner`: one request at a time and at most one per
  300 ms, removal when unlisted, a copy the local player gets into let go at once and never asked for again while
  listed; `suppress`: the six density multipliers at 0 within 120 m until 140 m); mirrored traffic glides by the
  Phase 2 steering of its kind, never collides with the local player beside or boarding it; `mirror.rs` fills with
  passers-by within 45 m after the fight, made at most one per 200 ms; `sky.rs` (`CLOCK_SLACK_S` 5, `SkyFollow`
  sets only what changed and gives rain and wind speed back on disconnect). The world is read every 33 ms sample
  (was 1 s) so the clock the host sends is fresh.
- Launcher: "Sync nearby street traffic & crowd" (persisted; `--no-world-traffic` to the bridge and
  `LARP_COOP_WORLD_TRAFFIC` to the game).

### Unknown until a live run
- That `RAISE_PLAYER_WANTED_LEVEL` dispatches police at once and `SET_CREATE_RANDOM_COPS(false)` stops a guest's own.
- The cost of the 5 Hz vehicle pool walk on the host and of steering 8 copies on a guest; how driverless copies look.
- Whether `SET_RAIN(-1)` gives the rain back to the weather in this build, and that matched clock, weather, wind and
  rain make the clouds look alike.

## 7i. Live-session hotfixes (from a real transatlantic 20+ minute session on v0.2.2; tests only since)

### 1. Vehicles disappearing when boarding a car (critical)
- Cause: `Car::adopt` kept a vehicle of the world as `Here { held: false }`, and `Car::drop_in` destroyed it like one
  this side made (partner got out, model swap, `DrivePlan::Share`); the guards before removal only looked at the
  vehicle the local player already sat in, not at one they were getting into or standing by.
- Fix: `Car::Here { adopted }`: an adopted vehicle is never destroyed, only let go. One guard,
  `vehicle::should_preserve_vehicle` (the local player sits in it, is getting into it, or stands within 6 m),
  decides every release through `Car::release` / `let_car_go`: the leave grace (`Leave::Detach` when it ends with
  the player beside it), `DrivePlan::Share` and `Adopt`, a model swap, a stand-in removed or dead, and the street
  traffic copies (removal and teardown let a copy at the player go, and never make it again while listed).
  `Live::let_go` also lets off the handbrake and turns gravity back on. `SET_VEHICLE_ON_GROUND_PROPERLY` only on a
  vehicle this side made, never adopted, never one the local player sits in or is getting into
  (`vehicle::may_ground`).

### 2. A player vanishing from the others' maps while their pause menu is open
- Cause: the pause stops the script thread; the worker's `idle()` saw no sample for 1.5 s and cleared `local_valid`,
  so the bridge stopped sending the player and the others dropped the stand-in and the blip.
- Fix: `pause::idle_publish`: attached, still riding, sampled before and valid: the player stays valid, frozen
  (no speed, gait still, no jump, aim, fight, climb, vault or dive) with the new `pose::PAUSED` bit and a clock
  that moves on with each 500 ms heartbeat (a repeated sample time would only refresh liveness, never show the
  pause); otherwise invalid as before. The bridge sends a paused player at 3 Hz (`PAUSED_STATE_MS`); a game that
  is gone stops its heartbeat and is dropped as before. `(Paused)` in the launcher, `inspect` and the status file.
  `PAUSED` joins protocol 4 (not released yet: no version change).

### 3. Ten seconds as the wrong protagonist after a respawn
- Cause: the borrowed character's death put the switch in the 10 s failure cooldown.
- Fix: `SwitchState::Respawn`: the switch back comes `SWITCH_RESPAWN_MS` (500 ms) after the player stopped being
  busy; `protagonist::switch_busy` is true while in a vehicle, dead or dying, ragdolled, down, held, the screen
  faded or fading, in a cutscene, during the title's own switch, or before the world settled. Real failures still
  back off 10 s (30 s when the game took control).

### 4. Guest missing mirrored people / empty streets & fence-climb crash hardening (`v0.3.1`)
- **Empty streets when guest mirrors fail or lag**:
  - `step_guest_traffic` previously zeroed all six density multipliers (pedestrians + vehicles) unconditionally near
    the host, and `step_guest_mirror` zeroed all three pedestrian multipliers even when `0` mirrored people were
    actually present.
  - Fix: separated pedestrian density (`mirror::ped_density_for`) and vehicle density
    (`traffic::vehicle_density_for`): untouched (`None`) at `0` live mirrors, `0.25` at `1..=2`, `0.0` from `3` up.
  - Serialized guest mirrored-ped loading (`busy` gate: one model loading at a time, `AMBIENT_EVERY_MS = 500 ms`,
    max `8` ambient passers-by), added host pre-filtering (visible + valid + resolvable model) + `8 m` stickiness
    hysteresis to avoid `CreatePed`/`Destroy` churn, checked `DressOutcome` & visibility (dropping undressed
    `NoOutfitHandle` ghosts), added session model blacklisting (`ModelStrikes`), and added guest diagnostic logs.
- **Fence-climb crash hardening & traffic stability**:
  - Verified exact 1.0.2.1 cell counts & null-checked handlers for `IsPedJumping`, `IsPedClimbing`,
    `IsPedVaulting`, `IsPedDiving`, `IsPedPerformingMeleeAction`, `TaskJump`, and `TaskClimb` (which traps on task
    pool exhaustion).
  - Guarded `TaskJump` and `TaskClimb` (copied climbs + `CurbAssist`, cooldown `2500 ms`, blocked during `step.hold`)
    with `stance::MoveGuard` / `may_take_move` (never ordered on dead, seated, already climbing/vaulting/jumping/
    falling/ragdolled stand-ins), added `LARP_COOP_CLIMB_SYNC=0` kill switch, added `SwitchBusy::moving` so
    `LocalRoleSwitch` stays quiet mid-climb/vault, restricted street traffic mirroring to road vehicles on wheels
    (`Ground` / `Bike`, excluding boats and aircraft), paced spawns to `500 ms`, and blacklisted failing traffic
    models after 2 failures.

## 8. Still to confirm in `larp.exe`
1. Run 2c live: `p1` visually seeing `p2` as the secondary protagonist on the same floor (`Beside` Z fix + `RoleOverride`
   + `DressOutcome` + `vis=Some(true)`), and `p2` seeing `p1`.
2. Parking a **nearby** companion NPC and restoring it without breaking a mission (switch off with
   `--no-dedup-secondary` / `LARP_COOP_DEDUP_SECONDARY=0`).
3. The run-3 fixes live: `verified M/N` close to `N/N` for both protagonists; no duplicated vehicle when getting
   out, swapping and sharing; `seated_ok=true` while driving and as a passenger; no second parking after the role
   switch. Death/respawn mirroring live.
4. Windows, and a real long-distance session (≥ 30 min) over Tailscale or a forwarded UDP port.
5. Double-clicking the `.bat` files on real Windows (SmartScreen with an unsigned `.exe`, firewall prompt, Tailscale
   address shown).
6. The default shared-file path (`/tmp` ≡ `Z:\tmp`) inside `unshare -rnm` without setting `LARP_COOP_IPC`.
7. Block 1 live: stand-ins standing still with idle animations and turning without snapping; the first
   `jumps as the remote player jumps` line and the jump visible; `stuck … put there` only at real obstacles; vehicles
   gliding without bounce or slingshot at ~130 ms RTT, riding along in a stand-in's vehicle without warps; which
   waypoint blip style 1.0.2.1 accepts (`remote players' map waypoints shown with blip style …`) and that it is
   visible and distinct; `GET_WAYPOINT_COORDS`' `z`.
8. Block 2 live: the start-up line shows 124/124 commands and `cash ok` with no missing sites;
   `holds the remote player's weapon …` (or the collection fallback line); `aims with the remote player`; `shows the
   remote player's shots as zero-damage bullets` with sound, tracer and impact and no damage to anyone; climbs and
   crouches seen; `down: low health: down`, then a revive by standing beside the downed player for 2 s
   (`revived … by standing beside them`, `down: revived by a partner`), the 180 s bleed-out and a one-shot death
   (`bringing them back`, at most 5 s); `coop-bridge inspect` showing name tags that follow the stand-in on screen.
9. Block 3 live: `story state: mission=... cutscene=...` on story mission/cutscene entry with `LocalRoleSwitch` and
   `SecondaryDedup` yielding cleanly; guest `cutscene hold` freeze and post-cutscene regroup behind host; host
   `combat mirror (host): sharing N nearby combat/mission person(s)` and guest mirrored enemies + ambient thinning +
   forwarded hits killing real host enemies; `local_cash` visible in `inspect`, host `shared cash: mission payout +N`,
   and guest `shared cash: confirmed +N in balance` via `GrantCash`.

10. Phase 1–2 live: `local vehicle has network id N` on both sides with the same N when sharing a vehicle; two
   players driving the same model side by side keep two vehicles; a passenger stays seated through a short flag
   drop; walking up to and getting into a remote player's car without being run over or dragged; a boat and a
   helicopter followed without sinking or falling; the guest's start-up: role switch first, then `put beside the
   host (… heading … kept)` and `let go just above the ground`, with no camera jerk.

11. Phase 3 live: `weapon … is Melee/Throwable/Firearm` lines; a grenade on one side seen and heard on the other with
   nobody hurt there (`an explosion the local player caused …`, `shows player N's explosion …`); `reviving … kneeling
   beside them`, the launcher's "Being revived... N%" on the downed side, an interruption by walking off, then
   `revived …` and the 2 s grace; a stand-in climbing a curb (`stalled at a curb or ledge … climbs it`).

12. Phases 4 & 5 live: `the party is wanted (N): raised to it` on the partner within 150 m, `the party lost the
   police: wanted level cleared`, `near the host: no police of this game's own`; `street traffic (host): sharing N
   nearby vehicle(s)` and `street traffic (guest): near the host: own streets emptied`, a mirrored car got into
   (`it is theirs now`), passers-by in `combat mirror (host): … passer(s)-by`; `clock, weather, wind and rain are the
   game's own again` after disconnecting; the clouds alike on both screens.

13. The hotfixes live: getting into a partner's parked or abandoned car never makes it vanish (`their vehicle is
   left to the world`); opening the pause menu keeps the stand-in and blip on the partner's screen, shown
   `(Paused)`; after a death as the borrowed protagonist, the switch back half a second after the hospital fade-in.

14. `v0.3.1` live (2-window local test + remote): guest `combat mirror (guest): first mirrored person ...` and
   `N/M here (...), ped density ...` show visible mirrored NPCs (and if none spawn, local streets stay populated
   instead of empty); `street traffic (guest)` mirrors only road vehicles (`Ground`/`Bike`, no boats); climbing
   fences and curbs as host or guest (including as the borrowed secondary protagonist) runs cleanly with zero crash.

15. `v0.3.3` live (zero-clipping vehicles + hard crash shields): startup banner logs `larp_coop.dll 0.3.3 loaded` and
   159/159 commands (including `SetEntityLoadCollisionFlag` `0x12b7f8d164611ce5` @ `+0x3c14600`); remote cars and
   mirrored street vehicles hold frozen until terrain collision loads, unfreeze and settle on wheels without falling
   through the road (including at 80–120 m or on newly streamed tiles), ease yaw without fighting suspension pitch/roll,
   and engage the handbrake below `0.35 m/s`; long roaming sessions stay within the `<= 2` in-flight model streaming
   cap, `< 80%` live pool ceilings, 200 ms ped / 300 ms vehicle spawn pacing, and transition pause guard.

16. `v0.4.0` live (OneSync-style 120 m dynamic focus bubble + tiered delta-sync, Protocol v5, IPC v9 13 696 B):
   startup banner logs `larp_coop.dll 0.4.0 loaded`; host scans up to 48 NPCs (priority: combat/fleeing -> linked
   vehicle occupants -> calm pedestrians, `+12 m` stickiness) and 24 vehicles (wheeled, boats and aircraft, `+15 m`
   stickiness) within 120 m; `coop-bridge` delivers Tier 1 (`10 Hz`) / Tier 2 (`280 ms`) delta updates with `0.15 m` /
   `5°` suppression, `1.5 s` periodic refresh, explicit scope-exit despawns, and MTU-safe chunking (`<= 1100 B`
   sealed); guest defers spawning linked vehicle occupants until their mirrored vehicle is live and seats them cleanly
   with `SET_PED_INTO_VEHICLE` (never floating on the road), scales caps dynamically under live pool pressure
   (`<55% -> 48/24`, `55–70% -> 24/12`, `70–80% -> 12/6`, `>=80% -> 0`), and reports live bubble counts and pool fill
   percentages in the launcher header and exported `ipc-status.txt`.

## 9. Reproduce
```
cargo test
MSVC_SYSROOT=/path/to/msvc ./build-all.sh
MSVC_SYSROOT=/path/to/msvc ./package-all.sh
CHAOS_PY=/path/to/coop-anything/tools/chaos/chaos.py ./test-chaos.sh   # default: ../coop-anything/tools/chaos/chaos.py
MSVC_SYSROOT=/path/to/msvc ./test-wine.sh                              # optional, needs Wine
```
