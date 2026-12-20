//! Authoritative server-side Global Active World Population directory & per-recipient
//! paged catch-up / distance-only LOD delta scheduler (`Wire v30`, Option A).
//!
//! Pure deterministic Rust (zero sockets, zero OS I/O, fully unit-tested).
//!
//! Core guarantees (`qa/PROPOSED_GLOBAL_WORLD.md`):
//! - **100% active membership across ALL clients** (Owners, Mirrors, and far-separated Solo
//!   peers) with zero circular or zone membership filtering and zero `640/768` directory cap.
//! - **Active-only lifecycle (Option A):** Entities exist strictly while actively loaded by
//!   their single authoritative `owner_id`; explicit removals (`PopGlobalDespawn`) carry
//!   `(net_id, entity_gen)` pairs so delayed despawns never erase recycled generations.
//! - **Distance controls detail (LOD cadence & compactness) ONLY, never membership.**
//! - **Strict per-recipient byte budgets** isolate paged catch-up (`<= 55 KB/s`) and steady
//!   LOD/birth updates (`<= 75 KB/s`) on unreliable UDP so the reliable control/combat lane
//!   never starves even with `> 1,500` active entities across 4 km-separated players.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

type DespawnBatch = (Vec<(u16, u16)>, Vec<(u16, u16)>);

use coop_proto::{
    GlobalPopDelta, GlobalPopEntry, MAX_GLOBAL_DELTA_ENTRIES, MAX_GLOBAL_PAGE_ENTRIES, ReliableMsg,
    UnreliableMsg, classify_global_lod, pack_speed_q, pop_global_delta_batches,
    pop_global_despawn_chunks, pop_global_pages,
};

/// Sustained catch-up snapshot & missing-page resend budget per recipient (bytes/sec).
pub const GLOBAL_CATCHUP_BYTES_PER_SEC: u32 = 55_000;
/// Catch-up burst cap per recipient (bytes, ~10 pages).
pub const GLOBAL_CATCHUP_BURST_BYTES: u32 = 11_000;
/// Sustained steady-state birth + Tier 2/3 delta budget per recipient (bytes/sec).
pub const GLOBAL_STEADY_BYTES_PER_SEC: u32 = 75_000;
/// Steady-state burst cap per recipient (bytes).
pub const GLOBAL_STEADY_BURST_BYTES: u32 = 12_000;
/// Maximum `PopGlobalPage` catch-up datagrams emitted per single server tick per recipient.
pub const MAX_CATCHUP_PAGES_PER_TICK: usize = 3;
/// Maximum `PopGlobalPage` live-birth datagrams emitted per single server tick per recipient.
pub const MAX_BIRTH_PAGES_PER_TICK: usize = 3;
/// Extra unreliable re-sends of an identity change (owner or generation or model of a known id).
/// Such a change rides one live-birth page; when that page is lost nothing else repairs it (totals
/// do not change and the delta path already records the new owner as sent), so it is re-sent this
/// many more times, spaced by [`IDENTITY_REPEAT_MS`]. Bounded and paid from the steady budget.
pub const IDENTITY_REPEATS: u8 = 2;
pub const IDENTITY_REPEAT_MS: u64 = 400;
/// Per-recipient cap on pending identity repeats (beyond it, repeats are not scheduled).
pub const IDENTITY_REPEAT_CAP: usize = 4_096;
/// Spaced identity refreshes (ms after the previous one) sent to the recipient that **became the
/// owner**: pose deltas skip owned entities, so without them a lost identity page would leave its
/// cache stale indefinitely. Five pages over ~77 s, then one every [`OWNER_REFRESH_TAIL_MS`] while
/// it still owns the entity; steady budget, identity pages only.
pub const OWNER_REFRESH_STEPS_MS: [u64; 5] = [2_000, 5_000, 10_000, 20_000, 40_000];
/// After the spaced steps, the owner keeps getting one identity page this often while it still owns
/// the entity (eventual recovery after any blackout; one entry per owned entity, steady budget).
pub const OWNER_REFRESH_TAIL_MS: u64 = 60_000;
/// Maximum `PopGlobalDelta` datagrams per kind emitted per single server tick per recipient.
pub const MAX_GLOBAL_DELTA_DGRAMS_PER_TICK: usize = 2;
/// Minimum cooldown between client-initiated `full_resync` requests (ms).
pub const FULL_RESYNC_COOLDOWN_MS: u64 = 1_000;

/// Approximate sealed wire size (bytes) of one `PopGlobalPage` with `n` entries.
#[inline]
const fn est_page_bytes(n: usize) -> u32 {
    (28 + 16 + n * 38) as u32
}

/// Approximate sealed wire size (bytes) of one `PopGlobalDelta` with `n` deltas.
#[inline]
const fn est_delta_bytes(n: usize) -> u32 {
    (28 + 10 + n * 25) as u32
}

#[inline]
fn dist_xy(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn in_forward_corridor(recipient_pos: [f32; 3], recipient_vel: [f32; 3], ent_pos: [f32; 3]) -> bool {
    let spd = recipient_vel[0].hypot(recipient_vel[1]);
    if !spd.is_finite() || spd < 4.0 {
        return false;
    }
    let lead = (spd * 2.0).min(40.0);
    let nx = recipient_vel[0] / spd;
    let ny = recipient_vel[1] / spd;
    let lx = recipient_pos[0] + nx * lead;
    let ly = recipient_pos[1] + ny * lead;
    (ent_pos[0] - lx).hypot(ent_pos[1] - ly) <= coop_proto::GLOBAL_LOD_TIER1_M
}

/// Authoritative record of one live active entity in the global server directory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlobalRecord {
    pub entry: GlobalPopEntry,
    pub speed_mps: f32,
    pub critical: bool,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SentState {
    entity_gen: u16,
    owner_id: u8,
    last_pos: [f32; 3],
    last_flags: u16,
    last_sent_ms: u64,
}

/// Byte-level token bucket enforcing strict per-recipient egress ceilings.
#[derive(Debug, Clone, Copy)]
struct ByteBucket {
    tokens: u32,
    cap: u32,
    rate_bps: u32,
    last_ms: u64,
}

impl ByteBucket {
    fn new(rate_bps: u32, cap: u32, now_ms: u64) -> Self {
        Self { tokens: cap, cap, rate_bps, last_ms: now_ms }
    }

    fn refill(&mut self, now_ms: u64) {
        let dt_ms = now_ms.saturating_sub(self.last_ms);
        if dt_ms == 0 {
            return;
        }
        let add = ((u64::from(self.rate_bps) * dt_ms) / 1_000).min(u64::from(self.cap)) as u32;
        if add > 0 {
            self.tokens = self.tokens.saturating_add(add).min(self.cap);
            self.last_ms = now_ms;
        }
    }

    fn try_spend(&mut self, cost: u32) -> bool {
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

/// Per-recipient global synchronization cursor (active for Owners, Mirrors, AND Solo peers).
#[derive(Debug, Clone)]
struct RecipientSync {
    snapshot_seq: u16,
    /// Frozen ped pages for `snapshot_seq` (each page holds `<= MAX_GLOBAL_PAGE_ENTRIES` IDs).
    ped_pages: Vec<Vec<u16>>,
    /// Frozen vehicle pages for `snapshot_seq`.
    veh_pages: Vec<Vec<u16>>,
    next_ped_page: usize,
    next_veh_page: usize,
    empty_ped_page_pending: bool,
    empty_veh_page_pending: bool,
    resend_ped_pages: VecDeque<u16>,
    resend_veh_pages: VecDeque<u16>,
    /// Live incremental births registered after the snapshot froze (or owner/gen changes).
    pending_birth_peds: BTreeSet<u16>,
    pending_birth_vehs: BTreeSet<u16>,
    /// Generation-fenced explicit despawns pending reliable delivery (`reason -> (peds, vehs)`).
    pending_despawns: BTreeMap<u8, DespawnBatch>,
    /// Entities known to this recipient's global cache (`net_id -> SentState`).
    known_peds: BTreeMap<u16, SentState>,
    known_vehs: BTreeMap<u16, SentState>,
    /// Pending identity re-sends: `(is_veh, net_id) -> (repeats left, next due ms)`.
    identity_repeats: BTreeMap<(bool, u16), (u8, u64)>,
    /// Spaced identity refreshes for entities this recipient now owns: `-> (step index, next due ms)`.
    owner_refresh: BTreeMap<(bool, u16), (u8, u64)>,
    catchup_bucket: ByteBucket,
    steady_bucket: ByteBucket,
    last_full_resync_ms: u64,
    last_totals_sent_ms: u64,
    tx_bytes_total: u64,
}

impl RecipientSync {
    fn new(now_ms: u64) -> Self {
        Self {
            snapshot_seq: 0,
            ped_pages: Vec::new(),
            veh_pages: Vec::new(),
            next_ped_page: 0,
            next_veh_page: 0,
            empty_ped_page_pending: false,
            empty_veh_page_pending: false,
            resend_ped_pages: VecDeque::new(),
            resend_veh_pages: VecDeque::new(),
            pending_birth_peds: BTreeSet::new(),
            pending_birth_vehs: BTreeSet::new(),
            pending_despawns: BTreeMap::new(),
            known_peds: BTreeMap::new(),
            known_vehs: BTreeMap::new(),
            identity_repeats: BTreeMap::new(),
            owner_refresh: BTreeMap::new(),
            catchup_bucket: ByteBucket::new(GLOBAL_CATCHUP_BYTES_PER_SEC, GLOBAL_CATCHUP_BURST_BYTES, now_ms),
            steady_bucket: ByteBucket::new(GLOBAL_STEADY_BYTES_PER_SEC, GLOBAL_STEADY_BURST_BYTES, now_ms),
            last_full_resync_ms: 0,
            last_totals_sent_ms: now_ms,
            tx_bytes_total: 0,
        }
    }

    fn catchup_in_progress(&self) -> bool {
        self.next_ped_page < self.ped_pages.len()
            || self.next_veh_page < self.veh_pages.len()
            || self.empty_ped_page_pending
            || self.empty_veh_page_pending
            || !self.resend_ped_pages.is_empty()
            || !self.resend_veh_pages.is_empty()
    }
}

/// Outbound Wire `v30` global population messages planned for one recipient on one tick.
#[derive(Debug, Default)]
pub struct GlobalPeerOutbound {
    /// Generation-fenced explicit despawns to enqueue on the reliable lane (flush BEFORE unreliable).
    pub reliable_despawns: Vec<ReliableMsg>,
    /// Unreliable `PopGlobalPage` (catch-up, resends, live births) and `PopGlobalDelta` datagrams.
    pub unreliable: Vec<UnreliableMsg>,
    /// Estimated sealed bytes planned on this tick (for bandwidth telemetry).
    pub est_bytes: u32,
}

/// Authoritative server-side Global Active Population Directory (`Option A`).
#[derive(Debug, Clone)]
pub struct GlobalPopDirectory {
    sync_epoch: u32,
    peds: BTreeMap<u16, GlobalRecord>,
    vehs: BTreeMap<u16, GlobalRecord>,
    recipients: BTreeMap<u8, RecipientSync>,
}

impl Default for GlobalPopDirectory {
    fn default() -> Self {
        Self::new(1)
    }
}

impl GlobalPopDirectory {
    pub fn new(initial_epoch: u32) -> Self {
        Self {
            sync_epoch: initial_epoch.max(1),
            peds: BTreeMap::new(),
            vehs: BTreeMap::new(),
            recipients: BTreeMap::new(),
        }
    }

    pub fn sync_epoch(&self) -> u32 {
        self.sync_epoch
    }

    pub fn ped_count(&self) -> usize {
        self.peds.len()
    }

    pub fn veh_count(&self) -> usize {
        self.vehs.len()
    }

    pub fn total_entities(&self) -> usize {
        self.peds.len() + self.vehs.len()
    }

    pub fn server_totals_u16(&self) -> (u16, u16) {
        (
            self.peds.len().min(usize::from(u16::MAX)) as u16,
            self.vehs.len().min(usize::from(u16::MAX)) as u16,
        )
    }

    pub fn ped_ids_and_gens(&self) -> BTreeMap<u16, u16> {
        self.peds.iter().map(|(&id, r)| (id, r.entry.entity_gen)).collect()
    }

    pub fn veh_ids_and_gens(&self) -> BTreeMap<u16, u16> {
        self.vehs.iter().map(|(&id, r)| (id, r.entry.entity_gen)).collect()
    }

    pub fn recipient_tx_bytes(&self, player_id: u8) -> u64 {
        self.recipients.get(&player_id).map_or(0, |r| r.tx_bytes_total)
    }

    /// Registers or resets a connected recipient and immediately arms a nearest-first paged
    /// catch-up snapshot covering 100% of active entities across ALL owners.
    pub fn attach_recipient(&mut self, player_id: u8, pos: [f32; 3], now_ms: u64) {
        if player_id == 0 {
            return;
        }
        let mut rec = RecipientSync::new(now_ms);
        self.arm_snapshot(&mut rec, pos, now_ms);
        self.recipients.insert(player_id, rec);
    }

    pub fn detach_recipient(&mut self, player_id: u8) {
        self.recipients.remove(&player_id);
    }

    pub fn has_recipient(&self, player_id: u8) -> bool {
        self.recipients.contains_key(&player_id)
    }

    /// Clears the entire global directory (e.g. when server switches profile to `Off`) and bumps `sync_epoch`.
    pub fn clear_all(&mut self, reason: u8) {
        let p_pairs: Vec<(u16, u16)> = self.peds.iter().map(|(&id, r)| (id, r.entry.entity_gen)).collect();
        let v_pairs: Vec<(u16, u16)> = self.vehs.iter().map(|(&id, r)| (id, r.entry.entity_gen)).collect();
        self.peds.clear();
        self.vehs.clear();
        self.sync_epoch = self.sync_epoch.wrapping_add(1).max(1);
        for rec in self.recipients.values_mut() {
            rec.ped_pages.clear();
            rec.veh_pages.clear();
            rec.next_ped_page = 0;
            rec.next_veh_page = 0;
            rec.empty_ped_page_pending = false;
            rec.empty_veh_page_pending = false;
            rec.resend_ped_pages.clear();
            rec.resend_veh_pages.clear();
            rec.pending_birth_peds.clear();
            rec.pending_birth_vehs.clear();
            let entry = rec.pending_despawns.entry(reason).or_default();
            for &(id, egen) in &p_pairs {
                if rec.known_peds.remove(&id).is_some() {
                    entry.0.push((id, egen));
                }
            }
            for &(id, egen) in &v_pairs {
                if rec.known_vehs.remove(&id).is_some() {
                    entry.1.push((id, egen));
                }
            }
        }
    }

    fn arm_snapshot(&self, rec: &mut RecipientSync, pos: [f32; 3], now_ms: u64) {
        rec.snapshot_seq = rec.snapshot_seq.wrapping_add(1).max(1);
        rec.known_peds.clear();
        rec.known_vehs.clear();
        rec.pending_birth_peds.clear();
        rec.pending_birth_vehs.clear();
        rec.resend_ped_pages.clear();
        rec.resend_veh_pages.clear();
        rec.identity_repeats.clear();
        rec.owner_refresh.clear();
        rec.last_full_resync_ms = now_ms;

        // Sort nearest & critical entities first so Tier 0/1 arrive in the opening pages.
        let mut ped_ids: Vec<(bool, f32, u16)> = self
            .peds
            .iter()
            .map(|(&id, r)| (!r.critical, dist_xy(pos, r.entry.pos), id))
            .collect();
        ped_ids.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
        rec.ped_pages = ped_ids
            .chunks(MAX_GLOBAL_PAGE_ENTRIES)
            .map(|ch| ch.iter().map(|&(_, _, id)| id).collect())
            .collect();
        rec.next_ped_page = 0;
        rec.empty_ped_page_pending = rec.ped_pages.is_empty();

        let mut veh_ids: Vec<(bool, f32, u16)> = self
            .vehs
            .iter()
            .map(|(&id, r)| (!r.critical, dist_xy(pos, r.entry.pos), id))
            .collect();
        veh_ids.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
        rec.veh_pages = veh_ids
            .chunks(MAX_GLOBAL_PAGE_ENTRIES)
            .map(|ch| ch.iter().map(|&(_, _, id)| id).collect())
            .collect();
        rec.next_veh_page = 0;
        rec.empty_veh_page_pending = rec.veh_pages.is_empty();
    }

    /// Inserts or updates one active pedestrian in the global directory.
    pub fn upsert_ped(&mut self, entry: GlobalPopEntry, speed_mps: f32, critical: bool, now_ms: u64) {
        if !entry.is_valid(false) {
            return;
        }
        let id = entry.net_id;
        let prev = self.peds.insert(id, GlobalRecord { entry, speed_mps, critical, updated_ms: now_ms });
        let is_birth_or_identity_change = prev.is_none_or(|p| {
            p.entry.entity_gen != entry.entity_gen
                || p.entry.owner_id != entry.owner_id
                || p.entry.model_hash != entry.model_hash
        });
        if is_birth_or_identity_change {
            let identity_change = prev.is_some();
            for (&pid, rec) in self.recipients.iter_mut() {
                rec.pending_birth_peds.insert(id);
                if identity_change && rec.identity_repeats.len() < IDENTITY_REPEAT_CAP {
                    rec.identity_repeats.insert((false, id), (IDENTITY_REPEATS, now_ms + IDENTITY_REPEAT_MS));
                }
                if identity_change && entry.owner_id == pid && rec.owner_refresh.len() < IDENTITY_REPEAT_CAP {
                    rec.owner_refresh.insert((false, id), (0, now_ms + OWNER_REFRESH_STEPS_MS[0]));
                }
            }
        }
    }

    /// Inserts or updates one active vehicle in the global directory.
    pub fn upsert_veh(&mut self, entry: GlobalPopEntry, speed_mps: f32, critical: bool, now_ms: u64) {
        if !entry.is_valid(true) {
            return;
        }
        let id = entry.net_id;
        let prev = self.vehs.insert(id, GlobalRecord { entry, speed_mps, critical, updated_ms: now_ms });
        let is_birth_or_identity_change = prev.is_none_or(|p| {
            p.entry.entity_gen != entry.entity_gen
                || p.entry.owner_id != entry.owner_id
                || p.entry.model_hash != entry.model_hash
        });
        if is_birth_or_identity_change {
            let identity_change = prev.is_some();
            for (&pid, rec) in self.recipients.iter_mut() {
                rec.pending_birth_vehs.insert(id);
                if identity_change && rec.identity_repeats.len() < IDENTITY_REPEAT_CAP {
                    rec.identity_repeats.insert((true, id), (IDENTITY_REPEATS, now_ms + IDENTITY_REPEAT_MS));
                }
                if identity_change && entry.owner_id == pid && rec.owner_refresh.len() < IDENTITY_REPEAT_CAP {
                    rec.owner_refresh.insert((true, id), (0, now_ms + OWNER_REFRESH_STEPS_MS[0]));
                }
            }
        }
    }

    /// Explicitly removes one active pedestrian from the global directory (Option A: active-only)
    /// and schedules generation-fenced `PopGlobalDespawn` for every recipient holding it.
    pub fn remove_ped(&mut self, net_id: u16, reason: u8) -> bool {
        let Some(removed) = self.peds.remove(&net_id) else {
            return false;
        };
        for rec in self.recipients.values_mut() {
            rec.pending_birth_peds.remove(&net_id);
            if let Some(sent) = rec.known_peds.remove(&net_id) {
                rec.pending_despawns
                    .entry(reason)
                    .or_default()
                    .0
                    .push((net_id, sent.entity_gen.max(removed.entry.entity_gen)));
            }
        }
        true
    }

    /// Explicitly removes one active vehicle from the global directory (Option A: active-only)
    /// and schedules generation-fenced `PopGlobalDespawn` for every recipient holding it.
    pub fn remove_veh(&mut self, net_id: u16, reason: u8) -> bool {
        let Some(removed) = self.vehs.remove(&net_id) else {
            return false;
        };
        for rec in self.recipients.values_mut() {
            rec.pending_birth_vehs.remove(&net_id);
            if let Some(sent) = rec.known_vehs.remove(&net_id) {
                rec.pending_despawns
                    .entry(reason)
                    .or_default()
                    .1
                    .push((net_id, sent.entity_gen.max(removed.entry.entity_gen)));
            }
        }
        true
    }

    /// Handles a client's `PopGlobalSyncReq` (missing page retransmission or full resync).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_sync_req(
        &mut self,
        player_id: u8,
        pos: [f32; 3],
        sync_epoch: u32,
        snapshot_seq: u16,
        full_resync: bool,
        missing_ped_pages: &[u16],
        missing_veh_pages: &[u16],
        now_ms: u64,
    ) {
        if !self.recipients.contains_key(&player_id) {
            self.attach_recipient(player_id, pos, now_ms);
            return;
        }
        let need_full = {
            let rec = &self.recipients[&player_id];
            full_resync
                || (sync_epoch != 0 && sync_epoch != self.sync_epoch)
                || (snapshot_seq != 0 && snapshot_seq != rec.snapshot_seq)
        };
        if need_full {
            let can_resync = now_ms.saturating_sub(self.recipients[&player_id].last_full_resync_ms) >= FULL_RESYNC_COOLDOWN_MS
                || self.recipients[&player_id].snapshot_seq == 0;
            if can_resync {
                let mut rec = self.recipients.remove(&player_id).unwrap();
                self.arm_snapshot(&mut rec, pos, now_ms);
                self.recipients.insert(player_id, rec);
            }
            return;
        }
        let Some(rec) = self.recipients.get_mut(&player_id) else {
            return;
        };
        for &p in missing_ped_pages {
            if usize::from(p) < rec.ped_pages.len() && !rec.resend_ped_pages.contains(&p) && rec.resend_ped_pages.len() < 128 {
                rec.resend_ped_pages.push_back(p);
            }
        }
        for &v in missing_veh_pages {
            if usize::from(v) < rec.veh_pages.len() && !rec.resend_veh_pages.contains(&v) && rec.resend_veh_pages.len() < 128 {
                rec.resend_veh_pages.push_back(v);
            }
        }
    }

    /// Plans one tick's outbound global messages for `recipient_id` (`Owner`, `Mirror`, or `Solo`),
    /// honoring strict per-recipient byte budgets and distance-only LOD pacing.
    ///
    /// `mirror_full_kinematics`: `true` when `ZoneAuthority` is already streaming full-kinematic
    /// `PopPedBatch`/`PopVehBatch` for Tier 0/1 entities (`Mirror` role); when `false` (`Solo` or
    /// `Owner`), Tier 1 approaching foreign entities still receive compact `PopGlobalDelta` poses
    /// so `coop-client` can pre-promote them into Layer-2 IPC ahead of overlap!
    pub fn plan_peer_tick(
        &mut self,
        recipient_id: u8,
        recipient_pos: [f32; 3],
        recipient_vel: [f32; 3],
        mirror_full_kinematics: bool,
        now_ms: u64,
    ) -> GlobalPeerOutbound {
        let mut out = GlobalPeerOutbound::default();
        if !self.recipients.contains_key(&recipient_id) {
            self.attach_recipient(recipient_id, recipient_pos, now_ms);
        }
        let (total_peds, total_vehs) = self.server_totals_u16();
        let sync_epoch = self.sync_epoch;
        let rec = self.recipients.get_mut(&recipient_id).expect("recipient attached");
        rec.catchup_bucket.refill(now_ms);
        rec.steady_bucket.refill(now_ms);

        // 1. Reliable generation-fenced despawns (always flushed BEFORE unreliable births/deltas).
        let despawns = std::mem::take(&mut rec.pending_despawns);
        for (reason, (p_pairs, v_pairs)) in despawns {
            for frame in pop_global_despawn_chunks(sync_epoch, reason, total_peds, total_vehs, &p_pairs, &v_pairs) {
                let est = (40 + 11 + (p_pairs.len() + v_pairs.len()) * 4).min(1_050) as u32;
                out.est_bytes = out.est_bytes.saturating_add(est);
                out.reliable_despawns.push(frame);
            }
        }

        // 2. Paged catch-up & missing-page resends (vehicles interleaved with peds, byte-budgeted).
        let mut catchup_pages_emitted = 0usize;
        while catchup_pages_emitted < MAX_CATCHUP_PAGES_PER_TICK {
            // Prioritize missing-page resends first, then new vehicle pages, then ped pages.
            let next_task: Option<(bool, u16, bool)> = if let Some(vp) = rec.resend_veh_pages.front().copied() {
                Some((true, vp, true))
            } else if let Some(pp) = rec.resend_ped_pages.front().copied() {
                Some((false, pp, true))
            } else if rec.empty_veh_page_pending {
                Some((true, 0, false))
            } else if rec.empty_ped_page_pending {
                Some((false, 0, false))
            } else if rec.next_veh_page < rec.veh_pages.len()
                && (rec.next_veh_page <= rec.next_ped_page || rec.next_ped_page >= rec.ped_pages.len())
            {
                Some((true, rec.next_veh_page as u16, false))
            } else if rec.next_ped_page < rec.ped_pages.len() {
                Some((false, rec.next_ped_page as u16, false))
            } else {
                None
            };
            let Some((is_veh, page_idx, is_resend)) = next_task else {
                break;
            };

            let (entries, page_count) = if is_veh {
                if rec.empty_veh_page_pending && !is_resend {
                    (Vec::new(), 1u16)
                } else {
                    let ids = &rec.veh_pages[usize::from(page_idx)];
                    let mut list = Vec::with_capacity(ids.len());
                    for &id in ids {
                        if let Some(r) = self.vehs.get(&id) {
                            list.push(r.entry);
                        }
                    }
                    (list, rec.veh_pages.len() as u16)
                }
            } else if rec.empty_ped_page_pending && !is_resend {
                (Vec::new(), 1u16)
            } else {
                let ids = &rec.ped_pages[usize::from(page_idx)];
                let mut list = Vec::with_capacity(ids.len());
                for &id in ids {
                    if let Some(r) = self.peds.get(&id) {
                        list.push(r.entry);
                    }
                }
                (list, rec.ped_pages.len() as u16)
            };

            let cost = est_page_bytes(entries.len());
            if !rec.catchup_bucket.try_spend(cost) {
                break;
            }
            if is_resend {
                if is_veh {
                    rec.resend_veh_pages.pop_front();
                } else {
                    rec.resend_ped_pages.pop_front();
                }
            } else if is_veh {
                if rec.empty_veh_page_pending {
                    rec.empty_veh_page_pending = false;
                } else {
                    rec.next_veh_page += 1;
                }
            } else if rec.empty_ped_page_pending {
                rec.empty_ped_page_pending = false;
            } else {
                rec.next_ped_page += 1;
            }

            for e in &entries {
                let st = SentState {
                    entity_gen: e.entity_gen,
                    owner_id: e.owner_id,
                    last_pos: e.pos,
                    last_flags: e.flags,
                    last_sent_ms: now_ms,
                };
                if is_veh {
                    rec.known_vehs.insert(e.net_id, st);
                    rec.pending_birth_vehs.remove(&e.net_id);
                } else {
                    rec.known_peds.insert(e.net_id, st);
                    rec.pending_birth_peds.remove(&e.net_id);
                }
            }
            out.unreliable.push(UnreliableMsg::PopGlobalPage {
                sync_epoch,
                snapshot_seq: rec.snapshot_seq,
                is_veh,
                page_idx,
                page_count,
                server_total_peds: total_peds,
                server_total_vehs: total_vehs,
                entries,
            });
            out.est_bytes = out.est_bytes.saturating_add(cost);
            catchup_pages_emitted += 1;
        }

        // 2b. Bounded identity re-sends (owner / generation changes ride live-birth pages).
        //     A repeat only counts once its page is queued anew: while the previous send of the same id
        //     is still pending (budget or page cap), the repeat waits instead of merging into it.
        if !rec.identity_repeats.is_empty() {
            let due: Vec<(bool, u16)> =
                rec.identity_repeats.iter().filter(|(_, (_, next))| *next <= now_ms).map(|(&k, _)| k).collect();
            for key in due {
                let (is_veh, id) = key;
                let exists = if is_veh { self.vehs.contains_key(&id) } else { self.peds.contains_key(&id) };
                let pending = if is_veh { &mut rec.pending_birth_vehs } else { &mut rec.pending_birth_peds };
                let entry = rec.identity_repeats.get_mut(&key).expect("due key");
                if !exists || entry.0 == 0 {
                    rec.identity_repeats.remove(&key);
                    continue;
                }
                if !pending.insert(id) {
                    entry.1 = now_ms + IDENTITY_REPEAT_MS;
                    continue;
                }
                entry.0 -= 1;
                entry.1 = now_ms + IDENTITY_REPEAT_MS;
                if entry.0 == 0 {
                    rec.identity_repeats.remove(&key);
                }
            }
        }
        // 2c. Spaced identity refreshes for entities this recipient now owns (no pose deltas reach
        //     an owner, so this is its only repair path). Stops when ownership moves away.
        if !rec.owner_refresh.is_empty() {
            let due: Vec<(bool, u16)> =
                rec.owner_refresh.iter().filter(|(_, (_, next))| *next <= now_ms).map(|(&k, _)| k).collect();
            for key in due {
                let (is_veh, id) = key;
                let still_owner = if is_veh { self.vehs.get(&id) } else { self.peds.get(&id) }
                    .is_some_and(|r| r.entry.owner_id == recipient_id);
                let pending = if is_veh { &mut rec.pending_birth_vehs } else { &mut rec.pending_birth_peds };
                let entry = rec.owner_refresh.get_mut(&key).expect("due key");
                if !still_owner {
                    rec.owner_refresh.remove(&key);
                    continue;
                }
                if !pending.insert(id) {
                    entry.1 = now_ms + IDENTITY_REPEAT_MS;
                    continue;
                }
                let step = usize::from(entry.0) + 1;
                let gap = OWNER_REFRESH_STEPS_MS.get(step).copied().unwrap_or(OWNER_REFRESH_TAIL_MS);
                *entry = (step.min(usize::from(u8::MAX)) as u8, now_ms + gap);
            }
        }

        // 3. Live incremental births (`snapshot_seq = 0`), vehicles first then peds, nearest first.
        let mut birth_pages_emitted = 0usize;
        for is_veh in [true, false] {
            if birth_pages_emitted >= MAX_BIRTH_PAGES_PER_TICK {
                break;
            }
            let pending_ids: Vec<u16> = if is_veh {
                rec.pending_birth_vehs.iter().copied().collect()
            } else {
                rec.pending_birth_peds.iter().copied().collect()
            };
            if pending_ids.is_empty() {
                continue;
            }
            let mut ranked: Vec<(bool, f32, GlobalPopEntry)> = Vec::with_capacity(pending_ids.len());
            for id in pending_ids {
                let rec_opt = if is_veh { self.vehs.get(&id) } else { self.peds.get(&id) };
                if let Some(r) = rec_opt {
                    ranked.push((!r.critical, dist_xy(recipient_pos, r.entry.pos), r.entry));
                } else if is_veh {
                    rec.pending_birth_vehs.remove(&id);
                } else {
                    rec.pending_birth_peds.remove(&id);
                }
            }
            ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then_with(|| a.2.net_id.cmp(&b.2.net_id)));
            let entries_all: Vec<GlobalPopEntry> = ranked.into_iter().map(|(_, _, e)| e).collect();
            for msg in pop_global_pages(sync_epoch, 0, is_veh, total_peds, total_vehs, &entries_all) {
                if birth_pages_emitted >= MAX_BIRTH_PAGES_PER_TICK {
                    break;
                }
                let n = match &msg {
                    UnreliableMsg::PopGlobalPage { entries, .. } => entries.len(),
                    _ => 0,
                };
                let cost = est_page_bytes(n);
                if !rec.steady_bucket.try_spend(cost) {
                    break;
                }
                if let UnreliableMsg::PopGlobalPage { ref entries, .. } = msg {
                    for e in entries {
                        let st = SentState {
                            entity_gen: e.entity_gen,
                            owner_id: e.owner_id,
                            last_pos: e.pos,
                            last_flags: e.flags,
                            last_sent_ms: now_ms,
                        };
                        if is_veh {
                            rec.known_vehs.insert(e.net_id, st);
                            rec.pending_birth_vehs.remove(&e.net_id);
                        } else {
                            rec.known_peds.insert(e.net_id, st);
                            rec.pending_birth_peds.remove(&e.net_id);
                        }
                    }
                }
                out.unreliable.push(msg);
                out.est_bytes = out.est_bytes.saturating_add(cost);
                birth_pages_emitted += 1;
            }
        }

        // 4. Distance-only LOD compact deltas (`PopGlobalDelta`) for known foreign entities,
        //    ranked by WDRR overdue debt (`elapsed / period`) so no tier ever starves!
        if !rec.catchup_in_progress() {
            for is_veh in [true, false] {
                let mut due: Vec<(f64, u8, GlobalPopDelta)> = Vec::new();
                let known_map = if is_veh { &rec.known_vehs } else { &rec.known_peds };
                let src_map = if is_veh { &self.vehs } else { &self.peds };
                for (&id, &sent) in known_map {
                    let Some(r) = src_map.get(&id) else {
                        continue;
                    };
                    // Never waste downlink echoing compact pose deltas of the recipient's own locally simulated entities.
                    if r.entry.owner_id == recipient_id {
                        continue;
                    }
                    let d = dist_xy(recipient_pos, r.entry.pos);
                    let in_corr = in_forward_corridor(recipient_pos, recipient_vel, r.entry.pos);
                    let tier = classify_global_lod(d, r.speed_mps, r.critical, in_corr);
                    // When Mirror is already receiving full-kinematic Tier 0/1 Pop*Batch streams, skip duplicate Tier 0/1 compact deltas.
                    if mirror_full_kinematics && tier.uses_full_kinematics() {
                        continue;
                    }
                    let elapsed = now_ms.saturating_sub(sent.last_sent_ms);
                    let period = tier.update_period_ms().max(1);
                    if elapsed < period {
                        continue;
                    }
                    let moved = dist_xy(sent.last_pos, r.entry.pos);
                    let changed = r.entry.flags != sent.last_flags
                        || r.entry.owner_id != sent.owner_id
                        || r.entry.entity_gen != sent.entity_gen;
                    let keepalive = elapsed >= tier.keepalive_ms();
                    if !changed && !keepalive && moved < tier.min_move_delta_m() {
                        continue;
                    }
                    let debt = elapsed as f64 / period as f64;
                    due.push((
                        debt,
                        tier.as_u8(),
                        GlobalPopDelta {
                            net_id: id,
                            entity_gen: r.entry.entity_gen,
                            owner_id: r.entry.owner_id,
                            tier: tier.as_u8(),
                            flags: r.entry.flags,
                            pos: r.entry.pos,
                            heading: r.entry.heading,
                            speed_q: pack_speed_q(r.speed_mps),
                        },
                    ));
                }
                if due.is_empty() {
                    continue;
                }
                due.sort_by(|a, b| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.2.net_id.cmp(&b.2.net_id))
                });
                let max_entries = MAX_GLOBAL_DELTA_DGRAMS_PER_TICK * MAX_GLOBAL_DELTA_ENTRIES;
                let selected: Vec<GlobalPopDelta> = due.into_iter().take(max_entries).map(|(_, _, d)| d).collect();
                for msg in pop_global_delta_batches(sync_epoch, is_veh, total_peds, total_vehs, &selected) {
                    let n = match &msg {
                        UnreliableMsg::PopGlobalDelta { deltas, .. } => deltas.len(),
                        _ => 0,
                    };
                    let cost = est_delta_bytes(n);
                    if !rec.steady_bucket.try_spend(cost) {
                        break;
                    }
                    if let UnreliableMsg::PopGlobalDelta { ref deltas, .. } = msg {
                        let target_known = if is_veh { &mut rec.known_vehs } else { &mut rec.known_peds };
                        for d in deltas {
                            target_known.insert(
                                d.net_id,
                                SentState {
                                    entity_gen: d.entity_gen,
                                    owner_id: d.owner_id,
                                    last_pos: d.pos,
                                    last_flags: d.flags,
                                    last_sent_ms: now_ms,
                                },
                            );
                        }
                    }
                    out.unreliable.push(msg);
                    out.est_bytes = out.est_bytes.saturating_add(cost);
                }
            }
        }

        // 5. Lightweight 1 Hz authoritative totals heartbeat (`~38 B/s` only when completely quiet)
        //    so even if the final UDP live-birth datagram dropped while all entities are stationary,
        //    the client still observes exact `(server_total_peds, server_total_vehs)` and self-heals.
        if !out.unreliable.is_empty() || !out.reliable_despawns.is_empty() {
            rec.last_totals_sent_ms = now_ms;
        } else if !rec.catchup_in_progress()
            && (total_peds > 0 || total_vehs > 0)
            && now_ms.saturating_sub(rec.last_totals_sent_ms) >= 1_000
        {
            let cost = est_delta_bytes(0);
            if rec.steady_bucket.try_spend(cost) {
                rec.last_totals_sent_ms = now_ms;
                out.unreliable.push(UnreliableMsg::PopGlobalDelta {
                    sync_epoch,
                    is_veh: true,
                    server_total_peds: total_peds,
                    server_total_vehs: total_vehs,
                    deltas: Vec::new(),
                });
                out.est_bytes = out.est_bytes.saturating_add(cost);
            }
        }

        rec.tx_bytes_total = rec.tx_bytes_total.saturating_add(u64::from(out.est_bytes));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::{PopPedKind, PopVehKind, VehicleKind, pop_despawn_reason, vflag};

    fn mk_veh(id: u16, egen: u16, owner: u8, x: f32) -> GlobalPopEntry {
        GlobalPopEntry {
            net_id: id,
            entity_gen: egen,
            owner_id: owner,
            kind: PopVehKind::Ambient as u8,
            sub_kind: VehicleKind::Ground as u8,
            pop_type: 2,
            flags: vflag::ENGINE_ON,
            model_hash: 0xbeef_0000 + u64::from(id),
            veh_net_id: 0,
            pos: [x, 0.0, 5.0],
            heading: 0.0,
        }
    }

    fn mk_ped(id: u16, egen: u16, owner: u8, x: f32) -> GlobalPopEntry {
        GlobalPopEntry {
            net_id: id,
            entity_gen: egen,
            owner_id: owner,
            kind: PopPedKind::Ambient as u8,
            sub_kind: 0,
            pop_type: 0,
            flags: 0,
            model_hash: 0xcafe_0000 + u64::from(id),
            veh_net_id: 0,
            pos: [x, 5.0, 5.0],
            heading: 0.0,
        }
    }

    #[test]
    fn four_km_separated_peers_with_1640_entities_sync_100pct_globally_under_byte_budget() {
        let mut dir = GlobalPopDirectory::new(1);
        let peer_pos = [[0.0, 0.0, 5.0], [2_000.0, 0.0, 5.0], [3_500.0, 0.0, 5.0], [5_000.0, 0.0, 5.0]];
        // Register 800 peds + 840 vehicles = 1,640 active entities across 4 km-separated owners
        // (surpassing BOTH 640 ped and 768 vehicle IPC caps!).
        for (o, pos) in peer_pos.iter().enumerate() {
            let owner = (o + 1) as u8;
            let base_x = pos[0];
            for i in 0..200u16 {
                let id = (o as u16) * 200 + i + 1;
                dir.upsert_ped(mk_ped(id, 1, owner, base_x + f32::from(i)), 1.5, i == 0, 1_000);
            }
            for i in 0..210u16 {
                let id = (o as u16) * 210 + i + 1;
                dir.upsert_veh(mk_veh(id, 1, owner, base_x + f32::from(i)), 10.0, i == 0, 1_000);
            }
        }
        assert_eq!(dir.ped_count(), 800);
        assert_eq!(dir.veh_count(), 840);

        for (o, &pos) in peer_pos.iter().enumerate() {
            dir.attach_recipient((o + 1) as u8, pos, 1_000);
        }

        // Pump 33 ms ticks for 2.5 s -> ALL 4 recipients (Owners & Solo) MUST reach 100% parity (800p/840v)
        // while staying strictly inside the catch-up byte budget!
        let mut recv_peds: [BTreeSet<u16>; 4] = Default::default();
        let mut recv_vehs: [BTreeSet<u16>; 4] = Default::default();
        for step in 0..80u64 {
            let now = 1_000 + step * 33;
            for o in 0..4usize {
                let out = dir.plan_peer_tick((o + 1) as u8, peer_pos[o], [0.0; 3], false, now);
                for msg in out.unreliable {
                    if let UnreliableMsg::PopGlobalPage { is_veh, entries, .. } = msg {
                        for e in entries {
                            if is_veh {
                                recv_vehs[o].insert(e.net_id);
                            } else {
                                recv_peds[o].insert(e.net_id);
                            }
                        }
                    }
                }
            }
        }
        for o in 0..4usize {
            assert_eq!(recv_peds[o].len(), 800, "peer #{} must cache 100% of 800 global peds", o + 1);
            assert_eq!(recv_vehs[o].len(), 840, "peer #{} must cache 100% of 840 global vehs", o + 1);
            // Total bytes over 2.6 s must stay strictly bounded (~65 KB catch-up + small steady deltas).
            let tx_kb = dir.recipient_tx_bytes((o + 1) as u8) as f64 / 1024.0;
            assert!(tx_kb < 180.0, "peer #{} catch-up+steady {} KB exceeded budget", o + 1, tx_kb);
        }

        // Active-only retirement: removing an entity sends generation-fenced PopGlobalDespawn to ALL 4 peers.
        assert!(dir.remove_veh(42, pop_despawn_reason::EXPLICIT_OWNER));
        assert_eq!(dir.veh_count(), 839);
        for (o, &pos) in peer_pos.iter().enumerate() {
            let out = dir.plan_peer_tick((o + 1) as u8, pos, [0.0; 3], false, 4_000);
            let saw_42 = out.reliable_despawns.iter().any(|m| {
                matches!(m, ReliableMsg::PopGlobalDespawn { vehicles, .. } if vehicles.contains(&(42, 1)))
            });
            assert!(saw_42, "peer #{} must receive generation-fenced PopGlobalDespawn for (42, gen=1)", o + 1);
        }
    }

    #[test]
    fn missing_page_sync_req_retransmits_only_requested_pages() {
        let mut dir = GlobalPopDirectory::new(2);
        for id in 1..=100u16 {
            dir.upsert_veh(mk_veh(id, 3, 1, f32::from(id) * 10.0), 0.0, false, 100);
        }
        dir.attach_recipient(2, [0.0; 3], 100);
        // Drain initial 4 vehicle pages + 1 empty ped page.
        let mut snap_seq = 0u16;
        for step in 0..10u64 {
            let out = dir.plan_peer_tick(2, [0.0; 3], [0.0; 3], false, 100 + step * 50);
            for m in out.unreliable {
                if let UnreliableMsg::PopGlobalPage { snapshot_seq, .. } = m {
                    snap_seq = snapshot_seq;
                }
            }
        }
        assert_ne!(snap_seq, 0);

        // Client reports vehicle page #2 was dropped under packet loss.
        dir.handle_sync_req(2, [0.0; 3], 2, snap_seq, false, &[], &[2], 700);
        let out = dir.plan_peer_tick(2, [0.0; 3], [0.0; 3], false, 750);
        let resent_pages: Vec<u16> = out
            .unreliable
            .iter()
            .filter_map(|m| match m {
                UnreliableMsg::PopGlobalPage { is_veh: true, page_idx, .. } => Some(*page_idx),
                _ => None,
            })
            .collect();
        assert_eq!(resent_pages, vec![2], "must retransmit ONLY the missing vehicle page #2");
    }
}
