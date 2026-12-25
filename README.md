<p align="center">
  <img src="docs/brand/banner.webp" width="100%" alt="LARP CO-OP">
</p>

<p align="center">
  <strong>Drive together. Share the chase. Get your crew back on their feet.</strong><br>
  Cross-platform co-op for <strong>larp</strong> on Windows and Linux with Proton.
</p>

<p align="center">
  <img alt="Status: Development Paused" src="https://img.shields.io/badge/status-development%20paused-e53935?style=flat-square&amp;labelColor=102739">
  <a href="https://github.com/d1ll3x3/larp-coop/releases/tag/v2.0.0-beta.4.8"><img alt="Beta 4 RC8" src="https://img.shields.io/badge/beta-4%20RC8-ff694d?style=flat-square&amp;labelColor=102739"></a>
  <img alt="2–4 players" src="https://img.shields.io/badge/players-2%E2%80%934-11deca?style=flat-square&amp;labelColor=102739">
  <img alt="Game build 1.0.2.1" src="https://img.shields.io/badge/build-1.0.2.1-11deca?style=flat-square&amp;labelColor=102739">
  <a href="LICENSE"><img alt="GPL-3.0 or later" src="https://img.shields.io/badge/license-GPL--3.0%2B-11deca?style=flat-square&amp;labelColor=102739"></a>
</p>

<p align="center">
  <a href="README.es.md"><strong>Español</strong></a> ·
  <a href="#first-session">Quick start</a> ·
  <a href="https://github.com/d1ll3x3/larp-coop/releases">Releases</a>
</p>

> [!WARNING]
> **Development paused / project on hold**
>
> Active development of **larp-coop** has been paused. Between engine limitations, synchronization edge cases, and constant technical roadblocks, getting every part of the co-op experience genuinely clean, polished, and reliable has proven far too complex to sustain.
>
> We are stopping work on the project here. The source code, documentation, and existing **Beta 4 RC8** builds remain available as-is for anyone who wants to try them, learn from them, or fork the repository, with no further updates or bug fixes planned.

## Play the beta

> **Beta 4 RC8** · Hybrid traffic, suspension alignment and seat confirmation are enabled by default. Some traffic stutters, wheel clipping and passenger T-poses remain. Update all players and the server together.

Pick a driver, ride shotgun or bring a second car. Nearby players share traffic, police pursuits, weather and time of day. If a teammate goes down, get close to revive them.

| Platform | Download · 2.0.0-beta.4.8 | Open after extracting |
| :--- | :--- | :--- |
| **Windows** · x64 | [Windows ZIP](https://github.com/d1ll3x3/larp-coop/releases/download/v2.0.0-beta.4.8/larp-coop-windows-x86_64.zip) | `coop-launcher.exe` |
| **Linux** · x64 + Proton | [Linux tar.gz](https://github.com/d1ll3x3/larp-coop/releases/download/v2.0.0-beta.4.8/larp-coop-linux-x86_64.tar.gz) | `./coop-launcher` |

[Release notes](https://github.com/d1ll3x3/larp-coop/releases/tag/v2.0.0-beta.4.8) · [SHA-256 checksums](https://github.com/d1ll3x3/larp-coop/releases/download/v2.0.0-beta.4.8/PACKAGES-SHA256SUMS.txt)

> [!IMPORTANT]
> Everyone needs a working **larp** installation, their own game files for **build 1.0.2.1** and the same mod version. Back up your saves before testing. Start with two players in free roam. Extra player slots and story missions are experimental.

## First session

1. **Install the mod.** Close the game, extract the package into its own folder and open the launcher. Select your larp folder and click **Install Mod DLL**.
2. **Choose a host.** One player selects **Host Server + Play** and starts the server and client. Share the server address and session secret privately. The default port is `27060/UDP`.
3. **Join the crew.** Everyone else selects **Connect to Server** and enters the host’s address, port and secret. Use different player names, especially on the same network.
4. **Launch the game.** Use **Launch Game** on each PC. Meet on foot first, then get into the same car. Press **F1** for the co-op menu.

<details>
<summary><strong>Roles, outfits and known issues</strong></summary>

- **Primary** and **Secondary** are the story slots. Other players see the third and fourth players as NPCs. Local NPC swaps are disabled to protect phone and inventory access.
- Save clothing and hair locally with **F1 → LOOK → SAVE LOOK**. Restore the look on the same model.
- Update everyone to protocol 30, including the server. Full mode shares active entities across the server. Engine limits still affect visible traffic. Dense streets, driver changes and stability need live testing.
- Free roam is the best place to start. Mission progression and rewards in a full co-op campaign are still being tested.

</details>

<details>
<summary><strong>Updates and troubleshooting</strong></summary>

Development is paused and no further updates or bug fixes are planned. Keep the server and all players on the same existing release (**Beta 4 RC8**). If you connect but cannot see each other, confirm that the launcher points to the larp installation you actually run and that its DLL is current.

The issue tracker is no longer actively monitored. Existing source code and logs remain available for community reference or forks.

</details>

## Under the hood

The mod runs inside the game and exchanges state with a local Rust client. The client talks to the dedicated server over UDP. The server coordinates player roles and vehicle ownership while the game handles local physics and AI.

| Looking for | Start here |
| :--- | :--- |
| Source for the download above | [Beta.4 RC8 source](https://github.com/d1ll3x3/larp-coop/tree/v2.0.0-beta.4.8) · [Traffic testing](https://github.com/d1ll3x3/larp-coop/blob/v2.0.0-beta.4.8/qa/RC7_PROGRESS.md) |
| v2 development | [main branch](https://github.com/d1ll3x3/larp-coop/tree/main) |
| Original 0.4.0 code | [Architecture, build instructions and test history](LEGACY.md) · [Roadmap](ROADMAP.md) |

## Credits

[Meet the projects behind LARP Co-op](NOTICE.md#project-credits) and see how their work informed movement, traffic, mission support and network testing.

---

<img align="left" src="docs/brand/logo.png" width="58" alt="LARP Co-op emblem">

**Independent community project** · [GPL-3.0-or-later](LICENSE) · [Third-party notices](NOTICE.md)<br>
No game files are included. This project is unaffiliated with the game’s developer and publisher.
