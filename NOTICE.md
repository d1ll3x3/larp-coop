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

## Game content

This repository contains no game files, copyrighted game code or assets. The runtime identifiers it checks
(the build's BLAKE3 hash, PE time stamp and image size, script command ids, model keys and code offsets) are
facts about the build, used only to recognise it and to refuse to run on anything else.
