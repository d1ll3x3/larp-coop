# larp-coop

> A co-op mod for [larp](https://github.com/gamingwithhomie/larp), a compatibility layer that runs an Xbox Series
> title natively from user-supplied files. This repository contains no game files, copyrighted code, or assets. You
> must provide your own copy of the title. Not affiliated with or endorsed by the title's developer or publisher.

Two-player co-op for the title's story mode, for **build 1.0.2.1** of the target title binary as mapped by `larp`
(BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`), between **Linux (Proton,
`unshare -rnm`)** and **native Windows**, tuned for transatlantic links (~130 ms RTT). One player plays the
*primary* protagonist (the host by default), the other the *secondary* one.

> **Honest status:** everything is covered by automated tests (unit tests, real UDP under simulated network chaos,
> Wine), and a **first ~8 minute run inside `larp.exe` (Linux, Proton, AMD)** with a bot worked. Vehicles, joining a
> host over the internet, appearing beside the host, Windows and a real long-distance session have not been tried in
> the game yet. The table below separates the three; `NOTES.md` has the details, commands and outputs.

## Architecture

```
 PC 1 (Linux/Proton or Windows)                                   PC 2
 ┌──────────────── larp.exe (no network) ────────────┐
 │ target title, build 1.0.2.1                        │
 │   └─ mods/larp_coop.dll ── script thread ─────┐    │
 └───────────────────────────────────────────────┼────┘
                      shared file coop-ipc (mmap / MapViewOfFile, seqlock, 1792 B)
                                                  │
                                          coop-bridge ◀── UDP 27060, BLAKE3-sealed ──▶ coop-bridge ── ... ── larp_coop.dll
```

- **`larp_coop.dll`** (`crates/larp-coop-dll`): loaded by `larp` from `mods/`. `DllMain` only starts a thread; it
  waits for the title's image (checking the build by its bytes) and for its scripts to run, then rides two script
  commands to do its work on the title's script thread. **It never opens a socket and never touches the GPU** (no
  DX12/Vulkan/NVAPI/overlays): the very same DLL, byte for byte, for Proton and for Windows. Its imports are only
  `kernel32`, `ntdll` and `api-ms-win-core-synch`. It reads the local player and shows the remote players as
  stand-ins (on foot, driving, as passengers), with map blips, appearing beside the host, shared clock/weather, and
  it hides the companion protagonist while a remote player plays them so no protagonist appears twice.
- **`coop-ipc`**: a memory-mapped file with two lock-free seqlock regions; layout pinned by `const` asserts,
  identical in ELF and PE. Path: `LARP_COOP_IPC`, else `/tmp/larp-coop-ipc.bin` ≡ `Z:\tmp\larp-coop-ipc.bin` under
  Proton, else `%TEMP%\larp-coop-ipc.bin`.
- **`coop-bridge`** (`crates/coop-bridge`): `host`, `join`, `bot`, `inspect`. UDP with BLAKE3 encryption and MAC, a
  replay window, interpolation with an adaptive playback delay (100–260 ms), automatic reconnection after outages > 8 s.
- **`coop-proto`**: messages, sealing, interpolation and the test bot (deterministic by wall clock).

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

- **Windows** (`larp-coop-windows-x86_64.zip`): `mods/larp_coop.dll`, `coop-bridge.exe`, `host-primary.bat`,
  `join-secondary.bat`, `test-bot.bat`, `check-status.bat`, `larp-coop-tune.example.txt`, `SHA256SUMS.txt`, `README.txt`.
- **Linux** (`larp-coop-linux-x86_64.tar.gz`, folder `larp-coop-linux-x86_64/`): the same `mods/larp_coop.dll`,
  `coop-bridge`, `host-primary.sh`, `join-secondary.sh`, `test-bot.sh`, `check-status.sh`, `common.sh`,
  `larp-coop-tune.example.txt`, `SHA256SUMS.txt`, `README-LINUX.md` (`unshare -rnm` and `LARP_COOP_IPC`).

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
| Stand-ins | Pure logic (walking, model choice) | **The secondary protagonist visible** as the bot's stand-in (MetaPed dressed with `outfit 0x0` → `PickOutfit`) | Walking quality in detail |
| Protagonists | Model choice, parking/restoring the companion against a pretend world | Real model keys: **primary `0xfbf1dae41545b75d`**, **secondary `0x6b13b6b43f959856`** | The parking-loop fix (below) live; parking a **nearby** companion without breaking missions |
| Map blips | Style hashes, keeper-script choice | `BLIP_STYLE_FRIENDLY` made a valid blip | Seen on the map, removed on close |
| Protocol and network | Encryption/MAC, anti-replay, roles, reconnection; real UDP with chaos and 3 clients | Host + bot on one machine | A real long-distance session over Tailscale/IP (≥ 30 min) |
| Interpolation | Adaptive delay 140–260 ms depending on the link | — | How it feels at ~130 ms RTT |
| Vehicles | Vehicle state end to end; `Car`, `steer`, passenger seats against a pretend world | — | The game making the vehicle; driving and passenger live |
| Beside the host, clock/weather | Pure logic | — | Live (needs a real `join`) |
| Packages | Exact contents, the same DLL by SHA-256, `.bat`/`.sh` run (Wine/bash) | — | Double-click on real Windows (Defender/Firewall) |

A clean exit with code 0 on close was reported by the tester (it is not in `larp-coop.log`).

### Fixed after the live run
- **Parking loop every 20 s**: the game holds the inactive protagonist at `[4000, 4000, 2500]`/`[4000, 4000, 20]`;
  the DLL "parked" it there and the game put it back 250 ms later. Now only a companion within 250 m of the player,
  at a playable height and outside that area, is parked; if the game reclaims it, the pause grows 20 s → 60 s → 180 s.
- **The right stand-in at once**: a remote player without a model (the bot) whose role is secondary appears as the
  secondary protagonist right away (`KnownRole`), instead of a clone of the primary first.
- **Outfit diagnosis** in the log (`named`, `layered (kind=3)`, `no layers`…) and a warning if the assigned role does
  not match the character being played.

## Known limitations

| Limitation | Detail |
|---|---|
| Independent worlds | Missions, cutscenes, traffic, pedestrians and police belong to each game; only the two players, the clock and the weather are shared. |
| No combat between players | No damage or weapons are replicated. |
| One build only | Only 1.0.2.1 under `larp`; with another one the DLL changes nothing and says so in `larp-coop.log`. |
| Hiding the companion | May clash with missions that need it (the game wins: if it moves it back, it is let go). Can be turned off: `--no-dedup-secondary` or `LARP_COOP_DEDUP_SECONDARY=0`. |
| Character switching | Done by the game (its character wheel); the DLL never forces a switch. |
| Visual delay | The other player is shown 0.10–0.26 s in the past (which is what keeps them smooth). |
| Partly tested live | See the "Still to confirm" column and `NOTES.md`. |

## License

GPL-3.0-or-later (`LICENSE`). Third-party material is listed in `NOTICE.md`.
