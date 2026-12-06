# larp-coop Gameplay Roadmap

This roadmap documents what is already implemented in `larp-coop`, what was discovered in live 2-window testing on build `1.0.2.1`, and the phased engineering plan for deeper co-op gameplay.

Every technical reference below is tied to build `1.0.2.1` of the target title binary (BLAKE3 `b99f876b74d4a77f...`) and follows the rule: **verify, then claim**. Nothing is invoked against the live game until its signature, arguments, and failure modes are verified.

---

## Priority 1 — Missions and Story Coordination (Top Priority)

Story missions run inside each player's own script VM. True mission sync therefore has three distinct layers, delivered in order from safest/highest-value to deepest:

### Phase M1 — Mission-Safe Free-Roam & Companion Yield (Implemented, pending live mission test)
- **Companion deduplication yield**: `SecondaryDedup` only parks the inactive companion NPC when it is within `250 m`, at playable height `[-100, 1500]`, and outside the off-map holding area `[4000, 4000]`. Whenever a mission or cutscene script moves the companion back into play, the DLL immediately unfreezes and yields with exponential backoff (`20 s → 60 s → 180 s`).
- **World-settle guard**: Co-op actions pause automatically whenever a player enters a loading screen / title menu (`MODEL_PLACEHOLDER = 0xb7b4fc806678d5d2`, origin, or holding area) and settle for `2000 ms` after entering the live playable world before publishing state or requesting models.
- **Map waypoint telemetry (implemented)**: `IS_WAYPOINT_ACTIVE` (`0x3954A11BDFD4E440`) and `GET_WAYPOINT_COORDS` (`0x3C0878C4D64CF2F8`) are resolved via the PE exception directory and polled at 1 Hz.

### Phase M2 — Shared Waypoints & Mission-Start Grouping (Next)
- Extend `coop-proto` (`World` / dedicated `Waypoint` message, protocol v2 or backward-compatible extension) and `coop-ipc` to replicate the host's active map waypoint (`[f32; 3]`, active flag) to clients.
- Render a dedicated map blip on the client for the host's waypoint so both players can drive/walk to the exact mission trigger together.
- Add a clean `--regroup` / hotkey-less bridge command (`coop-bridge regroup`) that triggers a safe ground-loaded `Beside` move on demand whenever players split up after a mission cutscene.

### Phase M3 — Synchronized Story Entry (Host Save Snapshot Sharing)
- **Why**: Two players can only trigger the same story mission if their save progression matches.
- **Planned workflow** (implemented in `coop-bridge`, while the game is closed — never mid-write):
  1. Host exports a compressed snapshot of its save container directory before launching.
  2. Client backs up its own save containers into a timestamped backup folder, extracts the host snapshot, plays the session, and restores its own save containers on exit (opt-in flag `--sync-save`).
- **Automatic local role switch (verified live in 2-window test)**: Build `1.0.2.1` exposes `CHANGE_PLAYER_PED` (`0x0AB768C90340657C`, verified 5-argument signature `(player_index: u8, new_ped: Entity, keep_tasks: bool, reset_damage: bool, cleanup_old: bool) -> bool` via PE exception-directory scan). When a player joins with role `secondary` (or `primary`) from a save playing the other protagonist, `LocalRoleSwitch` spawns the assigned protagonist MetaPed at the local position, transfers control with `cleanup_old = false` (keeping the original story ped intact and parked), and automatically restores the original story ped on death, disconnect, loading screen, or game/character-wheel takeover (opt-out: `LARP_COOP_AUTO_ROLE_SWITCH=0`). Visually, `ModelFrom::RoleOverride` remains as a fallback when auto-switch is disabled.
- **Layered MetaPed outfit sync (reworked after 2-window run 3, pending live verification)**: Free-roam protagonist clothes are composed of layered MetaPed items (with optional palette/swatch hashes) rather than a single named outfit. The DLL reads every equipped `(item, palette)` pair from the local ped's MetaPed component (`+0x160` / `+0x168`), replicates up to 64 of them over `Message::Appearance` and IPC v3 (`AppearanceSnapshot`, 528 bytes), and layers onto the stand-in only the items it lacks (or wears in another colour), within the title's 24-layer cap (`MetaPed + 0x154 > 23` refuses new items, read in build `1.0.2.1`), 4 items every 60 ms (`ModelSex` + `ItemHandlePalette`/`ItemHandle` + `LayerPriority` + `ApplyOutfit(..., mode=1, class=2)`), then reads the stand-in back after 1 s and logs `verified M/N remote items present on stand-in`, with one retry pass.
- **Next outfit steps**: (1) if the live read-back still shows items missing because the `PickOutfit` base outfit occupies the slot, replicate the remote ped's *layers* (`MetaPed + 0x158`, 12-byte handles at layer `+0x3e0`) instead of the flattened item list; (2) find the title's own "remove layer" path so base-outfit items the remote player does not wear can be taken off.

### Phase M4 — Mission State Observation & Objective Sync (Research)
- Investigate mission-active script state flags and mission trigger scripts in build `1.0.2.1` (read-only first: detect when either player enters/leaves a mission, auto-suspend companion dedup for the duration of the mission, and broadcast mission-active status to the partner).
- Full synchronized mission AI/NPC entity replication is explicitly out of scope for v1/v2 because each client simulates its own mission scripts independently; shared objectives + synchronized entry + stand-in presence + companion yield is the stable foundation.

---

## Priority 2 — Vehicles (Hardening & Shared Rides)

### Already Implemented (unit-tested; pending live 2-player driving verification)
- End-to-end vehicle snapshot replication (`model`, `position`, `rotation`, `velocity`, `seat`) at 20 Hz over UDP and 50 Hz over IPC.
- `Car` state machine (`None → Loading → Asked → Here / Failed`) using verified build `1.0.2.1` `VehicleRequest` and vehicle pool scanning.
- Velocity + pull steering (`steer`) with `car_warp_m = 15 m` and `car_pull = 4.0 /s`, tuned for ~130 ms RTT.
- Passenger seating (`SetPedIntoVehicle` in the nearest matching vehicle within `4.0 m`, including riding as passenger in the local player's vehicle).
- Defensive `exists(vid)` checks before applying rotation/velocity and single-shot failure logging.
- **After 2-window run 3 (unit-tested, pending live re-run)**:
  - Exit lifecycle: a stand-in's own vehicle is removed `CAR_LEAVE_GRACE_MS = 1500 ms` after its player gets out (cancelled if they get back in), or handed over (left in the world, protection removed) when the local player sits in it.
  - No duplicates: when the remote driver is reported in the vehicle the local player sits in (same model, within `6 m`), the stand-in shares it (passenger seat `0` when the local player drives; at the wheel, steering it, when the local player is a passenger); an empty vehicle of the model within `5 m` is adopted instead of asking for a copy; a vehicle that arrives after its request timed out is taken, not asked for again.
  - Streaming range: no `VehicleRequest` beyond `110 m` of the local player (the stand-in stands at the vehicle's place until nearer).
  - Seats: the local player's seat is found among `-1..2` (their vehicle is protected in every seat); the stand-in's seat is checked with `GET_PED_IN_VEHICLE_SEAT` at once and every `200 ms`, and re-seated (an NPC in the seat is cleared first, the local player and other stand-ins never are; a blocked passenger seat moves to the next one).
  - Steering: vertical pull `0.5 × car_pull`, vertical speed within `±12 m/s`; overlapping vehicles of the two players do not collide (`SET_ENTITY_NO_COLLISION_ENTITY`, called only while they overlap; the lifetime of its third argument is not verified).

### Next Vehicle Milestones
1. **Live 2-player validation**: Verify `VehicleRequest` spawning, steering smoothness, and entering/exiting the same vehicle in a live 2-window and LAN/WAN session.
2. **Seat & door fidelity**: Replicate exact passenger seat indices (`0`, `1`, `2`, ...) and smooth entry/exit transitions instead of instant teleport out.
3. **Vehicle appearance & state**: Replicate primary/secondary colors, engine state, siren/lights, and damage/repair state (verified `1.0.2.1` command: `SET_VEHICLE_FIXED = 0x562E51A9867EED7D`, `SET_VEHICLE_ENGINE_ON = 0x3465D18749B305EB`).
4. **Driver handoff**: Support cleanly swapping driver/passenger roles when both players share one vehicle.

---

## Priority 3 — Health, Armor, Death, and Respawn

### Already Implemented (Phase 1)
- Local health (`GetEntityHealth = 0x158C3F087DC97878`) and death flag (`IsEntityDead = 0x18AFB44582A4E077`) are already replicated in every `PlayerSnapshot`.
- **Stand-in death & respawn mirroring**: When the remote player's `DEAD` flag transitions `false → true`, the DLL unseats the stand-in, drops its invincibility, enables ragdoll, and sets its health to `0` (`SetEntityHealth = 0x742054EA53D89812` with verified 5-argument signature `(ped, 0, [0, 0], false, 0)`). When `DEAD` clears (`true → false`), the stand-in is cleanly recreated alive and invincible.

### Next Health / Revive Milestones
1. **Armor & max health telemetry**: Read `GetPedMaxHealth` (`0x17CDB10CB8FF5BE9`) and armor limits (`0x9B2B5774602469A3` / `0xC3357AF4A6E5DEC9`) for bridge HUD/status display.
2. **Co-op respawn beside partner**: Optional `--respawn-beside` flag that triggers a safe ground-loaded `Beside` relocation after a player respawns from death so partners don't have to drive across the map after a wipe.
3. **Optional friendly-fire / down-state revival**: Use `HasEntityBeenDamagedByEntity` (`0xEEBC537984918413`) and `ClearEntityLastDamageEntity` (`0xB23102F044E65382`) (already resolved in `NATIVES`) if PvP or revive mechanics are enabled later.

---

## Priority 4 — Weapons and Inventory Items

### Verified Build `1.0.2.1` Building Blocks (Not Yet Wired)
- `IS_WEAPON_VALID`: `0xA30CCB4C6C838EE9`
- `HAS_PED_GOT_WEAPON`: `0x770BD74372134FD0`
- `GIVE_WEAPON_COLLECTION_TO_PED`: `0x338DA2FB7665FB50`
- Engine weapon-component lookup RVA: `+0x052DA260`; `WeaponInventoryRequest` layout (`0x90` bytes, weapon hash at `+0x64`, reason at `+0x70`, flags at `+0x80`).

### Phased Plan
1. **Phase W1 — Equipped weapon visual sync**: Add `weapon_hash: u32` and `aiming / shooting` flags to `PlayerSnapshot` (protocol v2), read the local player's active weapon hash, and equip the matching weapon on the remote stand-in (gated by `IS_WEAPON_VALID` and `HAS_PED_GOT_WEAPON`).
2. **Phase W2 — Aim & firing visuals**: Replicate aim target point / firing pulse so stand-ins visibly aim and fire alongside the player.
3. **Phase W3 — Optional loadout sharing**: Allow opt-in loadout/item sharing between players using validated inventory requests (strictly opt-in to avoid modifying a player's story save inventory unexpectedly).

---

## Priority 5 — Money / Shared Cash

### Verified Build `1.0.2.1` Building Blocks (Not Yet Wired)
- Local player inventory accessor RVA: `+0x02EDE700`
- Cash balance reader RVA: `+0x00B1EF00` (`currency = 0x7C407083`, `item = 0x96F2DE61`)
- Cash grant transaction RVA: `+0x01BDFAB0` (`RewardRequest` `0x40` bytes, vtable `+0x0670ED20`, `CashReward { 0x64C35A35, amount, 0 }`, invalid-transaction guard `+0x0AB3CD80`).

### Phased Plan
1. **Phase C1 — Read-only cash telemetry**: Read both players' cash balance at 1 Hz (verify first-byte site signatures before any call, just like `layout::SITES`) and report balances in `coop-bridge inspect` / `--status-json`.
2. **Phase C2 — Opt-in shared earnings (`--share-cash`)**: Track positive cash deltas earned during a live co-op session (ignoring save loads and initial balance) and grant a configurable share (e.g. 50% or 100%) to the partner via a rate-limited, capped transaction message. Always opt-in and off by default so story saves are never altered unexpectedly.
