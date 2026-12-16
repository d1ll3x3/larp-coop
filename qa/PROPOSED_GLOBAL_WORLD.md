# Proposed Architecture: Global Authoritative World Population Cache (Post-RC3 Design)

> **STATUS: PROPOSAL ONLY — NOT IMPLEMENTED.**
>
> This document is an architectural pre-design brief for a **future iteration after RC3 (`2.0.0-beta.4.3`) is packaged and validated**. **Zero production code, protocol constants, or IPC layouts have been modified for this proposal**, and nothing here alters RC3 (`Wire v29` / `IPC v28`).

---

## 1. Gate 1 — Player-Visible Goal, Envelope, and Honest Engine Limits

### 1.1 Target Requirement
Replicate **100% of active NPCs and vehicles known to the server into every connected `coop-client`** — including `Owner` peers and `Solo` players separated by kilometers — with **zero circular membership filter and zero zone exclusion**. Distance controls **update rate and kinematic detail (LOD)** only, never membership.

### 1.2 Operating Envelope
- **Latency & Loss:** Local LAN (`< 20 ms`), real WAN (`120–250 ms` RTT, jitter, `2–5%` packet loss, `20–60+ FPS` variance).
- **Scale:** `2–4+` players separated by `0 m` to `5+ km`, producing aggregate server populations **exceeding `640` pedestrians and `768` vehicles** (e.g., `1,200–2,400` NPCs and `1,000–2,800` vehicles across 4 active districts).
- **Transitions:** High-speed approach (`60+ m/s` helicopter/highway convergence across kilometers), fast travel, abrupt Owner disconnect, and full-directory reconnect catch-up without stalling player movement, combat, or reliable control channels.

### 1.3 Explicit Honest Limits & Non-Goals
- **Caching is NOT GPU/Engine Materialization:** Holding `2,000+` global entities in `coop-client` RAM eliminates cold discovery latency, enables instant model pre-warming when approaching any teammate, and provides map-wide identity/diagnostic visibility. It **does not** force build `1.0.2.1` to physically render `2,000` 3D entities simultaneously.
- **Hard Engine Ceilings Remain Invariant (Never Relaxed):**
  - `VEHICLE_SCRIPT_COUNT <= 80/100` (free roam) and `<= 70/100` (mission).
  - `PED_POOL < 75%`, `VEH_POOL < 75%`, `PENDING_VEH_GUARD = 60`, `MAX_INFLIGHT_MODELS = 2`.
- **No Server-Side Native AI Replacement:** `coop-server` does not possess the title's road graph, navmesh, terrain collision geometry, traffic lights, or animation/ragdoll solver; native AI stays delegated to simulating game engines.

---

## 2. Gate 2 — Engine-First Analysis & Real-World Precedents

| Precedent / Lesson | Proven Mechanism | What Failed in the Wild (Do Not Repeat) | Transferability Here |
| :--- | :--- | :--- | :--- |
| **FiveM OneSync Infinity / RDR2-MP** | Server holds a single authoritative global entity table; each entity has exactly one simulating client owner (`net_owner`) with dynamic migration on proximity/disconnect; server streams updates with distance-tiered interest/LOD. | Broadcasting full-rate (`10–30 Hz`) kinematics of every entity map-wide to every client saturates residential uplinks and UDP queues (`> 1 MB/s` per peer). | **High:** Directly validates our 3-layer split (Global Cache + LOD Streaming + Single-Owner Delegated AI). |
| **ReVIved-MP / Open-World Co-op Mods** | Explicit creation/removal lifecycle with canonical server IDs and owner handoff hysteresis so overlapping peers never double-spawn the same street vehicle. | Letting multiple clients simultaneously simulate ambient traffic inside an overlapping bubble causes double/triple simulation, phantom collisions, and model churn. | **High:** Enforces strict single-owner arbitration on overlapping simulation bubbles. |
| **This Project's `DECISIONS.md`** | Engine-native tasks/AI preserve clothing, hair, ragdoll, hitboxes, police behavior, and vehicle physics; build `1.0.2.1` network script commands are compiled-out stubs. | Raising `MAX_INFLIGHT_MODELS` or violating `VEHICLE_SCRIPT_COUNT = 100` causes streaming stalls and native crashes. | **Binding Constraint:** Keep `coop-ipc` fixed-size lock-free (`309 KiB`) and engine materialization strictly within verified pools. |

---

## 3. Strict 3-Layer Architecture (Global Cache vs. IPC vs. Render)

| Layer | Location | Capacity | Contents | Resource Cost |
| :--- | :--- | :--- | :--- | :--- |
| **Layer 1: Global Authoritative Identity Cache** | `coop-client` Rust heap (`HashMap<GlobalId, CachedEntity>`) | Unbounded / configurable high ceiling (`> 640p / > 768v`; `u16` wire IDs already cover `65,535` live unique IDs, or `u32` if promoted in `Wire v30`) | **100% of server-known NPCs & vehicles** (owned, foreign, coupled, and distant Solo), including `owner_id`, `model_hash`, `kind`, flags, coarse/fine pose, and revision metadata | `~1.65 MB` RAM for `2,400` NPCs + `2,800` vehicles (`~256–384 B`/entity) |
| **Layer 2: Local IPC Projection Window** | `coop-ipc` lock-free seqlock (`309 KiB`, `RemotePopSnapshot`) | Fixed `640` peds / `768` vehs + compact global summary counters (`global_peds_cached`, `global_vehs_cached`, `sync_progress_pct`) | Nearest & highest-priority **foreign** entities (`owner_id != local_id`) projected from Layer 1 every tick | `0 B` IPC growth (stack-safe `read_into` preserved) |
| **Layer 3: Physical Engine Materialization** | `larp-coop.dll` (build `1.0.2.1`) | Strictly bounded (`<= 80/70` script vehs, `< 75%` pools, `MAX_INFLIGHT_MODELS = 2`) | Visible/approaching entities materialized via warm/cold spawn gates; models pre-warmed early from Layer 2 projection | `0` added pool/allocator crash risk |

---

## 4. Avoiding Double/Triple Simulation & Overlap Handover

1. **Single Authoritative Owner Per Entity:** Every entry in the server's Global Directory carries exactly one simulating `owner_id`. No two game engines may simulate AI/physics for the same entity in the same tick.
2. **Distant Peers (`> 320 m` apart):**
   - Peer A simulates its own engine-loaded bubble natively (`owner_id = A`) and uploads births, deltas, and explicit despawns to the server's Global Directory.
   - Peer A's `coop-client` **simultaneously receives Peer B/C/D's entities into Layer 1 (Global RAM Cache)** with zero circular exclusion — while never projecting `owner_id == local_id` or multi-km entities into Peer A's engine pools.
3. **Convergence / Overlap (`<= 280–320 m`):**
   - Because Peer A's Layer 1 cache already holds Peer B's vehicles and NPCs before visual contact, `coop-client` immediately promotes approaching foreign entities into Layer 2 (`coop-ipc`) for model pre-warming and smooth mirror materialization.
   - Inside overlapping simulation bubbles, **exactly one cluster/entity owner** simulates native AI (protected by `>= 25 m` hysteresis and `>= 5 s` dwell) while overlapping peers suppress local ambient generation and mirror from Layer 2.
4. **Explicit Retirement & Disconnect:**
   - When an owner's engine unloads an entity (or the owner disconnects with no overlapping peer to adopt it), the server emits an explicit `PopDespawn` to all clients so Layer 1 caches never accumulate ghosts.

---

## 5. Bandwidth, LOD Tiers, and Paged Reconnect Budget

**Scenario:** 4 players separated by `2–5 km`, `2,200` simultaneous global entities (`1,200` NPCs + `1,000` vehicles).
*Naive 10 Hz full-kinematic broadcast would require `~1.21 MB/s` (`~9.7 Mbps`) per client — unsustainable on WAN.*

### Distance-Only LOD Schedule (Membership = 100% Global Across All Tiers)

| LOD Tier | Distance to Recipient | Wire Payload Detail | Update Cadence | Est. Entities / Client | Est. Bandwidth / Client |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Tier 0 (Immediate)** | `<= 60 m` (or active police/combat/mission) | Full kinematics (`pos`, `vel`, 3D `rot`, `steer`, `flags`, occupant/anim state) | `10 Hz` (`100 ms`) | `30–60` | `20–35 KB/s` |
| **Tier 1 (Pre-Warm / Corridor)** | `60–280 m` + forward speed corridor | Full kinematics + model hash for early preload | `3–5 Hz` (`200–333 ms`) | `80–120` | `15–25 KB/s` |
| **Tier 2 (Mid-Map)** | `280–800 m` | Compact pose delta (`net_id`, `owner_id`, `model`, `pos`, `heading`, `flags`, `~24 B`), delta-suppressed when stationary | `0.5–1 Hz` (`1–2 s`) | `~200` | `4–6 KB/s` |
| **Tier 3 (Cross-Map / Kilometers)** | `> 800 m` | Birth + explicit `PopDespawn` + ultra-compact presence delta (`0.2 Hz` or displacement `> 20 m`) | `0.2 Hz` (`5 s`) / event-driven | `~1,800` | `6–12 KB/s` |
| **Steady-State Total** | **Whole Map (`100%` membership)** | **Distance controls detail only** | **Tiered** | **`2,200` cached** | **`~45–75 KB/s` (`~0.4–0.6 Mbps`)** |

### Join / Reconnect Paged Catch-Up
- On join or reconnect, `coop-server` runs a per-recipient **paged catch-up cursor** budgeted at `<= 40 KB/s` (separate from the unthrottled control/combat reliable lane), streaming **Tier 0 → Tier 1 → Tier 2 → Tier 3** in priority order.
- Full `2,200`-entity global cache converges in **`~2.5–3.5 s`** with live progress counters (`cached_total / server_global_total`), zero ACK-window starvation, and zero player-movement hitching.

---

## 6. Gate 5 — Architectural Options, Trade-Off Matrix, and Kill Criteria

| Criterion | Option A (Recommended): Delegated Native AI + Global Server Directory + Client RAM Cache (Distance-Only LOD) | Option B: Option A + Bounded Server "Orphan Freeze" for Abandoned Key Vehicles | Option C (Rejected): Full Server-Side AI / Traffic Simulation |
| :--- | :--- | :--- | :--- |
| **Native Feel** | **Highest:** 100% native engine AI, police pursuits, cloth, ragdoll, audio, and traffic lanes; instant pre-warm on convergence. | **Highest + Persistence:** Returning to a recently vacated street restores exact parked/police vehicles, with extra care needed on re-materialization collisions. | **Broken:** Headless server lacks navmesh, road graph, heightmap, and collisions; NPCs clip walls/float and lose native physics. |
| **Engine Coupling / Fragility** | **Low:** Zero new private engine hooks; `coop-ipc` remains `309 KiB`; `larp-coop.dll` pool guards untouched. | **Medium:** Adds server-side frozen-entity adoption & collision-clearance state machine. | **Extreme:** Would require extracting/reimplementing proprietary map geometry and AI systems. |
| **WAN Resilience (`120–250 ms`)** | **High:** `~45–75 KB/s` steady state; `~2.5–3.5 s` paced catch-up isolated from control/combat reliable lane. | **High:** Frozen entities consume `0 B/s` steady state after birth. | **Poor:** High server CPU + rubber-banding against native client physics. |
| **Scalability (`4+` Peers, `> 640/768`)** | **High:** Scales linearly in Rust RAM (`~1.6 MB`); `u16` wire IDs cover `65,535` live entities. | **High** (with bounded orphan TTL `60–120 s` and cap). | **Low.** |
| **Rollback Cost** | **Low:** Gated behind a selectable profile/flag (`Wire v30` cleanly separated from RC3 `Wire v29`); instant fallback to RC3 `Full`. | **Medium:** Cleanly layered on top of Option A as an optional toggle. | **Prohibitive.** |

### Explicit Kill Criteria (Mandatory Stop/Pivot Triggers for Option A)
1. **Bandwidth Ceiling:** If steady-state egress for `>= 1,500` global entities exceeds **`120 KB/s` per client** or reliable control ACK latency increases by **`> 100 ms`** during reconnect catch-up → stop and tighten Tier 2/3 quantization/rates before advancing.
2. **Zero Double/Triple Simulation Invariant:** If convergence tests ever observe **`> 0`** entities simultaneously simulated by two owners → halt merge until single-owner overlap arbitration is deterministic.
3. **Engine Physical Safety:** If `VEHICLE_SCRIPT_COUNT` exceeds `80/100` (free roam) / `70/100` (mission), `MAX_INFLIGHT_MODELS` exceeds `2`, or `coop-ipc` queue drops exceed `0` → hard abort (never trade engine stability for wider materialization).

---

## 7. Phased Rollout Plan (Post-RC3 Only — Not Started)

1. **Phase G1 — Protocol (`Wire v30`) & Server Global Directory:**
   - Add compact Tier 2/3 pose-delta batch message, paged catch-up sync framing, and global summary counts (`server_global_peds`, `server_global_vehs`, `owner_id` per entity) in `coop-proto` and `coop-server`.
   - Remove circular/Solo membership gating from `coop-server` egress while enforcing distance-only LOD pacing and single-owner overlap arbitration.
2. **Phase G2 — `coop-client` Global RAM Cache & Bounded IPC Projection:**
   - Add unbounded `GlobalPopCache` (`HashMap`) in `coop-client`, fed for ALL clients (Owners, Mirrors, Solo) with reconnect catch-up progress and `coop-client inspect --global-pop --json` diagnostics.
   - Keep `coop-ipc` fixed at `640p/768v` projecting nearest/priority foreign (`owner_id != local_id`) entities into `RemotePopSnapshot`.
3. **Phase G3 — Overlap Handover & Model Pre-Warm Validation:**
   - Verify smooth `Tier 3 → Tier 2 → Tier 1 → Tier 0` promotion and `Solo → Shared` overlap handover with zero duplicate spawns and zero `larp-coop.dll` pool ceiling breaches.
4. **Phase G4 (Optional Extension — Option B):**
   - Evaluate bounded `60–120 s` orphan vehicle freeze only after Phases G1–G3 pass live multi-player soak tests.

---

## 8. Proposed Offline & Multi-Peer Verification Suite (Gate Before Merge)

1. **4-Player Multi-Kilometer Global Membership Test (`> 640p / > 768v`):**
   - 4 real `coop-client` processes placed at `0 km`, `2 km`, `3.5 km`, and `5 km`, publishing **`1,200` NPCs + `1,400` vehicles** aggregate.
   - Assert **100% global ID membership** in Layer 1 cache on ALL 4 clients (including Owners and Solo peers), `0` IPC buffer overflows, and Layer 2 IPC projection strictly capped to nearest foreign entities.
2. **High-Speed Convergence & Anti-Triple-Simulation Test:**
   - One peer crosses `3 km` at `60 m/s` into a 2-peer cluster; verify smooth LOD promotion (`Tier 3 → 0`), **`0`** entities with dual simulating owners, and **`0`** duplicate models on overlap.
3. **Abrupt Owner Disconnect, Distant Peer Reconnect, & Catch-Up Progress Test:**
   - Kill an Owner publishing `350` entities and reconnect both an Owner and a distant peer; verify explicit retirement of unowned entities, monotonic catch-up progress (`0% → 100%`), `0` stale ghosts, and `0` interference with concurrent player/vehicle control frames.
4. **WAN Bandwidth & Queue Gate (`20 / 120 / 250 ms`, Jitter, `3%` Loss):**
   - Assert steady-state egress `< 100 KB/s` per client, catch-up burst `<= 45 KB/s`, `0` IPC SPSC drops, and reliable control ACK latency unaffected.
