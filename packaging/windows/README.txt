larp-coop v2.0.0-beta.4.5 (RC5) (Windows x86_64)
================================================

Independent, open-source (GPL-3.0-or-later) Client-Server co-op mod for build 1.0.2.1
(title binary BLAKE3: b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93).
Not affiliated with or endorsed by any game publisher or rights holder.

What is included
----------------
- coop-launcher.exe   Desktop GUI (Host Server + Play, Connect to Server, Dedicated Server,
                      1-click DLL install, live telemetry bar, Export Logs, Check Updates).
- coop-server.exe     Authoritative dedicated co-op server (UDP, BLAKE3-sealed dual-channel).
- coop-client.exe     Symmetric co-op client bridge (IPC v28 SPSC queues, protocol v30 <-> coop-server).
- mods\larp_coop.dll  Offline game-side mod DLL with VEH Crash Guard (larp-coop-crash.log)
                      and script-thread hang watchdog (larp-coop-hang.log): player sync (unique
                      Primary/Secondary roles + 3rd/4th Extra remote civilian NPC rendering while
                      preserving native local protagonist Phone/Melee/Wallet and fail-closed
                      local NPC swap crash protection, opt-in local co-op wardrobe F1->LOOK with
                      zero save/cash edits, 23/24 outfit hardening, blips, waypoints, held server
                      clock/weather), 4-layer native animation sync + combat action mode (set
                      LARP_COOP_ANIM_V2=0 for Beta.1 fallback), shared vehicles with single
                      physical owner mechanical health authority, visual-only guest part damage,
                      one-shot explosion guard, stopped car/boat collision alignment without
                      anchoring boats, angular Hermite interpolation, lights/high-beams/turn-
                      signals/horn/burnout/doors/lock sync, interior seat shuffle, boarding door
                      holds, zero-duplicate promotion, combat/drive-by sync, anti-flap downed/
                      hospital revive, shared wanted level, Full shared-zone open-world
                      population sync (640p/768v full-pool beyond-400m census with fast warm
                      coverage ramp, safe adoption release, and bounded physical engine safety;
                      legacy Light/Medium/Heavy/Off profiles preserved), and flicker-free F1
                      co-op menu & activities HUD.
- host-primary.bat    CLI shortcut: starts local coop-server.exe + coop-client.exe.
- join-secondary.bat  CLI shortcut: connects coop-client.exe to a server.
- run-server.bat      CLI shortcut: runs a dedicated headless coop-server.exe.
- check-status.bat    Inspects the live IPC v28 shared file (LARPC28, 309952 B).

Quick start (GUI)
-----------------
1. Extract the whole zip into a folder of its own.
2. Double-click coop-launcher.exe.
3. Point "larp Folder" at your larp directory and click "Install Mod DLL"
   (copies mods\larp_coop.dll into <larp folder>\mods\larp_coop.dll).
4. Make sure mods are enabled when launching larp (LARP_NO_MODS=0).
5. One player chooses "Host Server + Play" (or runs coop-server on a PC/VPS),
   sets a session secret, and shares their Tailscale IP (recommended) or LAN/public IP
   with UDP port 27060. If Windows Firewall prompts, allow coop-server.exe / coop-client.exe.
6. The other player chooses "Connect to Server", enters <ip>:27060 and the same secret,
   then both players launch the game.

Diagnostics & Crash Guard
-------------------------
larp_coop.dll installs a first-chance Vectored Exception Handler on startup and a read-only
script-thread hang watchdog. If the game ever hits a fatal exception, it writes
larp-coop-crash.log next to larp-coop.log with the exact RVA and the 64 most recent script
breadcrumbs; script-thread freezes (>5 s outside loading/pause) are logged separately to
larp-coop-hang.log. Click "Export Logs" in coop-launcher.exe to bundle larp-coop.log,
larp-coop-crash.log, larp-coop-hang.log, server.log, client.log, and IPC status into one
sanitized .zip (your session secret is always redacted).

Uninstall
---------
Click "Uninstall Mod" in coop-launcher.exe or delete <larp folder>\mods\larp_coop.dll,
then remove this extracted folder.
