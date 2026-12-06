# Notices

larp-coop is distributed under the GNU General Public License v3.0 or later (see `LICENSE`).

## Third-party material

- Parts of the game-side code (the script-thread ride, the person and vehicle recipes, the stand-in movement
  logic) are adapted from earlier community co-op and trainer projects for the same build, published under
  GPL-3.0-or-later. They are distributed here under the same license.
- The script command names, ids and argument layouts in `crates/larp-coop-dll/src/native.rs` come from a
  community-maintained native database for build 1.0.2.1, published under CC BY 4.0.
- `test-chaos.sh` drives an external, MIT-licensed network chaos relay (`coop-anything/tools/chaos`); it is not
  included in this repository.

## Game content

This repository contains no game files, copyrighted game code or assets. The runtime identifiers it checks
(the build's BLAKE3 hash, PE time stamp and image size, script command ids, model keys and code offsets) are
facts about the build, used only to recognise it and to refuse to run on anything else.
