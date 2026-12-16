larp-coop v2.0.0-beta.1 (Windows x86_64)
========================================

Independent, open-source (GPL-3.0-or-later) Client-Server co-op mod for build 1.0.2.1
(title binary BLAKE3: b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93).
Not affiliated with or endorsed by any game publisher or rights holder.

What is included
----------------
- coop-launcher.exe   Desktop GUI (Host Server + Play, Connect to Server, Dedicated Server,
                      1-click DLL install, live telemetry bar, Export Logs, Check Updates).
- coop-server.exe     Authoritative dedicated co-op server (UDP, BLAKE3-sealed dual-channel).
- coop-client.exe     Symmetric co-op client bridge (IPC v25 SPSC queues, protocol v26 <-> coop-server).
- mods\larp_coop.dll  Offline game-side mod DLL with VEH Crash Guard (larp-coop-crash.log):
                      player sync (roles, outfits, blips, waypoints, held server clock/weather),
                      shared vehicles with network ownership, combat impacts, revive, shared
                      wanted level, OneSync open-world cell sync and co-op activities HUD.
- host-primary.bat    CLI shortcut: starts local coop-server.exe + coop-client.exe.
- join-secondary.bat  CLI shortcut: connects coop-client.exe to a server.
- run-server.bat      CLI shortcut: runs a dedicated headless coop-server.exe.
- check-status.bat    Inspects the live IPC v25 shared file (LARPC25, 74816 B).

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
larp_coop.dll installs a first-chance Vectored Exception Handler on startup. If the game
ever hits a fatal exception, it writes larp-coop-crash.log next to larp-coop.log with the
exact RVA and the 64 most recent script breadcrumbs. Click "Export Logs" in coop-launcher.exe
to bundle larp-coop.log, larp-coop-crash.log, server.log, client.log, and IPC status into
one sanitized .zip (your session secret is always redacted).

Uninstall
---------
Click "Uninstall Mod" in coop-launcher.exe or delete <larp folder>\mods\larp_coop.dll,
then remove this extracted folder.
