# Notices

larp-coop is distributed under the GNU General Public License v3.0 or later (see `LICENSE`).

## Third-party material

- Parts of the game-side code (the script-thread ride, the person and vehicle recipes, the weapon and cash
  inventory transactions, the stand-in movement logic) are adapted from earlier community co-op and trainer projects for the same build, published under
  GPL-3.0-or-later. They are distributed here under the same license.
- The stand-in movement refinements (one stand-still order then idle animations, turning on the spot, the stuck
  watch), the stance tracking of jumps and level checks (`crates/larp-coop-dll/src/stance.rs`), the vehicle steering
  (capped glide, gravity on the ground, eased rotation), the interpolation boundary rule, the shared map waypoint
  synchronization, the combat mirroring (weapons, aiming, zero-damage gunfire), crouch/climb mirroring, the down
  state with revives, the name-tag projection (`combat.rs`, `down.rs`, `stance.rs`), and the mission/cutscene hold,
  lightweight combat mirror with hit forwarding, and shared mission cash patterns (`mission.rs`, `mirror.rs`,
  `economy.rs`) follow patterns of earlier community co-op implementations for another open-world title, published
  under GPL-3.0-or-later. The Rust code here is this project's own port of those patterns, distributed under the
  same license.
- The Phase 2/3 replication model of `2.0.0-alpha.2` (one owner per shared entity, impacts sent to the owner and
  applied with the title's own damage event, the clone's health buffer and impact hold, the ragdoll flag, a stop
  for someone in a proxy vehicle's lane, heading-only rotation on the ground with a full rotation past 15 degrees,
  the paused clock set to the server's every second) and the argument layouts of `APPLY_DAMAGE_TO_PED`,
  `PAUSE_CLOCK` and `NETWORK_RESURRECT_LOCAL_PLAYER` follow the `sixm` mod for `larp`, published under
  GPL-3.0-or-later. The Rust code here is this project's own port; it does not depend on that project's crates.
- The read-only pending-vehicle creation table guard and script reference pool health check (`crates/larp-coop-dll/src/layout.rs`,
  `crates/larp-coop-dll/src/win/rt.rs`) follow engine-table findings documented by the `ReVIved-MP` and `vimp` projects for build 1.0.2.1,
  published under GPL-3.0-or-later, independently verified against build 1.0.2.1.
- The script command names, ids and argument layouts in `crates/larp-coop-dll/src/native.rs` come from a
  community-maintained native database for build 1.0.2.1, published under CC BY 4.0.
- `test-chaos.sh` drives an external, MIT-licensed network chaos relay (`coop-anything/tools/chaos`); it is not
  included in this repository.

## Traffic research

For RC5 we compared vehicle correction, idle handling and observer playback with
[NextGenM](https://github.com/skbenni/NextGenM/blob/87ab6015f14fb73c6ebf40302058f7c903dc361d/client/core/src/ngm_drive.c)
and [AmericasM](https://github.com/Vonsek/AmericasM/blob/793811085cd87ee4c9c7c26bcb71034d838db4eb/crates/americasm-client-asi/src/world_sync.rs#L15963-L15980).
These references informed the review. The traffic changes were implemented independently.

## Project credits

Thank you to the developers who shared their implementations, research and testing tools. Historical names appear without links where a public repository is unavailable.

### Foundations and tools

| Project | Contribution |
| --- | --- |
| `gamingwithhomie/larp` | Runtime and compatibility layer. |
| `TrademarkPoIicy/GTA-6-Co-op` | Early co-op implementation for the same build, including script integration, player avatars and vehicles. Its upstream history credits `lobomfz/VIctory-xmem` and `Marvisak/VIctory`. |
| `title-game-trainer` | Script integration, runtime checks and identification of the second character. |
| [BigCheeseThe3st/rdr2-coop](https://github.com/BigCheeseThe3st/rdr2-coop) | Patterns ported to Rust for movement, interpolation, revives, waypoints and mission transitions. |
| [cranebeaker/coop-anything](https://github.com/cranebeaker/coop-anything) | External network testing relay and test scenarios. |

### Multiplayer design in v2

The [v2 release notices](https://github.com/d1ll3x3/larp-coop/blob/v2.0.0-beta.4.2/NOTICE.md) detail the replication patterns and engine checks used in that release.

| Project | Work we drew on |
| --- | --- |
| [traidy2222/FasterMP](https://github.com/traidy2222/FasterMP) (formerly SixM) | Single ownership of shared entities, vehicle replication, damage events, traffic and clock synchronization. |
| [ReVIvedMP/ReVIved-MP](https://github.com/ReVIvedMP/ReVIved-MP) | Engine pool checks, ownership transfers, police behavior and diagnostics. |
| [VI-MP/VI-MP](https://github.com/VI-MP/VI-MP) | Engine limits, vehicle state, interpolation and synchronization metrics. |

For native command layouts, we also consulted [RAGEngineer/GTAVI-Native-Database](https://github.com/RAGEngineer/GTAVI-Native-Database) through SixM. Separately, [VI-MP’s data credits](https://github.com/VI-MP/VI-MP/blob/d1aa1e666ecfe6b06a3894418bf9e6db90375209/THIRD_PARTY.md) identify `modpapi/scripthook-vi` as an upstream source of NativeDB data under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).

### Comparative research

We reviewed these projects to compare approaches. Inclusion here does not imply that we shipped their code or implemented every feature.

| Repository | Topic studied |
| --- | --- |
| [citizenfx/fivem](https://github.com/citizenfx/fivem) | OneSync architecture and entity ownership |
| [TideOPL/GotTwoApples](https://github.com/TideOPL/GotTwoApples) | Vehicle customization, radio and turn signals |
| [TRYINGTHINGSYO/ViceLink-Optimized](https://github.com/TRYINGTHINGSYO/ViceLink-Optimized) | Traffic and network update priorities |
| [senchsus/SenchMP](https://github.com/senchsus/SenchMP) | Mission coordination and recovery |
| [ACDevkit/Kerosene](https://github.com/ACDevkit/Kerosene) | Outfits and vehicle variants |
| [0x000NULL/vicehook](https://github.com/0x000NULL/vicehook) | Runtime and native interfaces |
| [Lechefdev/chiev-vi](https://github.com/Lechefdev/chiev-vi) | Scripting |
| [Vice-City-Multiplayer/VIMP](https://github.com/Vice-City-Multiplayer/VIMP) | Server packaging and deployment |
| [elaaabozak/VI-MP](https://github.com/elaaabozak/VI-MP) | Server administration |

Rust dependencies are listed in the [main branch lockfile](Cargo.lock) and the [v2 beta lockfile](https://github.com/d1ll3x3/larp-coop/blob/v2.0.0-beta.4.2/Cargo.lock).

## Game content

This repository contains no game files, copyrighted game code or assets. The runtime identifiers it checks
(the build's BLAKE3 hash, PE time stamp and image size, script command ids, model keys and code offsets) are
facts about the build, used only to recognise it and to refuse to run on anything else.
