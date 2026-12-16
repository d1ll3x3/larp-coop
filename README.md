# larp-coop

> A co-op mod for [larp](https://github.com/gamingwithhomie/larp), a compatibility layer that runs an Xbox Series
> title natively from user-supplied files. This repository contains no game files, copyrighted code, or assets. You
> must provide your own copy of the title. Not affiliated with or endorsed by the title's developer or publisher.

Two-player co-op for the title's story mode, for **build 1.0.2.1** of the target title binary as mapped by `larp`
(BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`), between **Linux (Proton,
`unshare -rnm`)** and **native Windows**, tuned for transatlantic links (~130 ms RTT). One player plays the
*primary* protagonist (the host by default), the other the *secondary* one.

## Current development build

**2.0.0-beta.1 (local candidate — offline checks & packaging complete; live real-game validation pending, not published)** uses a dedicated server, one client per player, **protocol 26**, and **shared memory IPC version 25 (`LARPC25`, `74_816` bytes)**. The [validation record](qa/BETA.md) and [network/soak report](qa/BETA_NETWORK_RESULTS.md) record the complete offline verification (`570/570` workspace tests, `6/6` 30-min soak in `1863.05 s`, `68/68` Python QA, `PACKAGE: OK`, `9/9` SHA-256 `OK`, and `WINE: PASS` with `376/376` Windows tests) alongside the remaining live in-game release gates.

> **Important status notice:** All automated offline, 30-minute simulated soak, packaging, checksum, and isolated Wine checks have passed for `2.0.0-beta.1`. This candidate is **not published** yet: live in-game visual free-roam validation, live 2-mission Story testing, and live real-save reload/restore testing remain pending.

### What is included in the `2.0.0-beta.1` candidate (verified offline)
- **Host-authoritative Story Co-op (Option B safe degradation — `coop-proto` v26, `coop-ipc` v25, `coop-server`, `coop-client`, `larp_coop.dll`):**
  - Authoritative server `StoryCoordinator` (`Idle -> Active / Cutscene / Paused -> PendingOutcome -> Idle`) with wrap-safe monotonic epochs (`session_id`, `mission_seq`, `attempt_seq`, `revision`) and Rev 2 CAS-bound `StoryCmd` (`attempt_seq` + `expected_revision`) so double-clicks and delayed stale commands cannot mutate newer attempts.
  - Falling `IN_MISSION` transitions strictly to neutral `PendingOutcome` and **never** infers mission victory, completion, or failure.
  - Primary Host-only F1 menu rows (`STORY:<DONE|RETRY|ABORT>`, `OBJ:<MARK|CLEAR>`) with map-waypoint-sourced objectives (never invented coordinates) and honest non-save toasts; Guest HUD cards, objective radar/3D badge, and voluntary F1 regroup (never auto-warps or touches cutscene controls).
  - Fail-closed mission ally protection (`MISSION_FRIENDLY` via bidirectional relationship checks and targeted `IsPedInCombat(ped, host)`) plus an opt-in, off-by-default read-only Stage 0 telemetry probe (`LARP_COOP_STORY_PROBE=1`).
- **Open-world ambient sweeper & health hardening (`larp_coop.dll`):** Option A fixes from [qa/AMBIENT_REVIEW.md](qa/AMBIENT_REVIEW.md) separating attempted vs. committed vs. pending deletions, preventing `MISSION` tagging of non-removable entities, preserving players/protagonists/shared/mission entities, and tracking live vs. peak pool occupancy.
- **On-foot locomotion, vehicle exit & campaign save-sync hardening (`larp_coop.dll`, `coop-proto`, `coop-launcher`, `coop-server`):** preserves all `alpha.57` locomotion and vehicle-exit fixes plus scoped, fail-closed campaign save sync backed by real loopback Launcher <-> Server E2E regressions ([qa/SAVE_HANDOFF.md](qa/SAVE_HANDOFF.md)).
- **Free-roam QA tooling (`coop-client`, `qa/`):** `--secret-stdin`, extended `inspect --json` remote movement and `"story"` telemetry, the `movement-matrix` single-instance bot scenario, and free-roam preflight rejection of non-Idle story phases.

### Explicit `2.0.0-beta.1` limitations
- **Independent story scripts & Option B manual confirmation:** each game still runs its own story scripts. The engine does not automatically detect mission objectives, checkpoints, or completion; the Primary Host confirms Retry/Complete/Abandon or marks/clears a waypoint objective manually via F1.
- **No save, cash, inventory, or story-global mutation:** confirming a mission outcome in F1 updates co-op session state only and **never** writes or mutates disk save files, balances, or story globals.
- **Pending live validation:** live 1-instance + bot free-roam visuals ([qa/LIVE_CHECK.md](qa/LIVE_CHECK.md), [qa/FREE_ROAM_QA.md](qa/FREE_ROAM_QA.md)), live 2-mission Story Stage 0 + F1 trials ([qa/STORY_PROBE.md](qa/STORY_PROBE.md)), and live campaign save/exit/reload/restore + native Windows NTFS reparse-point checks ([qa/SAVE_HANDOFF.md](qa/SAVE_HANDOFF.md)) remain pending.

Use `coop-client inspect --ipc PATH --once --json` to inspect live IPC v25 headers (`LARPC25`, `74_816` B), local/remote mission & cutscene flags, and the authoritative `"story"` snapshot. For guided test procedures, see [Beta.1 validation & live guides](qa/BETA.md), [one-game free-roam QA](qa/FREE_ROAM_QA.md), [live desktop check](qa/LIVE_CHECK.md), and [two-mission Story probe guide](qa/STORY_PROBE.md).

<details>
<summary>Historical architecture, commands and limitations from earlier releases</summary>

The sections below describe older builds. Check the current executables'
`--help` output before using commands from these notes.

## Architecture

```
 PC 1 (Linux/Proton or Windows)                                   PC 2
 ┌──────────────── larp.exe (no network) ────────────┐
 │ target title, build 1.0.2.1                        │
 │   └─ mods/larp_coop.dll ── script thread ─────┐    │
 └───────────────────────────────────────────────┼────┘
                      shared file coop-ipc (mmap / MapViewOfFile, seqlock, v6, 7936 B)
                                                  │
                                          coop-bridge ◀── UDP 27060, BLAKE3-sealed ──▶ coop-bridge ── ... ── larp_coop.dll
```

- **`larp_coop.dll`** (`crates/larp-coop-dll`): loaded by `larp` from `mods/`. `DllMain` only starts a thread; it
  waits for the title's image (checking the build by its bytes) and for its scripts to run, then rides two script
  commands to do its work on the title's script thread. **It never opens a socket and never touches the GPU** (no
  DX12/Vulkan/NVAPI/overlays): the very same DLL, byte for byte, for Proton and for Windows. Its imports are only
  `kernel32`, `ntdll` and `api-ms-win-core-synch`. It reads the local player and shows the remote players as
  stand-ins (on foot, copying their jumps, climbs, vaults and crouches, driving, as passengers, holding their
  weapon, aiming with them and showing their shots as zero-damage bullets), with map blips and a marker for each
  remote player's map waypoint, appearing beside the host, shared clock/weather; it puts the local player down
  instead of dying while a partner can revive them (kneeling beside them for 3 s, the progress shown in every game), publishes each stand-in's name-tag
  screen position for an external overlay, yields role switches and companion hiding to active story missions and
  cutscenes (holding nearby guests through the host's cutscene and regrouping them behind the host afterwards),
  mirrors up to 12 nearby host combat/mission people to nearby guests with hit forwarding back to the host, shares
  positive mission cash payouts via the title's own grant transaction, and hides the companion protagonist while a
  remote player plays them so no protagonist appears twice.
- **`coop-ipc`**: a memory-mapped file with two lock-free seqlock regions; layout pinned by `const` asserts,
  identical in ELF and PE (version 6, 7936 bytes: the DLL and every `coop-bridge` must be of the same release; restart
  the bridges after updating the DLL). Path: `LARP_COOP_IPC`, else `/tmp/larp-coop-ipc.bin` ≡ `Z:\tmp\larp-coop-ipc.bin` under
  Proton, else `%TEMP%\larp-coop-ipc.bin`.
- **`coop-bridge`** (`crates/coop-bridge`): `host`, `join`, `bot`, `inspect`. UDP with BLAKE3 encryption and MAC, a
  replay window, interpolation with an adaptive playback delay (100–260 ms), automatic reconnection after outages > 8 s.
- **`coop-launcher`** (`crates/coop-launcher`): cross-platform desktop GUI (`eframe`/`egui`, Linux Wayland/X11 +
  Windows x64) to host, join, or test with a bot, install/verify `mods/larp_coop.dll` in one click, copy Tailscale/LAN
  addresses, toggle features, monitor live `coop-ipc` status, and stream bridge/game logs.
- **`coop-proto`**: messages (protocol version 4: combat, stance, melee and mission/cutscene bits, the revive and the
  wanted level in every state; the world with clock, weather, wind, rain, the party's wanted level and the traffic
  switch; `Revive`, `WorldNpcs` (16), `NpcHit`, `PartyReward`, `Explosion`, `WorldVehicles` (8); no datagram over
  1150 B), sealing, interpolation and the test bot (deterministic by wall clock).

## Build, test, package

Requirements: Rust 1.98.1 with the `x86_64-unknown-linux-gnu` and `x86_64-pc-windows-msvc` targets
(`rust-toolchain.toml`), `lld-link`, `clang-cl`, `llvm-lib`, an MSVC sysroot (e.g. made with `xwin splat`) in
`MSVC_SYSROOT` or `./deps/msvc`, and `python3`; Wine is optional. Everything builds offline from the local crate cache.

| Command | What it does |
|---|---|
| `cargo test` | Linux tests (protocol, multi-process IPC, the DLL's pure logic). |
| `MSVC_SYSROOT=… ./build-all.sh` | `dist/linux/coop-bridge`, `dist/windows/coop-bridge.exe`, `dist/shared/larp_coop.dll` (+ `file`, SHA-256, imports, a `strings` check for local paths). Reproducible PE files (`/Brepro`, no PDB); no symbols, debug info or local paths in any binary (`--remap-path-prefix`). |
| `./test-chaos.sh` | Real UDP through the `coop-anything` network chaos relay (`CHAOS_PY`): 130 ms RTT, transatlantic, bad wifi, corruption, 3 s and 9 s outages, with a bot on foot and one that drives. `RESULT: PASS`. |
| `MSVC_SYSROOT=… ./test-wine.sh` | Windows tests under Wine (the ride on a synthetic handler, `LoadLibraryW` of the DLL), the shared file across Linux↔Wine, and the package's `.bat` files actually run. `WINE: PASS`. |
| `MSVC_SYSROOT=… ./package-all.sh` | `dist/larp-coop-windows-x86_64.zip` and `dist/larp-coop-linux-x86_64.tar.gz`, verified (exact contents, the same DLL by SHA-256, CRLF, permissions, a run of the Linux scripts). `PACKAGE: OK`. |

## Player packages

- **Windows** (`larp-coop-windows-x86_64.zip`): `coop-launcher.exe` (GUI), `mods/larp_coop.dll`, `coop-bridge.exe`,
  `host-primary.bat`, `join-secondary.bat`, `test-bot.bat`, `check-status.bat`, `larp-coop-tune.example.txt`,
  `SHA256SUMS.txt`, `README.txt`.
- **Linux** (`larp-coop-linux-x86_64.tar.gz`, folder `larp-coop-linux-x86_64/`): `coop-launcher` (GUI), the same
  `mods/larp_coop.dll`, `coop-bridge`, `host-primary.sh`, `join-secondary.sh`, `test-bot.sh`, `check-status.sh`,
  `common.sh`, `larp-coop-tune.example.txt`, `SHA256SUMS.txt`, `README-LINUX.md` (`unshare -rnm` and `LARP_COOP_IPC`).

Install = copy `mods/larp_coop.dll` to `<larp>/mods/`. Uninstall = delete it. Network: Tailscale (recommended) or
UDP 27060 forwarded to the host.

## Verified automatically, verified in the real game, still to confirm

First live run (2026-12-06): `larp.exe` + Proton + AMD RX 7800 XT + `unshare -rnm`, ~8 min of story mode with
`coop-bridge host` + `coop-bridge bot`, `LARP_COOP_SPAWN=1` and `LARP_COOP_IPC` on a shared path. Source: that
session's `larp-coop.log` (summary in `NOTES.md`, "Live run 1").

| Area | Verified automatically | **Verified in a real `larp.exe` run** (Linux/Proton AMD) | Still to confirm |
|---|---|---|---|
| DLL start-up | `LoadLibraryW` under Wine, deferred thread, ride on a synthetic handler | Image 1.0.2.1 found in **507 ms**, TLS offset `0x1478`, **32 script threads** after ~25 s, ride on the script thread, **71/71** script commands, secondary-ped command at **+0x4500980**, ~1560–1790 ticks/min for 8 min | Windows |
| Shared file | Linux mmap ↔ Wine MapViewOfFile, multi-process, restarts | Live IPC through `unshare -rnm` (with a common `LARP_COOP_IPC`) | The default `/tmp` ≡ `Z:\tmp` path |
| Stand-ins | Pure logic (walking, standing still once then idle, turning on the spot, stuck watch, copied jumps and level checks, model choice) | **The secondary protagonist visible** as the bot's stand-in (MetaPed dressed with `outfit 0x0` → `PickOutfit`) | Walking quality in detail; Block 1 movement (`TASK_STAND_STILL`, `TASK_JUMP`, `SET_PED_DESIRED_HEADING`, layouts read in the binary) live |
| Protagonists | Model choice, parking/restoring the companion against a pretend world | Real model keys: **primary `0xfbf1dae41545b75d`**, **secondary `0x6b13b6b43f959856`** | The parking-loop fix (below) live; parking a **nearby** companion without breaking missions |
| Map blips | Style hashes, keeper-script choice; waypoint blips added/moved/removed (pure plan), waypoints end to end through UDP, chaos and Linux↔Wine | `BLIP_STYLE_FRIENDLY` made a valid blip | Seen on the map, removed on close; which waypoint style the build accepts |
| Protocol and network | Encryption/MAC, anti-replay, roles, reconnection; real UDP with chaos and 3 clients | Host + bot on one machine | A real long-distance session over Tailscale/IP (≥ 30 min) |
| Interpolation | Adaptive delay 140–260 ms depending on the link; never blended across getting in/out of a vehicle or a model change | — | How it feels at ~130 ms RTT |
| Vehicles | Vehicle state end to end; `Car`, `steer` (capped glide, gravity on the ground), eased rotation, 40 m warp while the local player rides along, passenger seats (`IS_VEHICLE_SEAT_FREE` wait), exit grace, no-duplicate sharing/adoption, streaming range, seat re-checks against a pretend world | Spawned and driven in the 2-window run, which also showed duplicates and unseated stand-ins (fixed since, not yet re-run) | The fixes live |
| Outfits | 64-item snapshots end to end; only-what-is-lacking layering within the 24-layer cap, batches, read-back | Items read and handed over in the 2-window run (clothes did not match: cause found in the binary, fixed since, not yet re-run) | The `verified M/N` line in the next live log |
| Beside the host, clock/weather | Pure logic | — | Live (needs a real `join`) |
| Weapons, aim, gunfire (Block 2) | 34 new script commands and 2 engine sites byte-checked against the binary; `WeaponSync` (transaction → collection fallback → equip, back-off), aim point from the camera in radians, shot counting and 90 ms pacing, aim orders, 12/13-cell layouts; combat fields end to end through UDP, chaos and Linux↔Wine | — | Whether a stand-in has an inventory for the transaction; the aim task and zero-damage bullets as seen and heard |
| Stance (Block 2) | Climb/vault copied once with the walk held 1.2 s, still crouch re-ordered every second, dive and level checks | — | `TASK_DUCK`/`TASK_CLIMB` as seen |
| Down and revive (Block 2, Phase 3) | `DownState` (15 %, 180 s bleed-out paused while being revived, team wipe, 5 s death undo, 2 s revived grace), `Reviver` (2.5 m to start, 3 m to keep, 3 s, interrupted by distance, vehicle, shot, cutscene), `RevivedBy` (1.5 s stall); a revive crossing a real host/join session both ways, counted once; the revive state crossing three bridges | — | Everything live: the hold, the kneel, the progress on both screens, the one-shot-death undo, which control hashes the build knows |
| Melee, throwables, explosions (Phase 3) | 8 new script commands byte-checked; `WeaponClass`, `melee_pose`, `ExplosionWatch` (arming, cooldown, dedup, no echo), half-space `locate_explosion`; `Explosion` relayed once to every other game across three bridges | — | Which explosion types the build has; how a zero-damage explosion looks and sounds; the melee bit in a real fight |
| Name tags (Block 2) | Shared-file layout (v5/v6), `inspect` output | — | Screen positions live (no overlay ships yet) |
| Missions & cutscenes (Block 3) | 7 story/cutscene commands byte-checked; `StoryWatch` debouncing, `role_switch_gate`, `dedup_allowed`, `CutsceneHold` (freeze/warp/collision/release) | — | Live mission entry, cutscene hold and post-cutscene regroup |
| Wanted level (Phase 4A) | 4 police commands byte-checked (the player's person, two cells); `PartyWanted` (150 m, 1.5 s fall grace), `WantedApplier` (raise once per level so a party can escape, clear on the party's drop to 0, 500 ms), `CopsGate` (120/150 m, always given back); the party's level crossing real bridges both ways | — | How `RAISE_PLAYER_WANTED_LEVEL` and the police react live; whether turning a guest's own police off near the host feels right |
| Street traffic & passers-by (Phase 4B) | `HostTraffic` (8 nearest within 65 m, moving first, stable ids, never a player's vehicle), `TrafficPlanner` (1 vehicle per 300 ms, one at a time, handoff when the local player gets in), ambient fill to 16 (45 m, 1 per 200 ms), `suppress` (120/140 m); `WorldVehicles` (387 B) end-to-end with the kill switch | — | The pool walk's cost at 5 Hz, driverless mirrored cars as seen, empty streets near the host |
| Sky (Phase 5) | 6 wind/rain/snow commands byte-checked; deterministic `wind_dir`, `SkyFollow` (set only what changed, given back), `HostClock` (pace measured, moved on by age and half the round trip), `CLOCK_SLACK_S` 5 | — | Whether matched clock, weather, wind and rain make the volumetric clouds look the same on both screens |
| Combat mirror (Block 3) | 10 pool/combat/damage commands byte-checked; `HostMirror` (<= 12 NPCs, stable IDs, 3 s dead window), `GuestMirror` (`plan_mirrors`, 1 spawn/tick, `HitTrap`, `HitQueue`); `WorldNpcs` & `NpcHit` end-to-end across two bridges and Linux↔Wine | — | Live pool walk, mirrored enemies, ambient thinning, hit forwarding |
| Shared mission cash (Block 3) | 3 cash engine sites byte-checked; `CashGrantRequest` (0x40 B) layout; `PayoutWatch` (mission-only positive deltas <= 500 000, no self-grant loop) & `GrantQueue` (<= 100 000 batches, balance readback); `PartyReward` 3× retry counted once across two bridges | — | Live `CashBalance` read and `GrantCash` transaction confirmation |
| Packages | Exact contents, the same DLL by SHA-256, `.bat`/`.sh` run (Wine/bash) | — | Double-click on real Windows (Defender/Firewall) |

A clean exit with code 0 on close was reported by the tester (it is not in `larp-coop.log`).

### Fixed after live testing
- **Outfits that did not match (2-window run 3)**: the snapshot kept only the first 32 items of a hash-sorted list,
  and each synced item becomes one MetaPed layer, which build 1.0.2.1 refuses past 24 layers per person (read in the
  binary). Now: 64 items (IPC version 3, 6528 bytes), only the items the stand-in lacks (or wears in another colour)
  are layered, within the cap, 4 every 60 ms, and the stand-in is read back 1 s later (`verified M/N ...`).
- **Duplicated vehicles and stand-ins beside their seat (2-window run 3)**: a stand-in's vehicle is removed 1.5 s
  after its player gets out (left to the local player if they sit in it); a remote driver in the very vehicle the
  local player sits in shares it instead of getting a copy; an empty vehicle of the model right there is adopted; no
  vehicle is asked for beyond 110 m; the seat is checked every 200 ms in every seat and re-seated when wrong; the
  vertical pull is softer and bounded.
- **Companion parked twice after the role switch**: the companion dedup now leaves alone the story ped the local
  role switch already parked.
- **Loading-screen crash (`0x80000003` in `RequestModel`)**: During a 2-window test, a joining instance still on the
  loading screen reported placeholder model `0xb7b4fc806678d5d2` and requested models before entering the world. The
  DLL now filters `MODEL_PLACEHOLDER`, waits until the local player is inside the playable world plus a 2 s settle
  window (`WORLD_SETTLE_MS`), and validates unknown models with `IsModelValid` before requesting them (verified
  crash-free in the second 2-window run).
- **Different-floor `Beside` and stand-in visibility diagnostics**: `Beside` previously skipped relocation whenever
  `|dz| <= 30 m`, leaving two players on different floors (e.g. `2.8 m` apart vertically) separated; vertical
  tolerance is now `NEAR_ALREADY_Z_M = 2.0 m`. The DLL also resolves `SET_ENTITY_VISIBLE` / `IS_ENTITY_VISIBLE` in
  the single PE exception-directory scan, logs full `DressOutcome` + cached named-outfit fallback + coords/distance/
  visibility on spawn and every 30 s, and uses `ModelFrom::RoleOverride` when complementary roles load the same save
  before switching (opt-out: `LARP_COOP_EXACT_REMOTE_MODEL=1`).
- **Death / respawn mirroring & waypoint foundation**: Stand-ins mirror remote `DEAD` transitions (downed via
  `SetEntityHealth(..., 0, ...)`, recreated on respawn); `IS_WAYPOINT_ACTIVE` / `GET_WAYPOINT_COORDS` are resolved
  and logged for upcoming shared waypoint sync. See [`ROADMAP.md`](ROADMAP.md) for the full gameplay roadmap
  (missions, vehicles, health/revive, weapons/items, shared cash).
- **Parking loop every 20 s**: the game holds the inactive protagonist at `[4000, 4000, 2500]`/`[4000, 4000, 20]`;
  the DLL now only parks a companion within 250 m of the player, at a playable height and outside that area, with
  20 s → 60 s → 180 s backoff if reclaimed (verified in the 2-window logs: `out of reach at [4000, 4000, 2500]`).
- **The right stand-in at once**: a remote player without a model (the bot) whose role is secondary appears as the
  secondary protagonist right away (`KnownRole`), instead of a clone of the primary first.
- **Outfit diagnosis** in the log (`named`, `layered (kind=3)`, `no layers`…) and a warning if the assigned role does
  not match the character being played.

## Known limitations

| Limitation | Detail |
|---|---|
| Independent worlds | Each game still runs its own story scripts and simulates its own traffic and police; story globals are never modified. Near the host, up to 12 combat/mission people plus passers-by (16 in all) and the host's 8 nearest street vehicles are mirrored to guests (whose own streets are emptied), guest hits are forwarded back to the host, the party shares one wanted level, and host mission cash payouts are shared via official grant transactions. Mirrored street vehicles carry no driver person (the budget). Turn off with `--no-combat-mirror` / `LARP_COOP_COMBAT_MIRROR=0`, `--no-world-traffic` / `LARP_COOP_WORLD_TRAFFIC=0` (launcher: "Sync nearby street traffic & crowd") and `--no-share-cash` / `LARP_COOP_SHARE_CASH=0`. |
| Clouds | Build 1.0.2.1 draws volumetric clouds from the weather, the time of day and the wind; it has no cloud-hat commands and no command to read the wind's direction. The host derives a direction from its clock and weather and sets it on itself; guests follow the clock (within 5 game seconds), weather, wind speed, direction and rain. Snow is shown in `inspect` only (no verified command sets it). |
| Combat & damage | Partner stand-in bullets do zero damage (no friendly fire). On mirrored combat people, guest hits are trapped and forwarded to the host, whose world applies the real health loss and death. Turn off player combat mirroring with `LARP_COOP_COMBAT=0`. |
| Going down | While a partner is up, low health puts a player down (invincible, held in place, crouched, controls disabled) instead of dying; a partner kneeling within 2.5 m fills the revive over 3 s (moving beyond 3 m, a vehicle, a shot or a cutscene interrupts it, and the bleed-out goes on). Build 1.0.2.1 has no verified command to take control away or ragdoll, so being down is approximated. Turn off with `LARP_COOP_DOWN_STATE=0`. |
| Moves | Jumps, climbs, vaults and still crouches are copied; crouch-walking, ragdolls, cover and swimming animations are not (no verified command, or an empty one in this build). |
| Name tags | The DLL writes each stand-in's screen position, distance, health and down state into the shared file (`coop-bridge inspect` shows them); the title has no verified text-drawing command, and no overlay ships yet. |
| One build only | Only 1.0.2.1 under `larp`; with another one the DLL changes nothing and says so in `larp-coop.log`. |
| Hiding the companion | May clash with missions that need it (the game wins: if it moves it back, it is let go). Can be turned off: `--no-dedup-secondary` or `LARP_COOP_DEDUP_SECONDARY=0`. |
| Character switching | Automatic local role switch via `CHANGE_PLAYER_PED` (`0x0AB768C90340657C`, preserving and restoring the original story ped on death/disconnect/takeover; opt-out `LARP_COOP_AUTO_ROLE_SWITCH=0`), or manual via the game's character wheel. |
| Visual delay | The other player is shown 0.10–0.26 s in the past (which is what keeps them smooth). |
| Partly tested live | See the "Still to confirm" column and `NOTES.md`. |

</details>

## License

GPL-3.0-or-later (`LICENSE`). Third-party material is listed in `NOTICE.md`.
