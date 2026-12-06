# NOTES — larp-coop engineering log

Rule followed throughout: *verify, then claim*. Every statement is in one of three lists: **verified by tests that
ran**, **verified in a real `larp.exe` run**, or **still to confirm**. Unknowns are written as `unknown`.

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
    ├── coop-proto/    protocol v1 (no unsafe): messages (incl. layered Appearance), Protagonist, BLAKE3 seal, replay window, adaptive interpolation, bot
    ├── coop-ipc/      6528-byte shared file (v3), two seqlock regions, mmap (Linux) / CreateFileW+MapViewOfFile (Windows)
    ├── coop-bridge/   binary: host | join | bot | inspect (+ hidden qa-track)
    └── larp-coop-dll/ cdylib larp_coop.dll: pure logic (tested on Linux) + win/ (cfg(windows))
```

Flow: `larp.exe` (no network) ⇄ `larp_coop.dll` ⇄ **shared file** ⇄ `coop-bridge` ⇄ sealed UDP ⇄ the other player's
`coop-bridge`.

### 2.1 coop-proto
- `Protagonist { Any = 0, Primary = 1, Secondary = 2 }`; `parse` accepts `primary`/`p1`/`a`/`1`,
  `secondary`/`p2`/`b`/`2`, `auto`/`any`/`0`. `assign_role`: a free request is granted; `auto` or a clash with the
  host gets the complement; with both taken (a third player) the request stands.
- Messages: `Hello`, `Welcome`, `State`, `World`, `Ping`/`Pong`, `Roster`, `Leave`, `Refuse`, `Appearance` (layered clothing items + palette swatches, capped at 64 items: 527 bytes of body, one datagram); strict decoding.
- Seal: 12-byte clear header, body XORed with a BLAKE3 XOF keyed stream, 16-byte BLAKE3 tag compared in constant
  time; replay window of 64 per `(sender, run)`.
- Interpolation: 32 samples per remote, skew from the least-delayed packet, lerp + short-way angles, coasting ≤ 250 ms,
  snap > 25 m, stale after 3.5 s. **Adaptive delay** (default): lateness against the 10th percentile of the last
  2.5 s of transit times, target `2.5·p90 + 110 ms`, clamped 100–260 ms, slewing +30/−10 ms/s, starting at 160 ms.
  (A strict minimum as baseline let one reordered packet inflate the delay to 260 ms — seen in a chaos run.)
- Bot: deterministic by Unix time; on foot (walk 5 s, run 4 s, still 2 s) or `vehicle_demo` (walk 2 s, run 2 s,
  drive 4 s, driver's seat); `Follow` re-centres the orbit on a wandering player (> 25 m, 4 m/s).

### 2.2 coop-ipc (version 3, 6528 bytes, offsets pinned by `const` asserts)
`Header` (64 B: `"LARPCOOP"`, version 3, size) · `Region<GameToBridge>` at 64 (written by the DLL only) ·
`Region<BridgeToGame>` at 960 (written by the bridge only). Seqlock: CAS even→odd, `fence(Release)`, word copies with
relaxed `AtomicU64`, even store with `Release`; readers retry 64 times and never block; a writer that finds an odd
sequence left by a dead writer takes it over. Flags: `SPAWN_ENABLED` 1, `CLOCK_SYNC` 2, `BESIDE_HOST` 4,
`MAP_BLIPS` 8, `DEDUP_SECONDARY` 16. Version 2 appended `AppearanceSnapshot` to `GameToBridge` and each `RemoteSlot`;
version 3 makes it 528 B (up to 64 `(item, palette)` pairs + FNV-1a digest), same offsets, larger tails. Whichever
side opens a file with another version's header lays it out anew (version 3, 6528 bytes); a side of the old version
that is still running does not notice and keeps its old layout, so **restart the bridges after updating the DLL**
(and the reverse).

### 2.3 coop-bridge
`host` (default role primary, name Player1), `join` (secondary, Player2), `bot` (secondary, CoopBot). Spawn, map
blips and companion dedup are on by default; a joining game also gets clock sync and beside-host; each has a `--no-*`
switch. Local state at 20 Hz, ping/roster/world at 1 Hz, `LOST_MS` 8 s with `Hello` every 500 ms, remotes written to
the shared file at 50 Hz, `--status-json` every 500 ms.

### 2.4 larp-coop-dll
- Pure modules (Linux tests): `native` (71 command ids/offsets + PE exception-directory scans for secondary ped, visibility, waypoint, and `CHANGE_PLAYER_PED`), `layout` (25 engine
  sites incl. layered MetaPed outfit helpers `ModelSex`/`ItemHandle`/`ItemHandlePalette`/`LayerPriority`, records, vehicle pool checks), `title` (PE64 parsing, `title_by`, signatures), `walk` (walking plan, model
  choice, death transitions), `vehicle` (`Car` state machine over a `CarWorld` trait, `steer`, seats, `plan_drive` share/adopt/range, `LeaveTimer`,
  `SeatCheck`/`seat_fix`), `outfit` (`OutfitSync`: lacking items within the 24-layer cap, batches, read-back), `protagonist` (`SecondaryDedup`, `LocalRoleSwitch`, known models, outfit probe, appearance hash), `map` (blip styles, keeper script), `beside`, `tune`.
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

## 5. Latest verification (2026-12-06, after the 2-window run 3 fixes, with the final code)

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

## 9. Reproduce
```
cargo test
MSVC_SYSROOT=/path/to/msvc ./build-all.sh
MSVC_SYSROOT=/path/to/msvc ./package-all.sh
CHAOS_PY=/path/to/coop-anything/tools/chaos/chaos.py ./test-chaos.sh   # default: ../coop-anything/tools/chaos/chaos.py
MSVC_SYSROOT=/path/to/msvc ./test-wine.sh                              # optional, needs Wine
```
