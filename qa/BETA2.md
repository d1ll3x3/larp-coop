# Beta.2 validation & release readiness record (`2.0.0-beta.2`)

> **Current working tree:** **`2.0.0-beta.2`** — Wire protocol **`v27`**, shared-memory IPC **`v26` (`MAGIC = "LARPC26\0"`, `FILE_SIZE = 75_584` B)**, native 4-layer Option B animation sync enabled by default (instant Beta.1 kill switch: `LARP_COOP_ANIM_V2=0` / `COOP_ANIM_V2=0`).
>
> **Packaging & live status:** **`2.0.0-beta.2` is packaged and offline-verified locally** (`PACKAGE: OK`, `WINE: PASS`, `9/9` `dist/PACKAGES-SHA256SUMS.txt` `OK`, zero private data in archives, `622/622` workspace Rust tests, `76/76` Python QA tests), while the verified `2.0.0-beta.1` release artefacts remain preserved untouched in `dist/backup-beta1/`. **Not published yet:** live desktop in-game visual validation remains pending.
>
> **Historical records preserved intact:** [`qa/BETA.md`](BETA.md) (`2.0.0-beta.1` full offline/soak/packaging/Wine record), [`qa/BETA_NETWORK_RESULTS.md`](BETA_NETWORK_RESULTS.md), and [`DECISIONS.md`](../DECISIONS.md).

---

## 1. What changed in `2.0.0-beta.2` over `2.0.0-beta.1`

1. **Wire `v27` & IPC `v26` (`LARPC26`, `75_584` B — [`qa/ANIM_ABI.md`](ANIM_ABI.md)):**
   - Adds two lock-free seqlock regions to `coop-ipc` (`LocalAnimSlot` `128 B` + `RemoteAnimTable` `512 B`, bringing total mapped file size from `74_816 B` to `75_584 B`) and carries an inline, optional `AnimWireSnapshot` (`<= 94 B` worst case; `0` extra bytes in Fallback A) plus reliable `ReliableMsg::AnimSnapshot` on late join/reconnect.
   - `coop-client inspect --once --json` adds additive `"local_anim"` and per-remote `"anim"` telemetry objects while preserving all prior keys.
   - Never mixes with `2.0.0-beta.1` (`Wire v26` / `IPC v25` `LARPC25` `74_816 B`) or `alpha` binaries; all four executables (`larp_coop.dll`, `coop-client`, `coop-server`, `coop-launcher`) must come from `2.0.0-beta.2`.

2. **Generalized native 4-layer animation sync (`larp_coop.dll` — [`qa/ANIM_ENGINE.md`](ANIM_ENGINE.md)):**
   - **Native origin capture (`LocalAnimProducer`):** captures all four orthogonal layers (`BaseLocomotion`, `StanceModifier`, `UpperBodyAction`, `FullBodyAction`) with **dedicated per-layer hashes** (`stance_hash` for movement clipsets, `upper_hash` for weapon/reload/aim/fire context, `full_hash` for live melee action-result hash or scenario hash) — eliminating Beta.1's `scenario_hash` multiplexing collisions.
   - **Verified build `1.0.2.1` S33 loss fixes:**
     - **Reload mirroring:** 3-tier weapon GUID fallback (`GetCurrentPedWeaponGuid` -> `GetWeaponObjectGuid` `0x4a9_6890` -> `GetPedInventoryWeaponGuid` `0x4a8_5740`) before `SetAmmoInClip(0)` + `MakePedReload` / `TaskReloadWeapon`, resolving the `guid=false` (`0/2`) failure seen in live logs.
     - **Melee combo & live action hash:** preserves the sender's verified `LookupActionResult` melee action hash across untargeted swings and chains back-to-back swings via `SetPedMeleeAction` using monotonic `instance_id`s.
     - **Generalized native task guard (`NativeTaskGuard`) & micro-drain reconciler:** protects already-started native activity, melee strike (`0x08b`), swim, climb/ladder, and reload (`0x154`) tasks with bounded expiration, recovers brief `< 150 ms` jumps/vaults/reloads from `recent_edges`, and drains expiry follow-up transitions without dropping starts or cancellations.
   - **Strict fail-closed validation:** rejects malformed or out-of-range peer records (`DroppedInvalid`), executes zero arbitrary peer task IDs, writes zero private memory, and uses zero clip catalogs.

3. **Audited DLL animation edge cases hardened with regression tests:**
   - **No double jump activation on `pflag::JUMPING` overlap/flicker:** `JumpController::step_layered` trusts only deduplicated `trigger_jump_id` in `wire_mode`, `LayeredAnimController` strips lagging/flickering `pflag::JUMPING` when Option B reports jump idle, `was_jumping` stays synced for seamless mid-air Beta.1 fallback, and boat-deck paths never inherit stale `wire_mode`.
   - **Clean clipset cleanup on cancellation / crouch / melee:** cancelling or ending an active `Clipset` (or transitioning `Clipset -> Crouch` or entering a blocked state) immediately emits `clear_clipset` -> `ResetPedMovementClipset` + `ClipsetSync::reset()`, never resurrects a cancelled clipset during subsequent `MELEE`, and runs `sync_clipset` strictly once per tick after `LayeredAnimController::step`.
   - **Clean same-slot reconnection (`player_id` reuse):** `Avatar::reset_for_reconnect()` resets animation/jump/clipset/combat state on `PlayerJoined`; `seed_anim_epoch` initializes a non-zero per-run epoch and bumps it on reconnect or player ped switch; `LayeredAnimController` detects both `EpochReset` and same-epoch `INITIAL_SNAPSHOT` / `seq == 1` restarts and clears `JumpController` wire `instance_id` deduplication so the first jump after reconnect triggers cleanly.
   - **Clean invalidation on disappearance / staleness:** `find_remote_anim_slot` invalidates `valid == 0` and unpaused stale slots (`age_ms >= 5_000 ms`) while preserving paused slots; transitioning `WireSnapshot -> Beta1Fallback` resets reconciler/fallback sequence caches and emits `clear_clipset` / `cancel_melee` / `cancel_reload` / `reset_jump_dedup`; local `LocalAnimSlot` clears to `valid == 0` on disconnect, unsettled world, or `LARP_COOP_ANIM_V2=0`.

4. **Versioned Option B recording & `TestBot` replay (`LCRBOT06` in `coop-launcher`):**
   - New recordings capturing Option B snapshots save as **`LCRBOT06`** (`LCRBOT05` frame + `[anim_len: u8][encoded AnimWireSnapshot]`, `0..=94 B`, capped at `100_000` frames). Existing `LCRBOT01..05` files remain 100% readable untouched on disk (never overwritten, never migrated, and **never** inventing Option B data — they replay strictly in Fallback A with `0` extra wire bytes).
   - Recording locks to one remote player identity, prefers validated Wire v27 `ps.anim`, and falls back to reading IPC v26 `LocalAnimSlot` **only** when `server_connected && local_player_id == ps.player_id` and fresh (`<= 2_000 ms`), rejecting malformed/unknown `ActionKind`s (zero arbitrary actions) and sanitizing paused captures via `freeze_for_pause()`.
   - Replay projects Option B layers through pure `ReplayAnimProjector`: independent replay `epoch` bumped on start, loop wrap, source-epoch change, and revive; skipped-frame edge preservation & monotonic `elapsed_ms` clock progression in `ReplayTimeline`; strict pause freeze/resume without re-emitting pre-pause pulses; bounded explicit `ActionPhase::Cancelled` shutdown tail on `StopReplay`; and `BaseLocomotion` coherence (`OnDeck`/`VehicleSeat`/`Downed`). Live interactive `TestBot` actions also drive `SenderAnimTracker` over Wire v27, and the launcher UI Replay bar displays `LCRBOT06 · Anim B`, `Legacy (Fallback A)`, `IPC Anim B live`, and `Wire B` / `Fallback A` badges.

5. **Non-destructive Beta.1 preservation & instant kill switch:**
   - Verified `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` (`9/9 OK`) and preserved only the two `2.0.0-beta.1` archives, `larp_coop.dll`, and manifest in ignored local folder `dist/backup-beta1/` (never overwritten by packaging and never included in packages).
   - Runtime fallback switch: set `LARP_COOP_ANIM_V2=0` (or `COOP_ANIM_V2=0`) to route identically through Beta.1 `PedAnimArbiter` and emit `LocalAnimSlot.valid == 0` (`0` extra wire bytes).

---

## 2. Default runtime behavior check

| Component | Source Tree & Packaged `dist/` (`2.0.0-beta.2`) | Preserved `dist/backup-beta1/` (`2.0.0-beta.1`) | Notes |
| --- | --- | --- | --- |
| Workspace version (`Cargo.toml` / `Cargo.lock` / `dist/`) | `2.0.0-beta.2` (all 6 crates & both archives) | `2.0.0-beta.1` (preserved backup only) | Do not mix `2.0.0-beta.2` binaries with `2.0.0-beta.1` binaries. |
| Wire protocol / IPC ABI | `Wire v27`, `IPC v26` (`LARPC26`, `75_584` B) | `Wire v26`, `IPC v25` (`LARPC25`, `74_816` B) | Strictly version-gated; incompatible pairs reject cleanly. |
| DLL Option B layered animation (`LARP_COOP_ANIM_V2`) | **ON by default** (`ANIM_V2_OFF = 0`) | Not present (`beta.1` uses `PedAnimArbiter`) | Set `LARP_COOP_ANIM_V2=0` (or `COOP_ANIM_V2=0`) for exact Beta.1 fallback. |
| Stage 0 Story Probe (`LARP_COOP_STORY_PROBE`) | **OFF by default** (read-only opt-in) | **OFF by default** | Unchanged from Beta.1. |
| Built-in Launcher `TestBot` & Recordings (`LCRBOT06` / `LCRBOT01..05`) | Live `TestBot` + new `LCRBOT06` recordings stream real Wire v27 Option B snapshots; legacy `LCRBOT01..05` replay strictly as Fallback A (`0` extra bytes, untouched on disk) | `Wire v26` (`LCRBOT05`) | Recording your own in-game run with 1 instance + `TestBot` now exercises full Option B layers end-to-end; existing `.botrec` files are never migrated or overwritten. |

---

## 3. Offline verification & packaging status (Packaged Locally — NOT Published)

> **Strictly offline & telemetry-only:** automated checks below verify protocol/IPC state machines, edge-case regressions, cross-platform Windows/Wine packaging, and archive hygiene. They are **not** live GPU visual validation.

| Check | Result | Scope |
| --- | --- | --- |
| `COOP_REQUIRE_REAL_E2E=1 cargo test --locked --offline --workspace --no-fail-fast` | **622 passed, 0 failed** | Full 6-crate workspace (`coop-proto`, `coop-ipc`, `coop-server`, `coop-client`, `coop-launcher` 75 tests + real server/client E2E, `larp-coop-dll` 320 tests including Option B comparative Beta.1 vs. Beta.2 suite and all 4 audited edge-case regressions). |
| `cargo clippy --locked --offline -p larp-coop-dll -p coop-launcher --all-targets -- -D warnings` + Windows MSVC DLL clippy | **PASS (0 warnings)** | Linux host targets + Windows `x86_64-pc-windows-msvc` DLL target (`win/game.rs`, `win/mod.rs`, `win/rt.rs`, `tests/load_dll.rs`). |
| `python3 -I -m unittest discover -s qa -v` | **76 passed, 0 failed** | Full Python QA suite including offline real-binary Option B `anim-matrix` coverage and real-binary free-roam launcher/client E2E. |
| `MSVC_SYSROOT=... ./package-all.sh` | **`PACKAGE: OK`** | Built & verified both `dist/larp-coop-windows-x86_64.zip` (`5,918,640` B, 12 members) and `dist/larp-coop-linux-x86_64.tar.gz` (`6,755,028` B), exact member lists, CRLF/permissions, extracted Linux `coop-server + 2 coop-clients + inspect` (`LARPC26`, `75_584` B) smoke test. |
| `MSVC_SYSROOT=... ./test-wine.sh` (`wine-11.23`) | **`WINE: PASS`** | **414** Windows MSVC unit/integration tests (`coop-ipc` 11, `coop-proto` 76, `larp-coop-dll` 327 including `load_dll`), bidirectional Linux <-> Wine IPC v26 (`75_584` B, story + layered anim regions) interop, and Windows `join-secondary.bat` smoke test. |
| `sha256sum -c dist/PACKAGES-SHA256SUMS.txt` & archive privacy audit | **9/9 `OK` (zero private leaks)** | All 9 packaged outputs verified; `dist/larp-coop-windows-x86_64.zip` and `dist/larp-coop-linux-x86_64.tar.gz` contain zero `.ini`, saves, logs, `.botrec`, `backup-beta1/`, or personal paths; `strings dist/shared/larp_coop.dll` confirms `LARP_COOP_VER=2.0.0-beta.2` with zero host-path leaks. |
| Beta.1 preservation (`dist/backup-beta1/`) | **VERIFIED UNTOUCHED** | Prior `2.0.0-beta.1` zip, tar.gz, `larp_coop.dll` (`f628d37901b9d239...`), and manifest remain intact and excluded from packages. |
| Live desktop visual & 2-player checks | **PENDING (NOT published)** | See Section 5 and [`qa/LIVE_CHECK.md`](LIVE_CHECK.md). |

### Packaged `2.0.0-beta.2` SHA-256 digests (`dist/PACKAGES-SHA256SUMS.txt`)

- `dist/larp-coop-windows-x86_64.zip`: `6afff8443467e838587fd55178340054087b4f294f345022fa9608ba626dd5ca`
- `dist/larp-coop-linux-x86_64.tar.gz`: `96c55e33accbb5bf2cdadf43dad2922d4f3139d3a2f8747e6c276cbccfb89372`
- `dist/shared/larp_coop.dll`: `6d4763a55576affbf3ef95fdea11b7f4476e1f7858ba2585287b2064b29d0da4`
- `dist/windows/coop-server.exe`: `1b7b65491d9f71e19a53937ff654a1eee6592884fd062406e2720b03e263e4b9`
- `dist/windows/coop-client.exe`: `4e3df515f46df4b724ac6a321a99199885dc9bdbaeb8658dbaa125b1d18ed985`
- `dist/windows/coop-launcher.exe`: `f8d46c6e111fa2e4eb012576d4fc2f6f3289f64fac30edd5a8d5156f882b7464`
- `dist/linux/coop-server`: `94ca595bdf9f692980967768c9b2dd68f981c202b62f0536535d4f09aef2b5f6`
- `dist/linux/coop-client`: `ba867d339af07ad88253451bb94e2dbc57285de4efbfe432666a393a51aab57b`
- `dist/linux/coop-launcher`: `feca059bb697fdcdd1d1faa97958ca3dde642d7b778bc4a33af5a32e412d0a31`

---

## 4. Honest coverage & explicit limitations

### What Beta.2 improves & covers (verified offline, pending live visual check)
- Concurrent `Move + Crouch/Clipset + Aim/Fire/Reload` and `Move + Clipset + Melee/Scenario` with separate per-layer hashes (zero multiplexing collisions).
- Brief `< 150 ms` `Jump`, `Vault`, `Reload`, and back-to-back identical-hash `MeleeSwing` activations surviving UDP loss via `recent_edges` and monotonic `instance_id` deduplication.
- GUID-backed native reload mirroring (`wheel` -> `weapon_obj` -> `inventory` fallback) without overwriting reload with `Aim`.
- Distinct normal scenario exit vs. abrupt cancellation, bounded expiry of finite actions, pause-frozen elapsed timers, and clean fallback/reconnection/invalidation handling.
- Separate temporal telemetry coverage (`anim_cov.rs`, tagged `[telemetry-only; NOT visual validation]`) tracking per-family duration, transitions, re-entries, cancellations, and simultaneous overlaps.

### Explicit limitations (what Beta.2 does NOT do)
1. **Secondary-tree item interactions (`t658` `0x162`/`0x163`):** observable in temporal diagnostics only; playback is **not** implemented because build `1.0.2.1` prop/context playback has not been verified safely.
2. **No MoVE signal / clip-phase / script `AnimScene` injection:** build `1.0.2.1` does not expose safe read/write native handles for normalized `[0..1]` clip phases, MoVE blend floats, or arbitrary script `AnimScene` playback. Beta.2 writes zero private memory, maintains zero clip catalogs, and refuses arbitrary peer task IDs.
3. **Telemetry != visual validation:** `[telemetry-only; NOT visual validation]` logs measure task-tree/family agreement only; real visual blend quality, reload magazine motion, melee contact, and cancellation smoothness still require live desktop visual inspection.
4. **Legacy `LCRBOT01..05` vs. new `LCRBOT06` recordings:** existing `LCRBOT01..05` files are preserved untouched on disk and intentionally replay in Fallback A (`0` extra bytes, zero invented Option B layers). Record a fresh run via `TestBot` (`Record My Run` -> `Stop & Save`, saved as `LCRBOT06`) or run `coop-client bridge qa-peer --scenario anim-matrix` to exercise full 4-layer Option B playback with 1 live game instance.
5. **Story Co-op & Save Sync boundaries unchanged from Beta.1:** each game still runs independent local story scripts (Option B manual Host F1 confirmation, zero disk save mutation from F1), and live 2-mission Story + real-save reload/restore + native Windows NTFS checks remain open release gates.

---

## 5. Single-instance + Bot test instructions (after packaging `2.0.0-beta.2`)

Always test on an **isolated campaign copy** (`LARP_DATA_DIR=<isolated-data-copy>`) in **free roam** (`in_mission: false`, `in_cutscene: false`, `story.phase: "Idle"`), never on your main campaign save. Never mix `beta.2` and `beta.1` binaries.

### A. Self-recorded 1-instance Option B pass with `coop-launcher` built-in `TestBot` (`LCRBOT06`)
1. Extract the packaged `2.0.0-beta.2` archive, verify `sha256sum -c SHA256SUMS.txt` (`4/4 OK`), and install `mods/larp_coop.dll` via `coop-launcher` (**Settings -> Game Folder & Mod DLL**, confirm `Installed & Up to date (v2.0.0-beta.2)`).
2. In **Settings -> Subsystem Switches & IPC**, set a writable absolute Linux `IPC File` (e.g. `<your-home>/larp-coop-v2.ipc`).
3. In **Play**, pick **Host Server + Play** (`role = primary`), start Server + Client, launch the game, and load into flat open-world free roam.
4. Confirm live ABI via inspect:
   ```sh
   <extracted>/coop-client inspect --ipc <your-home>/larp-coop-v2.ipc --once --json
   ```
   Verify `magic: "LARPC26"`, `version: 26`, `struct_size: 75584`, `attach_state: "Attached"`, `story.phase: "Idle"`, and non-null `"local_anim"` with `"valid": true` once your character moves/aims/reloads/crouches.
5. Open the **Test Bot** tab, start **TestBot**, confirm the UI displays `Wire B`, then click **Record My Run** (confirm `IPC Anim B live`), perform your own actions in-game (single jumps, crouch/clipset, aiming + gunfire + tactical reload, back-to-back melee swings, scenario start & abrupt cancel, and a brief pause), and click **Stop & Save**:
   - Confirm the status event and Replay badge report **`LCRBOT06 · Anim B (N/Mf)`**.
   - Click **Replay Loop**: confirm `inspect --once --json` shows non-null `"anim"` on `TestBot` (`valid: true`) and watch the stand-in reproduce your exact recorded layers across loop wraps (with clean epoch bumps), **Toggle Pause** (timers freeze cleanly without re-firing pre-pause pulses), and **Stop Replay** (clean cancellation of active clipsets/scenarios/melee).
   - Existing `LCRBOT01..05` recordings can still be loaded and replayed cleanly (badge displays `Legacy (Fallback A)`, file on disk is never modified or migrated).

### B. Full Option B 4-layer animation pass with 1 game + `qa-peer` (`anim-matrix` & free-roam bot)
1. Keep the live Primary game running in free roam (`story.phase: "Idle"`).
2. Run the dry-run preflight, then live free-roam scenarios from the repository root (`python3 -I` always; secret in a `0600` file):
   ```sh
   # Dry-run preflight:
   python3 -I qa/run_free_roam_bot.py --client <extracted>/coop-client \
     --game-ipc <your-home>/larp-coop-v2.ipc --secret-file <secret-file> \
     --scenario movement-matrix --duration 36 --dry-run

   # Live on-foot movement & stand-in combat passes:
   python3 -I qa/run_free_roam_bot.py --client <extracted>/coop-client \
     --game-ipc <your-home>/larp-coop-v2.ipc --secret-file <secret-file> \
     --scenario movement-matrix --duration 36
   python3 -I qa/run_free_roam_bot.py --client <extracted>/coop-client \
     --game-ipc <your-home>/larp-coop-v2.ipc --secret-file <secret-file> \
     --scenario standin-combat --duration 36
   ```
3. To drive real Option B multi-layer `RemoteAnimSlot` snapshots (`Move + Clipset + Melee`, `Crouch + Reload`, brief jumps/vaults, abrupt scenario cancel, pause/resume) into your single live game instance, connect a temporary loopback `anim-matrix` peer on a separate temp IPC:
   ```sh
   <extracted>/coop-client bridge qa-peer \
     --server 127.0.0.1:27060 --secret-stdin \
     --name AnimBot --role secondary --ipc /tmp/qa-anim-bot.ipc \
     --scenario anim-matrix --duration 40 < <secret-file>
   ```
   Verify visually in-game:
   - Stand-in performs each jump **once** (no double-jump bounce).
   - Reload actually plays the native reload animation (`larp-coop.log` reports `guid=true/...` instead of `guid=false`).
   - Melee swings chain cleanly without losing a concurrent movement clipset, and clipsets reset cleanly on cancel or crouch entry.
   - Disconnecting `AnimBot` (`Ctrl+C`) and reconnecting it on the same slot cleanly invalidates and restarts animations without stuck states.

### C. Verifying the Beta.1 kill switch (`LARP_COOP_ANIM_V2=0`)
Launch `coop-launcher` with `LARP_COOP_ANIM_V2=0 <extracted>/coop-launcher` (or `COOP_ANIM_V2=0`), confirm `larp-coop.log` logs layered animation disabled / Beta.1 fallback active, and confirm `inspect --once --json` reports `"local_anim": null` (or `"valid": false`) while normal Beta.1 movement and combat keep working identically.

### D. Clean rollback to preserved `2.0.0-beta.1`
Stop the game and launcher, restore `dist/backup-beta1/larp_coop.dll` (verified SHA-256 `f628d37901b9d239...`) or extract `dist/backup-beta1/larp-coop-linux-x86_64.tar.gz` / `larp-coop-windows-x86_64.zip`, and run all 4 binaries from `2.0.0-beta.1` together (never touch saves, config, or recordings).
