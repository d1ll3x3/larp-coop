# larp-coop — Linux package (Proton + `unshare -rnm`)

> A co-op mod for [larp](https://github.com/gamingwithhomie/larp), a compatibility layer that runs an Xbox Series
> title natively from user-supplied files. This package contains no game files, copyrighted code, or assets. You
> must provide your own copy of the title. Not affiliated with or endorsed by the title's developer or publisher.

> **Experimental.** Covered by automated tests (simulated 130 ms RTT links, Wine) and one ~8 minute run inside
> `larp.exe` (Linux, Proton, AMD) with a bot. Vehicles, joining a real host over the internet and Windows have not
> been tried in the game yet. Uninstall = delete `mods/larp_coop.dll`.

Supported build: the target title binary, **build 1.0.2.1** as `larp` accepts it (BLAKE3
`b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`). With another build the DLL changes nothing.

## Contents
| File | Purpose |
|---|---|
| `mods/larp_coop.dll` | The mod. **Byte-for-byte identical** to the one in the Windows package (see `SHA256SUMS.txt`). |
| `coop-launcher` | Desktop GUI launcher (Wayland/X11): install/verify mod DLL, Host/Join/Test Bot, feature toggles, live status & logs. |
| `coop-bridge` | The network bridge (ELF x86-64). |
| `host-primary.sh [secret]` | Host (you play the primary protagonist). Shows your Tailscale / LAN address. |
| `join-secondary.sh [host[:port]] [secret]` | Join a host (you play the secondary protagonist). |
| `test-bot.sh` | Solo test: a local host plus a bot that orbits you. |
| `check-status.sh [--once] [--json]` | What the DLL (`game`) and the bridge (`bridge`) write into the shared file. |
| `common.sh` | Shared helpers of the scripts (shared file, addresses, child-process cleanup with `trap`). |
| `larp-coop-tune.example.txt` | Template of the live-tuning file. |

## Install
Easiest way: run `./coop-launcher`, pick your `larp` folder, click **Install Mod DLL**, then click **Start Bridge**.

Manual / CLI way:
1. Copy `mods/larp_coop.dll` to `<larp folder>/mods/`.
2. Start the game with larp as usual (without `LARP_NO_MODS=1`).
3. In another terminal: `./host-primary.sh`, `./join-secondary.sh` or `./test-bot.sh`.

## `unshare -rnm`, Proton and the shared file
`larp.exe` runs without a network (`unshare -rnm`), so the DLL **never opens a socket**: it reads and writes a
memory-mapped file, and `coop-bridge` (outside the namespace, with network) does the UDP.

- By default the DLL (under Proton) uses `Z:\tmp\larp-coop-ipc.bin` and `coop-bridge` uses `/tmp/larp-coop-ipc.bin`:
  **the same file** if the game sees the system's `/tmp`. `unshare -m` copies the mount table, so it normally does.
- If your launcher mounts a private `/tmp` (or you use a container), set **the same path on both sides** with
  `LARP_COOP_IPC`, in a folder on your disk. This is how the first live run was done:

  ```sh
  # game side (passed to Proton/Wine; the Windows path Proton sees):
  LARP_COOP_IPC='Z:\path\to\larp\larp-coop-ipc.bin'   <your larp command>
  # bridge side (the Linux path of the same file):
  LARP_COOP_IPC=/path/to/larp/larp-coop-ipc.bin ./host-primary.sh
  ```
- Check: with the game running, `./check-status.sh --once` must show `game: pid … hb …` with a rising heartbeat and
  `attach_state Attached`. If `game` is all zeros, the two sides do not see the same file.

## Networking
- **Tailscale (recommended)**: both on the same Tailscale network; the joining player uses the host's `100.x.y.z`
  address (`host-primary.sh` shows it when `tailscale` is installed). No ports to open.
- **Public IP**: the host forwards **UDP 27060** on their router to their PC (and opens it in their firewall if they
  run one, e.g. `sudo ufw allow 27060/udp` — do that yourself, these scripts never use `sudo`).
- The session secret encrypts and authenticates every packet (BLAKE3); use the same secret on both sides.

## Useful variables
| Variable | Effect |
|---|---|
| `LARP_COOP_IPC` | Path of the shared file (see above). |
| `LARP_COOP_NAME` | Display name (default Player1 / Player2). |
| `LARP_COOP_SECRET` | Default secret of `host-primary.sh`. |
| `LARP_COOP_LOG` | (game side) where the DLL writes its log; default `mods/larp-coop.log`. |
| `LARP_COOP_SPAWN=0` | (game side) telemetry only: no stand-ins are made. |
| `LARP_COOP_DEDUP_SECONDARY=0` | (game side) never hide the companion protagonist. |
| `LARP_COOP_COMBAT=0` | (game side) never mirror the other player's weapon, aim or shots. |
| `LARP_COOP_DOWN_STATE=0` | (game side) never go down instead of dying, never revive. |
| `LARP_COOP_COMBAT_MIRROR=0` | (game side) never mirror combat/mission people between host and guest. |
| `LARP_COOP_SHARE_CASH=0` | (game side) never share or accept mission cash payouts. |
| `LARP_COOP_WORLD_TRAFFIC=0` | (game side) never share or mirror street traffic and passers-by, never empty the local streets. |

`coop-bridge` options (append them to the script's command line): `--no-spawn`, `--no-map-blips`,
`--no-dedup-secondary`, `--no-beside`, `--no-clock-sync`, `--no-combat-mirror`, `--no-share-cash`, `--no-world-traffic`,
`--interp-delay-ms N`, `--status-json FILE`.
`./coop-bridge --help` and `./coop-bridge host --help` list them all.

## Shared map waypoints
Set a waypoint on your map and the other player sees it on theirs as a marker of its own (and you see theirs);
clearing it removes the marker. Your own waypoint is never changed by the mod. Turned off with `--no-map-blips`.

## Combat, stance, missions and shared cash
The other player's stand-in holds their weapon, aims where they aim and fires when they fire; its bullets do no
damage (no friendly fire). Crouching, climbing and vaulting are copied. While a partner is up, low health puts you
down instead of killing you; a partner kneeling next to you for 3 s revives you (no key; the launcher shows "Being
revived... 40%"; they must stay within 3 m and not shoot). Nobody within 3 minutes,
or every partner down too: the game's own death goes ahead.

During story missions and cutscenes, role switching and companion hiding yield to the game's scripts; a nearby guest
waits safely held during the host's cutscene and regroups behind the host afterwards. While fighting near the host,
up to 12 nearby combat/mission people are mirrored to guests (ambient pedestrians thinned) with guest hits forwarded
to the host. Positive host mission cash payouts are shared via official grant transactions (opt-out:
`--no-combat-mirror`, `--no-share-cash`).

Near the host, your streets are emptied and the host's 8 nearest vehicles and nearby passers-by are shown instead
(opt-out: `--no-world-traffic`, `LARP_COOP_WORLD_TRAFFIC=0`, or the launcher's "Sync nearby street traffic & crowd").
Get into one of those cars and it is yours. The party shares one wanted level: when one of you gets the police on
them, the others near (150 m) get the same level; lose them all and it clears everywhere. Near the host your game
makes no police of its own (the host's are the party's). The clock (within a few game seconds), weather, wind and rain
follow the host so the clouds look the same.

The DLL and `coop-bridge` of this package speak shared-file version 8 (9344 B) and protocol version 4: both players
need this same release, and after updating, close every running `coop-bridge` and start it again.

## Live tuning
Copy `larp-coop-tune.example.txt` to `<larp>/mods/larp-coop-tune.txt` and uncomment what you want: it is re-read on
save (`car_pull`, `car_warp_m`, `warp_m`, `lead_s`…).

## Uninstall
Delete `mods/larp_coop.dll` (and `mods/larp-coop.log`, `mods/larp-coop-tune.txt`). Nothing of the game is modified.

## Known limitations
Missions, cutscenes, traffic, pedestrians and police are independent in each game; the two players (on foot,
driving, as passenger), the clock, the weather and the map waypoints are shared. No damage between players. Parts are still to be
confirmed in the real game (see `NOTES.md` in the source repository).
