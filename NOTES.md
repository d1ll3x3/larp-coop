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
    ├── coop-proto/    protocol v1 (no unsafe): messages, Protagonist, BLAKE3 seal, replay window, adaptive interpolation, bot
    ├── coop-ipc/      1792-byte shared file, two seqlock regions, mmap (Linux) / CreateFileW+MapViewOfFile (Windows)
    ├── coop-bridge/   binary: host | join | bot | inspect (+ hidden qa-track)
    └── larp-coop-dll/ cdylib larp_coop.dll: pure logic (tested on Linux) + win/ (cfg(windows))
```

Flow: `larp.exe` (no network) ⇄ `larp_coop.dll` ⇄ **shared file** ⇄ `coop-bridge` ⇄ sealed UDP ⇄ the other player's
`coop-bridge`.

### 2.1 coop-proto
- `Protagonist { Any = 0, Primary = 1, Secondary = 2 }`; `parse` accepts `primary`/`p1`/`a`/`1`,
  `secondary`/`p2`/`b`/`2`, `auto`/`any`/`0`. `assign_role`: a free request is granted; `auto` or a clash with the
  host gets the complement; with both taken (a third player) the request stands.
- Messages: `Hello`, `Welcome`, `State`, `World`, `Ping`/`Pong`, `Roster`, `Leave`, `Refuse`; strict decoding.
- Seal: 12-byte clear header, body XORed with a BLAKE3 XOF keyed stream, 16-byte BLAKE3 tag compared in constant
  time; replay window of 64 per `(sender, run)`.
- Interpolation: 32 samples per remote, skew from the least-delayed packet, lerp + short-way angles, coasting ≤ 250 ms,
  snap > 25 m, stale after 3.5 s. **Adaptive delay** (default): lateness against the 10th percentile of the last
  2.5 s of transit times, target `2.5·p90 + 110 ms`, clamped 100–260 ms, slewing +30/−10 ms/s, starting at 160 ms.
  (A strict minimum as baseline let one reordered packet inflate the delay to 260 ms — seen in a chaos run.)
- Bot: deterministic by Unix time; on foot (walk 5 s, run 4 s, still 2 s) or `vehicle_demo` (walk 2 s, run 2 s,
  drive 4 s, driver's seat); `Follow` re-centres the orbit on a wandering player (> 25 m, 4 m/s).

### 2.2 coop-ipc (version 1, 1792 bytes, offsets pinned by `const` asserts)
`Header` (64 B: `"LARPCOOP"`, version, size) · `Region<GameToBridge>` at 64 (written by the DLL only) ·
`Region<BridgeToGame>` at 448 (written by the bridge only). Seqlock: CAS even→odd, `fence(Release)`, word copies with
relaxed `AtomicU64`, even store with `Release`; readers retry 64 times and never block; a writer that finds an odd
sequence left by a dead writer takes it over. Flags: `SPAWN_ENABLED` 1, `CLOCK_SYNC` 2, `BESIDE_HOST` 4,
`MAP_BLIPS` 8, `DEDUP_SECONDARY` 16. Later fields (`secondary_parked`, `active_vehicles`, `blips_active`,
`role_warning`, `interp_delay_ms`) reuse padding, so the layout and version never changed.

### 2.3 coop-bridge
`host` (default role primary, name Player1), `join` (secondary, Player2), `bot` (secondary, CoopBot). Spawn, map
blips and companion dedup are on by default; a joining game also gets clock sync and beside-host; each has a `--no-*`
switch. Local state at 20 Hz, ping/roster/world at 1 Hz, `LOST_MS` 8 s with `Hello` every 500 ms, remotes written to
the shared file at 50 Hz, `--status-json` every 500 ms.

### 2.4 larp-coop-dll
- Pure modules (Linux tests): `native` (71 command ids/offsets, `is_handler`, `find_handler`), `layout` (21 engine
  sites, records, vehicle pool checks), `title` (PE64 parsing, `title_by`, signatures), `walk` (walking plan, model
  choice), `vehicle` (`Car` state machine over a `CarWorld` trait, `steer`, seats), `protagonist` (`SecondaryDedup`
  over a `PedWorld` trait, known models, outfit probe), `map` (blip styles, keeper script), `beside`, `tune`.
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

## 5. Latest verification (2026-12-06, with the final code)

| Gate | Result |
|---|---|
| `cargo test --offline --locked` | **97 tests, 0 failures** (bridge 6, ipc 5 + 8, proto 30, dll 48) |
| `cargo clippy --all-targets`, Linux and `x86_64-pc-windows-msvc` | 0 warnings |
| `MSVC_SYSROOT=… ./build-all.sh` | `BUILD: OK`; strings check: no local paths |
| `MSVC_SYSROOT=… ./package-all.sh` | `PACKAGE: OK`, 40/40 checks |
| `./test-chaos.sh` | `RESULT: PASS`, 6/6 phases |
| `MSVC_SYSROOT=… ./test-wine.sh` | `WINE: PASS` (dll 52 + 1 under Wine; Linux↔Wine file; `join-secondary.bat` and `host-primary.bat` really run) |

Chaos phases (host's view; BotTest on foot, CarBot walking and driving at 8 m/s; 3 clients through the relay):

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
f0ea440aea2d6bbe14a9adfbe620a5634d6684e65305343540aa760844a58d9f  dist/larp-coop-windows-x86_64.zip
9c8e1bdfabf21a365107bad4d4a626dcfd4aca3916244f9ccd5de7fcbc91f4f6  dist/larp-coop-linux-x86_64.tar.gz
965bf7a9f49bfdacc8a79b2b532607b4603fdd7950587096debd3372ac8f21ba  dist/shared/larp_coop.dll  (= mods/larp_coop.dll in both packages)
80aa5cf9b9150355469fecc52e94f50b64751f869e0cd6447b23aafd1374b865  dist/windows/coop-bridge.exe
78e0df533fc1fdbabdf9b04af72098042be224829b345382fae4562c3c054134  dist/linux/coop-bridge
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

## 7. Still to confirm in `larp.exe`
1. The parking fix live: with the companion in the holding area, no `parked` line; with it nearby, parked and
   restored without breaking a mission (switch off with `--no-dedup-secondary` / `LARP_COOP_DEDUP_SECONDARY=0`).
2. The outfit diagnosis lines for both protagonists.
3. Vehicles live (`--vehicle-demo` after the player has been in a vehicle), beside-host and clock/weather (need a `join`).
4. Windows, and a real long-distance session (≥ 30 min) over Tailscale or a forwarded UDP port.
5. Double-clicking the `.bat` files on real Windows (SmartScreen with an unsigned `.exe`, firewall prompt, Tailscale
   address shown).
6. The default shared-file path (`/tmp` ≡ `Z:\tmp`) inside `unshare -rnm` without setting `LARP_COOP_IPC`.

## 8. Reproduce
```
cargo test
MSVC_SYSROOT=/path/to/msvc ./build-all.sh
MSVC_SYSROOT=/path/to/msvc ./package-all.sh
CHAOS_PY=/path/to/coop-anything/tools/chaos/chaos.py ./test-chaos.sh   # default: ../coop-anything/tools/chaos/chaos.py
MSVC_SYSROOT=/path/to/msvc ./test-wine.sh                              # optional, needs Wine
```
