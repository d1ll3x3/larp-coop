# larp-coop v2.0.0-beta.4.3 (RC3) (Linux x86_64)

Independent, open-source (`GPL-3.0-or-later`) Client–Server co-op mod for build `1.0.2.1`
(title binary BLAKE3: `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`).
Not affiliated with or endorsed by any game publisher or rights holder.

## What is included

- `coop-launcher` — Desktop GUI (`Host Server + Play`, `Connect to Server`, `Dedicated Server Only`, 1-click DLL install, live telemetry bar, `Export Logs`, `Check Updates`, clearly labeled `v2.0.0-beta.4.3 (RC3)`).
- `coop-server` — Dedicated authoritative co-op server (can also run headless on a VPS; enforces unique `Primary`/`Secondary` slots with 3rd/4th `Extra (NPC)` `Any` assignment, single physical owner vehicle health authority, anti-flap revive/hospital handling, and beyond-400 m Full world-population census).
- `coop-client` — Symmetric co-op client bridge (`coop-ipc` v28 / `LARPC28`, `309_952` B, protocol v29 <-> `coop-server`).
- `mods/larp_coop.dll` — Offline game-side mod DLL (exact same PE32+ binary as Windows) with RC3 crash/lifecycle hardening, VEH Crash Guard (`larp-coop-crash.log`) and script-thread hang watchdog (`larp-coop-hang.log`), opt-in local co-op wardrobe (`F1 -> LOOK`, zero save/cash writes), safe 3rd/4th `Extra (NPC)` remote civilian rendering while keeping native local protagonist Phone/Melee/Wallet (local non-protagonist `CHANGE_PLAYER_PED` swaps fail-closed), flicker-free whole-glyph F1 HUD, Full shared-zone world population sync (`640p/768v` full-pool beyond-400 m census with fast warm coverage ramp, safe adoption release, and verified physical engine limits; legacy `Light`/`Medium`/`Heavy`/`Off` profiles preserved), 4-layer native animation sync + combat action mode (`LARP_COOP_ANIM_V2=0` restores exact Beta.1 fallback), player sync, shared vehicles with single physical owner mechanical health authority, visual-only guest part damage, one-shot explosion guard, stopped car/boat collision alignment, angular Hermite interpolation, lights/high-beams/turn-signals/horn/burnout/doors/lock sync, interior seat shuffle, boarding door holds, and atomic promotion, combat/drive-by sync, anti-flap downed/hospital revive, and a shared wanted level (each switchable in the launcher).
- `host-primary.sh`, `join-secondary.sh`, `run-server.sh`, `check-status.sh` — CLI launch & inspection helpers.

## Quick start

1. Extract this archive into its own folder.
2. Run `./coop-launcher` (or use `./host-primary.sh` / `./join-secondary.sh` / `./run-server.sh`).
3. Set your `larp` folder in the launcher and click **Install Mod DLL** (installs `mods/larp_coop.dll`).
4. Ensure `LARP_NO_MODS=0` when starting `larp` (the launcher sets this automatically via **Launch Game**).
5. Connect via Tailscale (recommended) or LAN/VPS on UDP port `27060` using a shared BLAKE3 secret.

## Shared IPC file across Linux & Proton

By default both `coop-client` and `larp_coop.dll` (under Proton/Wine) map `/tmp/larp-coop-v2.ipc` (`Z:\tmp\larp-coop-v2.ipc`). Override with `LARP_COOP_IPC=/path/to/file` if needed.

## Diagnostics & Crash Guard

`larp_coop.dll` arms a Vectored Exception Handler on load (writing `larp-coop-crash.log` alongside `larp-coop.log` on any fatal exception) and a read-only script-thread hang watchdog (writing stalls `> 5 s` outside loading/pause to `larp-coop-hang.log`). Use **Export Logs** in `coop-launcher` to generate a single secret-redacted `.zip` containing `larp-coop.log`, `larp-coop-crash.log`, `larp-coop-hang.log`, `server.log`, `client.log`, and live IPC telemetry.

## Uninstall

Click **Uninstall Mod** in `coop-launcher` or remove `<larp folder>/mods/larp_coop.dll`, then delete the extracted package folder.
