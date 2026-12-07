larp-coop - two-player co-op on top of larp (Windows package)
=============================================================

A co-op mod for larp, a compatibility layer that runs an Xbox Series title
natively from user-supplied files. This package contains no game files,
copyrighted code or assets: you must provide your own copy of the title.
Not affiliated with or endorsed by the title's developer or publisher.

NOTE: experimental. The pieces are covered by automated tests (simulated
130 ms RTT links, Wine), and a first ~8 minute run inside larp.exe (Linux,
Proton, AMD) worked with a bot. Vehicles, joining a real host over the
internet and Windows itself have not been tried in the game yet. If anything
goes wrong, delete the DLL (see "Uninstall") and the game is exactly as before.


1. WHAT YOU NEED
----------------
- The title binary, build 1.0.2.1, running with larp (the build larp accepts:
  BLAKE3 b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93).
  With any other build the DLL changes nothing; it only says so in its log.
- 64-bit Windows 10/11. Any GPU (NVIDIA included).
- Recommended: Tailscale (https://tailscale.com), free, to connect without
  opening ports.


2. INSTALL (2 STEPS)
--------------------
Easiest way: double-click  coop-launcher.exe  (desktop GUI), pick your larp
folder, and click "Install Mod DLL".

Manual install:
1) Copy mods\larp_coop.dll into larp's mods\ folder
   (the "mods" folder next to larp.exe; create it if it does not exist).
2) Make sure the environment variable LARP_NO_MODS=1 is NOT set
   (with it, larp loads no mods at all).

The rest of the package (coop-launcher.exe, coop-bridge.exe and the .bat
files) can stay in any folder, for example where you extracted this zip.

Checking the files (optional), in a console:
   certutil -hashfile mods\larp_coop.dll SHA256
   certutil -hashfile coop-bridge.exe SHA256
   certutil -hashfile coop-launcher.exe SHA256
and compare with SHA256SUMS.txt.


3. HOW TO PLAY
--------------
One player hosts (primary protagonist), the other joins (secondary protagonist).

Recommended (GUI): double-click  coop-launcher.exe
- Pick Host, Join, or Test Bot; set Player Name and Session Secret (Host can
  copy the Tailscale/LAN IP:27060 with one click); toggle advanced features if
  needed; click Start Bridge (and optionally Launch larp).

CLI fallback (.bat scripts):
Joining:
1) Start the game with larp as usual.
2) Double-click  join-secondary.bat
   - It asks for the host's address and the session secret (the host gives
     you both).
   - Keep that window open while you play.
3) Once connected you should appear next to the host, see them as a person
   in your world with a marker on the map, and your clock and weather follow
   the host's (still to be confirmed in the real game).

Hosting: host-primary.bat (you play the primary protagonist). It shows your
addresses so you can give one to the other player.

Option A - Tailscale (RECOMMENDED, no ports to open):
   Both install Tailscale on the same account/network. The host uses their
   Tailscale IP (100.x.y.z), which host-primary.bat shows. Tailscale usually
   connects over direct UDP; if it cannot, it relays (a bit more latency).

Option B - public IP and port:
   The HOST forwards UDP port 27060 on their router to their PC and, on
   Windows, allows coop-bridge.exe through Windows Defender Firewall (Windows
   asks the first time: click "Allow" for private and public networks).
   The joining player types the host's public IP (the .bat adds :27060).

The session secret encrypts and authenticates all traffic: both use the same
one, and do not share it with anyone else.


4. SOLO TEST (NO SECOND PLAYER)
-------------------------------
Start the game, then double-click  test-bot.bat
Two windows open (HOST and BOT). Within about 10 seconds you should see a bot
walking around you as the other protagonist. Close both windows to stop.

check-status.bat shows what the DLL writes from inside the game ("game") and
what coop-bridge writes ("bridge"): if "game" has a heartbeat that keeps going
up and attach_state Attached, the DLL is working inside the game.


5. HOW IT WORKS (AND WHY IT IS SAFE FOR YOUR PC)
------------------------------------------------
- The game stays 100 % offline. larp_coop.dll opens NO network connection:
  it only reads and writes a shared file (%TEMP%\larp-coop-ipc.bin).
  All networking is done by coop-bridge.exe (UDP, port 27060).
- No GPU hooks at all: no DirectX 12, Vulkan, NVAPI, overlays or ImGui.
  Works with NVIDIA, DLSS, Streamline and Frame Generation, which are not touched.
- The DLL waits until the game's scripts are running before doing anything,
  and if something does not match (another build, another mod hooked in the
  same place) it changes nothing.
- Log: larp-coop.log next to the DLL (in mods\). If something fails, send it
  to the host.


6. PROTAGONISTS
---------------
- Host = primary, joining player = secondary (change with --role primary /
  secondary / auto in the coop-bridge.exe line of the .bat; with auto the
  host picks the free one).
- No doubled protagonist: while the other player plays the other
  protagonist, the DLL temporarily hides the game's companion character if it
  is near you, and puts it back when they leave. If this interferes with a
  mission, add  --no-dedup-secondary  to the coop-bridge.exe line in the .bat.
- You switch character with the game's own character wheel; the DLL follows.


- Shared map waypoints: set a waypoint on your map and the other player sees
  it on theirs as a marker of its own (and you see theirs); clearing it
  removes the marker. Your own waypoint is never changed by the mod.
  --no-map-blips turns this off together with the player markers.
- Weapons, aiming and shots: the other player's stand-in holds their weapon,
  aims where they aim and fires when they fire. Its bullets do no damage:
  damage only ever comes from each player's own game.
- Crouching, climbing and vaulting are copied by the stand-in.
- Going down: while a partner is up, low health puts you down instead of
  killing you. Your partner revives you by kneeling next to you for 3
  seconds (no key to press; the launcher shows the progress). They must
  stay within 3 m and not shoot, or the revive starts over. Nobody comes within 3 minutes, or every partner
  is down too: the game's own death goes ahead. Turn it off with the
  environment variable LARP_COOP_DOWN_STATE=0 (and the weapon mirroring with
  LARP_COOP_COMBAT=0), set before starting the game.
- Missions, cutscenes, combat mirror and shared mission cash:
  * During story missions and cutscenes, automatic role switching and
    companion hiding pause so the story scripts keep control. If the host
    enters a cutscene while you are within 150 m, you wait safely held and
    regroup behind the host once it ends.
  * While fighting near the host, up to 12 nearby combat/mission people are
    mirrored into your world (ambient pedestrians thinned) and your hits are
    forwarded back to the host. Turn off with --no-combat-mirror (bridge) or
    LARP_COOP_COMBAT_MIRROR=0 (game).
  * Positive mission cash payouts on the host are shared with guests through
    the game's own grant transaction (never raw memory writes). Turn off with
    --no-share-cash (bridge) or LARP_COOP_SHARE_CASH=0 (game).
- Street traffic, the police and the sky:
  * Near the host, your streets are emptied and the host's 8 nearest
    vehicles and nearby passers-by are shown instead; get into one of those
    cars and it is yours. Turn off with the launcher's "Sync nearby street
    traffic & crowd", --no-world-traffic (bridge) or
    LARP_COOP_WORLD_TRAFFIC=0 (game).
  * The party shares one wanted level: when one of you gets the police on
    them, the others within 150 m get the same level; lose them all and it
    clears everywhere. Near the host your game makes no police of its own.
  * The clock (within a few game seconds), weather, wind and rain follow the
    host, so the clouds look the same on both screens.
- After updating, close every coop-bridge.exe window and start it again: the
  DLL and coop-bridge.exe of this package speak shared-file version 8 (9344 B)
  and protocol version 4 (both players need this same release).


7. LIVE TUNING (OPTIONAL)
-------------------------
Copy larp-coop-tune.example.txt to  mods\larp-coop-tune.txt  and remove the #
from what you want to change (vehicle smoothness, teleport distance...). It
applies on save, without restarting the game.


8. UNINSTALL
------------
Delete mods\larp_coop.dll (and mods\larp-coop.log, mods\larp-coop-tune.txt
if present). That is all: no file of the game or of larp is modified.


9. KNOWN LIMITATIONS
--------------------
- Each player runs their own game: missions, cutscenes, traffic, pedestrians
  and police are independent. Only the two players (on foot and in vehicles,
  also as passenger), the clock and the weather are shared.
- No damage between players, no shared items. Name tags are published for an
  external overlay, which is not included yet.
- With high latency the other player is shown 0.10-0.26 s "in the past"
  (that is what makes them look smooth).
- Parts of this are still to be confirmed in the real game: if something
  looks wrong, send larp-coop.log and the output of check-status.bat.
