# larp-coop Gameplay Roadmap

This roadmap documents what is already implemented in `larp-coop`, what was discovered in live 2-window testing on build `1.0.2.1`, and the phased engineering plan for deeper co-op gameplay.

Every technical reference below is tied to build `1.0.2.1` of the target title binary (BLAKE3 `b99f876b74d4a77f...`) and follows the rule: **verify, then claim**. Nothing is invoked against the live game until its signature, arguments, and failure modes are verified.

---

## v2 client–server status (`2.0.0-alpha.2`)

- **Phase 0/1** (alpha.1): VEH crash guard, dedicated `coop-server`, `coop-client` ↔ `larp_coop.dll` over IPC, players,
  outfits, blips, waypoints, clock/weather, role switch, companion dedup.
- **Phase 2** (alpha.2, tests only): shared vehicles with canonical network ids and one owner each (`VehicleRegistry`),
  atomic ownership transfer, migration, zero-duplication registration, owner-streamed 30 Hz `VehicleState`, jitter
  buffered proxies behind a collision gate with suspension-friendly steering, a stop for anyone ahead, boarding guard
  and a seamless driver handoff.
- **Phase 3** (alpha.2, tests only): validated `Impact`s applied with the title's own damage event, ragdoll flag and
  impact hold, weapon/aim/gunfire/explosion visuals at zero damage, a server-authoritative 4-state revive with clean
  respawn, the party wanted level, and the paused server clock.
- **Phase 4** (ambient traffic and pedestrians): OFF.
- Next: a live 2-player session to tune proxy steering and confirm the items in `NOTES.md` § 0 "Unknown until a live run".

 — Missions and Story Coordination (Top Priority)

Story missions run inside each player's own script VM. True mission sync therefore has three distinct layers, delivered in order from safest/highest-value to deepest:

### Phase M1 — Mission-Safe Free-Roam & Companion Yield (Implemented, pending live mission test)
- **Companion deduplication yield**: `SecondaryDedup` only parks the inactive companion NPC when it is within `250 m`, at playable height `[-100, 1500]`, and outside the off-map holding area `[4000, 4000]`. Whenever a mission or cutscene script moves the companion back into play, the DLL immediately unfreezes and yields with exponential backoff (`20 s → 60 s → 180 s`).
- **World-settle guard**: Co-op actions pause automatically whenever a player enters a loading screen / title menu (`MODEL_PLACEHOLDER = 0xb7b4fc806678d5d2`, origin, or holding area) and settle for `2000 ms` after entering the live playable world before publishing state or requesting models.
- **Map waypoint telemetry (implemented)**: `IS_WAYPOINT_ACTIVE` (`0x3954A11BDFD4E440`) and `GET_WAYPOINT_COORDS` (`0x3C0878C4D64CF2F8`) are resolved via the PE exception directory and polled at 2 Hz (read only).

### Phase M2 — Shared Waypoints & Mission-Start Grouping
- **Shared map waypoints (implemented, unit- and network-tested; pending live verification)**:
  - `coop-proto`: `Message::Waypoint { player, waypoint: WaypointState { active, position } }` (kind 11; 2 bytes when
    cleared, 14 when set; decoding refuses non-finite or off-map coordinates beyond `±20 000 m`, unknown flags and
    trailing bytes). Protocol version unchanged: a bridge of the previous release counts the new kind as a decode
    error and ignores it.
  - `coop-ipc` **version 4** (6720 bytes): a 16-byte `WaypointSnapshot` appended to `GameToBridge`
    (`local_waypoint` at 824) and to each `RemoteSlot` (`waypoint` at 680).
  - `coop-bridge`: the local waypoint is sent when set, moved more than `2 m` or cleared, to a newcomer at once, and
    every `5 s` (lost packets); the host relays each client's waypoint to the others; `inspect` and `--status-json`
    show every waypoint; `--fake-waypoint` for headless tests (used by `test-chaos.sh` and `test-wine.sh`).
  - `larp_coop.dll`: reads the local waypoint twice a second (logged when set, moved or cleared) and keeps one map
    blip per remote player's waypoint on the keeper script, in a style of `WAYPOINT_BLIP_STYLES` other than the
    players' own (`BLIP_STYLE_WAYPOINT`, `BLIP_STYLE_GANG_WAYPOINT`, `BLIP_STYLE_OBJECTIVE`, `BLIP_STYLE_DEBUG_YELLOW`,
    `BLIP_STYLE_DEBUG_PINK`, first that works); removed when cleared, when the player leaves, when blips are turned
    off and when the bridge goes. The local player's own waypoint is never set or cleared.
  - To confirm live: which waypoint style build `1.0.2.1` accepts, and whether `GET_WAYPOINT_COORDS` reports a
    ground height or `0` for `z` (the blip only uses `x`/`y` visually).
- **Next**: an optional GPS route to the host's waypoint while the player has none of their own (needs a verified
  route command in build `1.0.2.1`), and a clean `coop-bridge regroup` command that triggers a safe ground-loaded
  `Beside` move on demand whenever players split up after a mission cutscene.

### Phase M3 — Synchronized Story Entry (Host Save Snapshot Sharing)
- **Why**: Two players can only trigger the same story mission if their save progression matches.
- **Planned workflow** (implemented in `coop-bridge`, while the game is closed — never mid-write):
  1. Host exports a compressed snapshot of its save container directory before launching.
  2. Client backs up its own save containers into a timestamped backup folder, extracts the host snapshot, plays the session, and restores its own save containers on exit (opt-in flag `--sync-save`).
- **Automatic local role switch (verified live in 2-window test)**: Build `1.0.2.1` exposes `CHANGE_PLAYER_PED` (`0x0AB768C90340657C`, verified 5-argument signature `(player_index: u8, new_ped: Entity, keep_tasks: bool, reset_damage: bool, cleanup_old: bool) -> bool` via PE exception-directory scan). When a player joins with role `secondary` (or `primary`) from a save playing the other protagonist, `LocalRoleSwitch` spawns the assigned protagonist MetaPed at the local position, transfers control with `cleanup_old = false` (keeping the original story ped intact and parked), and automatically restores the original story ped on death, disconnect, loading screen, or game/character-wheel takeover (opt-out: `LARP_COOP_AUTO_ROLE_SWITCH=0`). Visually, `ModelFrom::RoleOverride` remains as a fallback when auto-switch is disabled.
- **Layered MetaPed outfit sync (reworked after 2-window run 3, pending live verification)**: Free-roam protagonist clothes are composed of layered MetaPed items (with optional palette/swatch hashes) rather than a single named outfit. The DLL reads every equipped `(item, palette)` pair from the local ped's MetaPed component (`+0x160` / `+0x168`), replicates up to 64 of them over `Message::Appearance` and IPC v3 (`AppearanceSnapshot`, 528 bytes), and layers onto the stand-in only the items it lacks (or wears in another colour), within the title's 24-layer cap (`MetaPed + 0x154 > 23` refuses new items, read in build `1.0.2.1`), 4 items every 60 ms (`ModelSex` + `ItemHandlePalette`/`ItemHandle` + `LayerPriority` + `ApplyOutfit(..., mode=1, class=2)`), then reads the stand-in back after 1 s and logs `verified M/N remote items present on stand-in`, with one retry pass.
- **Next outfit steps**: (1) if the live read-back still shows items missing because the `PickOutfit` base outfit occupies the slot, replicate the remote ped's *layers* (`MetaPed + 0x158`, 12-byte handles at layer `+0x3e0`) instead of the flattened item list; (2) find the title's own "remove layer" path so base-outfit items the remote player does not wear can be taken off.

### Phase M4 — Mission/Cutscene Guards & Lightweight Combat Mirror (Block 3 — implemented, unit- and session-tested; pending live verification)
- **Mission & cutscene detection (`mission.rs`)**: polls `GET_MISSION_FLAG`, `IS_GAMEPLAY_CAM_RENDERING`, `IS_CINEMATIC_CAM_RENDERING`, `IS_SCREEN_FADED_OUT`, `IS_SCREEN_FADING_OUT`, and `GET_IS_LOADING_SCREEN_ACTIVE` (debounced `400 ms` on / `750 ms` off) and sends `pose::IN_MISSION` and `pose::IN_CUTSCENE`. Story script globals are never read or modified.
- **Story-script guards**: `LocalRoleSwitch` holds through a cutscene and restores the original story protagonist when a mission starts; `SecondaryDedup` releases/disables parking during any mission or cutscene so story scripts keep full ownership of both protagonists.
- **Guest cutscene hold (`CutsceneHold`)**: when the host enters a cutscene (not downed/dead) and a guest is within `150 m`, the guest is frozen + invincible (`cutscene_hold = 1` in IPC v6). When the host's cutscene ends, a guest farther than `20 m` requests collision (`REQUEST_COLLISION_AT_COORD`), waits for `HAS_COLLISION_LOADED_AROUND_ENTITY` (cap `10 s`), warps to a free spot `2.5 m` behind the host, and releases.
- **Lightweight `CombatMirror` (`mirror.rs`)**: while partners are connected and `COMBAT_MIRROR` is on (`--no-combat-mirror` / `LARP_COOP_COMBAT_MIRROR=0` to disable), the host walks `PED_POOL` every `150 ms` and shares up to `12` nearby (`<= 75 m`) human on-foot combat/mission/hostile people (`WorldNpcs`, stable `u16` IDs, `3 s` dead keep window). Nearby guests (`<= 120 m`, drop beyond `140 m`) thin ambient ped density, maintain mirrored peds (max 1 spawn/tick), mirror movement/aim/zero-damage gunfire, trap local player hits (`HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY` + `CLEAR_ENTITY_LAST_DAMAGE_ENTITY`), and forward `NpcHit` back to the host, who applies real `SET_ENTITY_HEALTH` damage attributed to the shooter's stand-in.

---

## Priority 2 — Vehicles (Hardening & Shared Rides)

### Already Implemented (unit-tested; pending live 2-player driving verification)
- End-to-end vehicle snapshot replication (`model`, `position`, `rotation`, `velocity`, `seat`, plus `kind` and the host's `net_id`) sent as each new 30 Hz game sample is read, and 50 Hz over IPC.
- `Car` state machine (`None → Loading → Asked → Here / Failed`) using verified build `1.0.2.1` `VehicleRequest` and vehicle pool scanning.
- Velocity + pull steering (`steer`) with `car_warp_m = 15 m` and `car_pull = 4.0 /s`, tuned for ~130 ms RTT.
- Passenger seating (`SetPedIntoVehicle` in the nearest matching vehicle within `4.0 m`, including riding as passenger in the local player's vehicle).
- Defensive `exists(vid)` checks before applying rotation/velocity and single-shot failure logging.
- **After 2-window run 3 (unit-tested, pending live re-run)**:
  - Exit lifecycle: a stand-in's own vehicle is removed `CAR_LEAVE_GRACE_MS = 4000 ms` after its player gets out (cancelled if they get back in, held while the local player stands by it or gets into it), or handed over (left in the world, protection removed) when the local player sits in it.
  - No duplicates: when the remote driver is reported in the vehicle the local player sits in (same model, within `6 m`), the stand-in shares it (passenger seat `0` when the local player drives; at the wheel, steering it, when the local player is a passenger); an empty vehicle of the model within `5 m` is adopted instead of asking for a copy; a vehicle that arrives after its request timed out is taken, not asked for again.
  - Streaming range: no `VehicleRequest` beyond `110 m` of the local player (the stand-in stands at the vehicle's place until nearer).
  - Seats: the local player's seat is found among `-1..2` (their vehicle is protected in every seat); the stand-in's seat is checked with `GET_PED_IN_VEHICLE_SEAT` at once and every `200 ms`, and re-seated (an NPC in the seat is cleared first, the local player and other stand-ins never are; a blocked passenger seat moves to the next one).
  - Steering: vertical pull `0.5 × car_pull`, vertical speed within `±12 m/s`; overlapping vehicles of the two players do not collide (`SET_ENTITY_NO_COLLISION_ENTITY`, called only while they overlap; the lifetime of its third argument is not verified).

- **Block 1 polish (unit-tested; pending live verification)**:
  - Capped glide: the horizontal velocity (their velocity plus `car_pull` per metre off) never exceeds their speed
    plus `15 m/s`, so a burst of packets after a hiccup never slingshots the vehicle.
  - Gravity on the ground: while `IS_ENTITY_IN_AIR` is false and the height error is under `0.8 m`, the vehicle keeps
    its own vertical speed (the suspension holds it on the road); otherwise the soft vertical pull applies.
  - Rotation eased by `0.25` of the short-way difference per tick (pitch, roll and yaw, radians as
    `GET_ENTITY_ROTATION` returns them in build `1.0.2.1`) instead of snapped every tick; snapped only with a warp.
  - A vehicle the local player rides in is warped only beyond `40 m` (glided otherwise) and is never destroyed under
    them (also when the remote driver switches to another model or an empty vehicle is adopted).
  - `IS_VEHICLE_SEAT_FREE` (`0x355B131B1FAD3E4E`, `(vehicle, seat) -> bool`, read in build `1.0.2.1`): a seat that is
    not free while nobody sits in it (someone getting in) is waited for up to 10 seat checks (2 s) before the stand-in
    is seated anyway; an NPC in the seat is still cleared first; the local player and other stand-ins never are.

### Next Vehicle Milestones
1. **Live 2-player validation**: Verify `VehicleRequest` spawning, steering smoothness, and entering/exiting the same vehicle in a live 2-window and LAN/WAN session.
2. **Seat & door fidelity**: Replicate exact passenger seat indices (`0`, `1`, `2`, ...) and smooth entry/exit transitions instead of instant teleport out.
3. **Vehicle appearance & state**: Replicate primary/secondary colors, engine state, siren/lights, and damage/repair state (verified `1.0.2.1` command: `SET_VEHICLE_FIXED = 0x562E51A9867EED7D`, `SET_VEHICLE_ENGINE_ON = 0x3465D18749B305EB`).
4. **Driver handoff**: Support cleanly swapping driver/passenger roles when both players share one vehicle.

---

## Priority 2b — On-Foot Movement (Block 1, unit-tested; pending live verification)

- Tighter walking for ~130 ms RTT: a walk order at most every `200 ms`, towards a point `0.7 s` of the player's speed
  ahead (at least `1.5 m`), retold when it moved `0.6 m` (old `larp-coop-tune.txt` files still read the same names).
- Natural idle: a still player's stand-in within `0.6 m` gets one `TASK_STAND_STILL(ped, -1)` and is then left to the
  title's idle animations; it is turned (walked round to their place facing their heading, with
  `SET_PED_DESIRED_HEADING`) only when facing more than `0.35 rad` off.
- Stuck watch: a stand-in under a walk order `≥ 1.5 m` short of the player that moved `< 0.3 m` for `1.5 s` (a door
  closed only in this game, a railing, a parked car) is put where the player is; logged at most every `5 s`.
- `StanceTracker` (`stance.rs`): a jump is copied as it starts (`TASK_JUMP`, the entity alone) when the stand-in is
  within `3.5 m` and no other move plays, and walking orders wait `800 ms`; one second after a jump, fall or ragdoll
  ends, a stand-in left more than `1.5 m` above or below the player within `6 m` is put beside them.
- Interpolation never blends across getting into or out of a vehicle or a change of character model: the nearer
  state is shown whole (`Shown::Boundary`).
- Block 2 adds pose bits (`coop_proto::pose`): a climb or vault is copied as it starts (`TASK_CLIMB`, the entity
  alone: two cells, as its handler reads them) with walking held `1.2 s`; while the player crouches standing still, or
  is down, the stand-in crouches (`TASK_DUCK(ped, 1500)` every `1 s`) and gets no walking orders; a dive is a move
  followed by the level check. Crouching is read with `IS_PED_DUCKING` (the database's "crouch movement" entry is a
  false positive in this build).
- Not mirrored (no command verified in build `1.0.2.1`, or an empty one): crouch-walking, ragdolls, cover
  (`IS_PED_GOING_INTO_COVER` and `IS_PED_AIMING_FROM_COVER` are empty in this build), swimming animations.
- Argument layouts read in build `1.0.2.1` before use: `TASK_JUMP` `(entity)`, `TASK_STAND_STILL` `(entity, ms)`,
  `SET_PED_DESIRED_HEADING` `(entity, radians)`, `IS_VEHICLE_SEAT_FREE` `(vehicle, seat) -> bool`,
  `IS_ENTITY_IN_AIR` `(entity) -> bool`.

---

## Priority 3 — Health, Armor, Death, and Respawn

### Already Implemented (Phase 1)
- Local health (`GetEntityHealth = 0x158C3F087DC97878`) and death flag (`IsEntityDead = 0x18AFB44582A4E077`) are already replicated in every `PlayerSnapshot`.
- **Stand-in death & respawn mirroring**: When the remote player's `DEAD` flag transitions `false → true`, the DLL unseats the stand-in, drops its invincibility, enables ragdoll, and sets its health to `0` (`SetEntityHealth = 0x742054EA53D89812` with verified 5-argument signature `(ped, 0, [0, 0], false, 0)`). When `DEAD` clears (`true → false`), the stand-in is cleanly recreated alive and invincible.

### Block 2 — Down State & Proximity Revive (implemented, unit- and session-tested; pending live verification)
- Health percentage (`GET_PED_MAX_HEALTH`, falling back to `GET_ENTITY_MAX_HEALTH`: two cells, as its handler reads
  them) travels in every state (protocol v2).
- `DownState` (`down.rs`): with at least one partner up, health at or below `15 %` puts the local player down
  (health `10 %`, invincible, frozen, `TASK_DUCK(me, 2000)` every `2 s`, attack/aim/move/jump/sprint/enter/melee
  controls disabled every tick with `DISABLE_CONTROL_ACTION`, pose bit `DOWNED`). Up again at `50 %` on a revive or
  when every partner leaves; the title's own death after `180 s` without a revive, or when every partner is down too.
  A one-shot death while a partner could help is undone for at most `5 s` (`RESURRECT_PED` + `REVIVE_INJURED_PED` +
  `ANIMPOSTFX_STOP_ALL`, every `250 ms`), then the title's respawn goes ahead (never stuck dead).
- `ReviveWatch`: a player up, alive and on foot within `2.5 m` of a downed partner for `2 s` revives them (no key);
  sent again after `4 s` if the partner is still down. The DLL bumps `GameToBridge::revive_target_seq`; the bridge
  sends `Message::Revive { from, target, seq }` three times `250 ms` apart; the host relays it to the target; the
  target's bridge takes each `(from, seq)` once and bumps `BridgeToGame::revive_received_seq`, which the downed
  player's DLL follows.
- Not used (absent or unidentified in build `1.0.2.1`): `SET_PLAYER_CONTROL`, `SET_PED_TO_RAGDOLL`,
  `PAUSE_DEATH_ARREST_RESTART`, `DO_SCREEN_FADE_IN/OUT`. The control action hashes are the title's name hashes of the
  `INPUT_*` names (whether this build knows each one is to be confirmed live; an unknown one disables nothing).

### Next Health / Revive Milestones
1. **Armor telemetry**: armor limits (`0x9B2B5774602469A3` / `0xC3357AF4A6E5DEC9`) for bridge HUD/status display.
2. **Co-op respawn beside partner**: Optional `--respawn-beside` flag that triggers a safe ground-loaded `Beside` relocation after a player respawns from death so partners don't have to drive across the map after a wipe.
3. **Name-tag overlay**: an external overlay process that draws the name tags, health and down state the DLL
   already publishes (`GameToBridge::nametags`), and a "down, bleeding out in N s" banner.

---

## Priority 4 — Weapons and Inventory Items

### Block 2 — Phases W1 and W2 (implemented, unit-tested; pending live verification)
- Protocol v2 / shared-file v5: `weapon` (the hash in hand, `_GET_PED_CURRENT_HELD_WEAPON`, no out-pointer), a
  wrapping `shots` counter (rising edges of `IS_PED_SHOOTING`, read every tick), and while aiming a gun
  (`IS_PLAYER_TARGETTING_ANYTHING` / `IS_PLAYER_FREE_AIMING` of `GET_PLAYER_INDEX()`) the pose bit `AIMING` with
  `aim_at`: the locked or free-aim target's place (`GET_PLAYER_TARGET_ENTITY` /
  `GET_ENTITY_PLAYER_IS_FREE_AIMING_AT`, each writing a 16-byte entity id; the out-pointer read in the binary), unless
  it is the player themselves, else `50 m` along `GET_GAMEPLAY_CAM_COORD` + `GET_GAMEPLAY_CAM_ROT(2)` (radians in this
  build). Interpolation never blends the counter; the aim point turns smoothly between two aiming states.
- Stand-in weapon (`WeaponSync`, every `250 ms`, on foot): `HAS_PED_GOT_WEAPON`, else the title's own inventory
  transaction (`GetPedInventoryComp` `+0x4DD470`, `SubmitWeaponAcq` `+0x2EE4C60`, both checked by their first 12
  bytes; `WeaponAcqRequest` `0x90` bytes, every byte defined; refused while `tx` keeps the sentinel at `+0xAB3CD80`),
  then `_GIVE_WEAPON_COLLECTION_TO_PED` with the basic loadout as a fallback, then `SET_CURRENT_PED_WEAPON` and
  `SET_PED_INFINITE_AMMO_CLIP`; a weapon refused twice over is not asked for again for `30 s`.
- Aiming: `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD` (13 cells; blend `0` standing, `1` walking, `2` running), retold
  when the aim point or destination moves `1 m` or every `400 ms` while walking; not within `10 m`: walks first.
- Gunfire: each new shot queued (at most `12`), one every `90 ms`, as `SHOOT_SINGLE_BULLET_BETWEEN_COORDS` at **zero
  damage** (12 cells, audible, seen, the weapon's own speed) from the stand-in's weapon entity (else `1.4 m` above
  its feet) to the aim point (else `30 m` ahead); owner the stand-in. Damage only ever comes from the shooter's own
  game.
- Never called (absent in this build): `GIVE_WEAPON_TO_PED`, `TASK_AIM_GUN_AT_COORD`, `SET_PED_SHOOTS_AT_COORD`.
- Kill switch: `LARP_COOP_COMBAT=0`.

### Next
1. **Phase W3 — Optional loadout sharing**: Allow opt-in loadout/item sharing between players using validated inventory requests (strictly opt-in to avoid modifying a player's story save inventory unexpectedly).
2. **Bows and thrown weapons**: shown only for guns today (`IS_WEAPON_A_GUN`).

---

## Priority 5 — Money / Shared Cash

### Block 3 — Mission Cash Sharing (implemented, unit- and session-tested; pending live verification)
- **Verified build `1.0.2.1` sites** (first 12 bytes checked at startup; never writes raw inventory memory):
  - `GetLocalPlayerInventory` (`+0x02EDE700`)
  - `CashBalance` (`+0x00B1EF00`, `currency = 0x7C407083`, `item = 0x96F2DE61`)
  - `GrantCash` (`+0x01BDFAB0`, `CashGrantRequest` `0x40` bytes, vtable `+0x0670ED20`, entry `{ 0x64C35A35, amount, 0 }`, invalid-transaction guard `+0x0AB3CD80`).
- **Host (`PayoutWatch`, `economy.rs`)**: reads `CashBalance` every `500 ms` (published as `local_cash` in IPC v6 and `coop-bridge inspect`). Positive cash deltas earned during a mission (plus a `5 s` post-mission tail), excluding mod-granted cash and capped at `500,000` per payout, are broadcast via `Message::PartyReward { seq, amount }` (3× `250 ms` retries). Save loads, initial cash, and free-roam earnings are never shared.
- **Guest (`GrantQueue`, `economy.rs`)**: deduplicates each reward by `seq`, submits grants in `<= 100,000` batches via `GrantCash`, and confirms each batch by `CashBalance` readback (`10 s` timeout, abandoning remaining owed cash on refusal/player change so nothing is ever double-granted).
- **Opt-out**: `--no-share-cash` on `coop-bridge` or `LARP_COOP_SHARE_CASH=0` on the game side.

### Next
- Optional player-to-player cash transfers if a verified debit transaction is identified in build `1.0.2.1`.
