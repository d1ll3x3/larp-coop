//! Pure deterministic Full-Population scheduling, tiering, and fragmented manifest assembly.
//!
//! Shared by `coop-client` (Owner uplink) and `coop-server` (`ZoneAuthority` per-recipient
//! downlink) so both ends enforce identical proximity/priority tiers, bounded per-tick
//! datagram budgets, zero-starvation rotation, and loss-resilient full-pool presence tracking.

use std::collections::{HashMap, HashSet};

use crate::{MAX_POP_MANIFEST_CHUNKS, PopPedKind, PopVehKind, pop_pflag, vflag};

/// Maximum unreliable vehicle datagrams emitted per `66 ms` tick per link/recipient.
pub const MAX_POP_VEH_DATAGRAMS_PER_TICK: usize = 3;
/// Maximum unreliable pedestrian datagrams emitted per `66 ms` tick per link/recipient.
pub const MAX_POP_PED_DATAGRAMS_PER_TICK: usize = 3;
/// Maximum entity body bytes per `PopPedBatch` / `PopVehBatch` datagram so that
/// `SEAL_HEADER(12) + SEAL_TAG(16) + BATCH_HDR(11) + body <= MAX_POP_DATAGRAM_BYTES(1050)`.
pub const MAX_POP_BATCH_BODY_BYTES: usize = 1050 - 28 - 11;

/// 4-tier proximity and gameplay-importance update schedule for world population entities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum PopTier {
    /// `<= 35 m`, Police, Mission, Combat, fast vehicle `<= 60 m`, or discrete state edge (`10 Hz`).
    Tier0 = 0,
    /// Moving entities at `35..85 m` (`4 Hz`).
    Tier1 = 1,
    /// Moving entities at `85..160 m` or idle standing peds `35..85 m` (`2 Hz`).
    Tier2 = 2,
    /// Empty parked vehicles `> 35 m`, passive seated occupants `> 35 m`, or far stationary (`0.5 Hz`).
    #[default]
    Tier3 = 3,
}

impl PopTier {
    pub const fn from_u8(v: u8) -> PopTier {
        match v {
            0 => PopTier::Tier0,
            1 => PopTier::Tier1,
            2 => PopTier::Tier2,
            _ => PopTier::Tier3,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Target kinematics refresh period (ms) for this tier.
    pub const fn period_ms(self) -> u64 {
        match self {
            PopTier::Tier0 => 100,
            PopTier::Tier1 => 250,
            PopTier::Tier2 => 500,
            PopTier::Tier3 => 2_000,
        }
    }

    /// Adaptive guest dead-reckoning horizon (ms) matched to this tier's cadence.
    pub const fn coast_ms(self) -> f64 {
        match self {
            PopTier::Tier0 | PopTier::Tier1 => 240.0,
            PopTier::Tier2 => 520.0,
            PopTier::Tier3 => 0.0,
        }
    }
}

/// Classifies one world vehicle into a [`PopTier`] using the nearest anchor distance (`m`),
/// current linear speed (`m/s`), entity kind, vehicle flags, and discrete-edge status.
pub fn classify_veh_tier(min_dist_m: f32, speed_mps: f32, kind: PopVehKind, flags: u16, discrete_edge: bool) -> PopTier {
    let dist = if min_dist_m.is_finite() { min_dist_m.max(0.0) } else { f32::MAX };
    let speed = if speed_mps.is_finite() { speed_mps.max(0.0) } else { 0.0 };
    if discrete_edge
        || dist <= 35.0
        || kind == PopVehKind::Police
        || kind == PopVehKind::MissionLocked
        || (flags & (vflag::POLICE_UNIT | vflag::SIRENS | vflag::MISSION_LOCKED)) != 0
        || (speed >= 10.0 && dist <= 60.0)
    {
        return PopTier::Tier0;
    }
    if dist <= 85.0 && speed >= 0.25 {
        return PopTier::Tier1;
    }
    if (dist <= 160.0 && speed >= 0.25) || (dist <= 85.0 && (flags & vflag::ENGINE_ON) != 0) {
        return PopTier::Tier2;
    }
    PopTier::Tier3
}

/// Classifies one world pedestrian into a [`PopTier`] using the nearest anchor distance (`m`),
/// current linear speed (`m/s`), entity kind, ped flags, and discrete-edge status.
pub fn classify_ped_tier(min_dist_m: f32, speed_mps: f32, kind: PopPedKind, flags: u16, discrete_edge: bool) -> PopTier {
    let dist = if min_dist_m.is_finite() { min_dist_m.max(0.0) } else { f32::MAX };
    let speed = if speed_mps.is_finite() { speed_mps.max(0.0) } else { 0.0 };
    if discrete_edge
        || dist <= 35.0
        || kind == PopPedKind::Police
        || kind == PopPedKind::MissionHostile
        || kind == PopPedKind::Combat
        || (flags & (pop_pflag::COMBAT | pop_pflag::FLEEING | pop_pflag::RAGDOLL | pop_pflag::DEAD | pop_pflag::MISSION_FRIENDLY)) != 0
    {
        return PopTier::Tier0;
    }
    // Passive seated occupants outside 35 m ride their parent vehicle and only need low-rate heartbeats.
    if (flags & pop_pflag::IN_VEH) != 0 {
        return PopTier::Tier3;
    }
    if dist <= 85.0 && speed >= 0.25 {
        return PopTier::Tier1;
    }
    if (dist <= 160.0 && speed >= 0.25) || dist <= 85.0 {
        return PopTier::Tier2;
    }
    PopTier::Tier3
}

/// One candidate entity considered for transmission during the current tick.
#[derive(Debug, Clone, Copy)]
pub struct RotationCandidate {
    pub net_id: u16,
    pub tier: PopTier,
    pub dist_m: f32,
    /// True when the entity requires immediate delivery (discrete state edge, model keyframe, etc.).
    pub urgent: bool,
    /// Exact encoded wire size (bytes) of this entity in a `PopPedBatch` / `PopVehBatch`.
    pub est_bytes: usize,
}

/// Fast redundant birth re-confirmation interval (ms) for newly tracked entities so a single
/// lost initial UDP birth datagram recovers in ~250 ms instead of waiting a full 2,000 ms Tier-3 turn.
pub const BIRTH_RECONFIRM_MS: u64 = 250;

/// Weighted Deficit Round-Robin scheduler for world population batches.
///
/// Guarantees:
/// - Hard per-tick datagram and byte bounds (no UDP bursts or MTU overflow).
/// - Strict proximity and gameplay priority (`Tier0` Police/Combat/Near first).
/// - Fast 2x birth confirmation (`BIRTH_RECONFIRM_MS`) for newly added entities with zero
///   steady-state bandwidth overhead.
/// - Zero starvation: overdue entities accumulate monotonic `elapsed / period` debt and
///   are eventually guaranteed a turn regardless of pool size (`140`, `320`, or `768`).
#[derive(Debug, Default, Clone)]
pub struct PopRotationScheduler {
    last_sent_ms: HashMap<u16, (u64, u8)>,
    turns_total: u32,
}

impl PopRotationScheduler {
    pub fn new() -> PopRotationScheduler {
        PopRotationScheduler::default()
    }

    /// Selects an ordered subset of `candidates` fitting within `max_datagrams` MTU-bounded
    /// datagrams and advances `last_sent_ms` for every selected entity.
    pub fn select_batch(
        &mut self,
        now_ms: u64,
        candidates: &[RotationCandidate],
        max_datagrams: usize,
        max_entities_per_datagram: usize,
        max_body_bytes_per_datagram: usize,
    ) -> Vec<u16> {
        if max_datagrams == 0 || max_entities_per_datagram == 0 || max_body_bytes_per_datagram == 0 || candidates.is_empty() {
            return Vec::new();
        }

        // Priority bucket ordering (lower bucket index = dispatched earlier):
        //   0: Discrete-edge urgent on an already-tracked entity.
        // Priority buckets (strictly starvation-free across all budgets & packet loss):
        //   0: Urgent discrete state edge (sirens, combat, death, generation/model change).
        //   1: Never-sent entity (initial census registration, sorted by tier ASC, dist ASC, net_id ASC).
        //   2: Unconfirmed birth (`sends < 2 && elapsed >= eff_period`), ensuring 100% of entities
        //      complete their 2x loss-recovery confirmation before steady refreshes consume budget.
        //   3: Steady-state due entity (`sends >= 2 && elapsed >= period`), competing purely by
        //      WDRR `debt = elapsed / period` so every tier scales proportionally with zero starvation.
        struct DueItem<'a> {
            cand: &'a RotationCandidate,
            bucket: u8,
            debt: f64,
        }

        let mut due: Vec<DueItem<'_>> = Vec::with_capacity(candidates.len());
        for cand in candidates {
            if cand.net_id == 0 {
                continue;
            }
            let period = cand.tier.period_ms().max(1);
            match self.last_sent_ms.get(&cand.net_id).copied() {
                None => {
                    due.push(DueItem { cand, bucket: 1, debt: f64::INFINITY });
                }
                Some((prev, sends)) => {
                    let eff_period = if sends < 2 {
                        period.min(BIRTH_RECONFIRM_MS)
                    } else {
                        period
                    };
                    let elapsed = now_ms.saturating_sub(prev);
                    let debt = elapsed as f64 / eff_period as f64;
                    if cand.urgent {
                        due.push(DueItem { cand, bucket: 0, debt });
                    } else if sends < 2 && elapsed >= eff_period {
                        due.push(DueItem { cand, bucket: 2, debt });
                    } else if sends >= 2 && elapsed >= period {
                        due.push(DueItem { cand, bucket: 3, debt });
                    }
                }
            }
        }

        if due.is_empty() {
            return Vec::new();
        }

        due.sort_by(|a, b| {
            a.bucket
                .cmp(&b.bucket)
                .then_with(|| match a.bucket {
                    // For never-sent census registration, strictly register nearest & highest-priority first!
                    1 => a
                        .cand
                        .tier
                        .cmp(&b.cand.tier)
                        .then_with(|| a.cand.dist_m.total_cmp(&b.cand.dist_m))
                        .then_with(|| a.cand.net_id.cmp(&b.cand.net_id)),
                    // For urgent discrete edges, Tier0 & closest first, then debt.
                    0 => a
                        .cand
                        .tier
                        .cmp(&b.cand.tier)
                        .then_with(|| b.debt.total_cmp(&a.debt))
                        .then_with(|| a.cand.dist_m.total_cmp(&b.cand.dist_m))
                        .then_with(|| a.cand.net_id.cmp(&b.cand.net_id)),
                    // For birth reconfirms & steady updates, highest relative debt first (WDRR).
                    _ => b
                        .debt
                        .total_cmp(&a.debt)
                        .then_with(|| a.cand.tier.cmp(&b.cand.tier))
                        .then_with(|| a.cand.dist_m.total_cmp(&b.cand.dist_m))
                        .then_with(|| a.cand.net_id.cmp(&b.cand.net_id)),
                })
        });

        let mut selected = Vec::new();
        let mut datagrams_used = 1usize;
        let mut cur_entities = 0usize;
        let mut cur_bytes = 0usize;

        for item in due {
            let sz = item.cand.est_bytes.max(1).min(max_body_bytes_per_datagram);
            let fits_cur = cur_entities < max_entities_per_datagram && cur_bytes + sz <= max_body_bytes_per_datagram;
            if !fits_cur {
                if datagrams_used >= max_datagrams {
                    continue;
                }
                datagrams_used += 1;
                cur_entities = 0;
                cur_bytes = 0;
            }
            cur_entities += 1;
            cur_bytes += sz;
            selected.push(item.cand.net_id);
            let prev_sends = self.last_sent_ms.get(&item.cand.net_id).map_or(0, |&(_, c)| c);
            self.last_sent_ms.insert(item.cand.net_id, (now_ms, prev_sends.saturating_add(1).min(2)));
        }

        self.turns_total = self.turns_total.saturating_add(selected.len() as u32);
        selected
    }

    /// Records that `net_id` was transmitted at `now_ms` (e.g., via an out-of-band path).
    pub fn mark_sent(&mut self, net_id: u16, now_ms: u64) {
        let prev_sends = self.last_sent_ms.get(&net_id).map_or(0, |&(_, c)| c);
        self.last_sent_ms.insert(net_id, (now_ms, prev_sends.saturating_add(1).min(2)));
    }

    /// Returns `true` while `net_id` has not yet completed its 2x initial birth confirmation
    /// (callers should include `model_hash` on both the initial send and the fast re-confirm).
    pub fn needs_birth_reconfirm(&self, net_id: u16) -> bool {
        self.last_sent_ms.get(&net_id).is_none_or(|&(_, c)| c < 2)
    }

    /// Removes timing state for a retired entity.
    pub fn remove(&mut self, net_id: u16) {
        self.last_sent_ms.remove(&net_id);
    }

    /// Drops timing entries not present in `active_ids`.
    pub fn prune_absent(&mut self, active_ids: &HashSet<u16>) {
        self.last_sent_ms.retain(|id, _| active_ids.contains(id));
    }

    /// Clears all scheduler state (e.g., on cell handover or disconnect).
    pub fn clear(&mut self) {
        self.last_sent_ms.clear();
    }

    /// Whether `net_id` has ever been scheduled at least once.
    pub fn has_sent(&self, net_id: u16) -> bool {
        self.last_sent_ms.contains_key(&net_id)
    }

    /// Cumulative entity turns scheduled across the session.
    pub fn turns_total(&self) -> u32 {
        self.turns_total
    }
}

/// Outcome of feeding one `PopPresenceManifest` fragment into [`ManifestAssembler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestIngest {
    /// Stale epoch, stale sequence, invalid chunk indices, or duplicate fragment.
    Ignored,
    /// Valid fragment accepted, awaiting remaining chunks of this manifest.
    Partial,
    /// All `chunk_count` fragments of this `manifest_seq` arrived; returns the complete census list.
    Complete(Vec<(u16, u16)>),
}

/// Reassembles fragmented `PopPresenceManifest` datagrams (`1..=8` chunks, up to `1,760` entities)
/// without ever triggering false missing-entity expiries when an individual chunk is lost.
#[derive(Debug, Default, Clone)]
pub struct ManifestAssembler {
    epoch: u32,
    has_seq: bool,
    pending_seq: u16,
    expected_chunks: u8,
    received_mask: u8,
    completed: bool,
    entries: Vec<(u16, u16)>,
    completed_count: u64,
}

impl ManifestAssembler {
    pub fn new() -> ManifestAssembler {
        ManifestAssembler::default()
    }

    pub fn clear(&mut self) {
        self.epoch = 0;
        self.has_seq = false;
        self.pending_seq = 0;
        self.expected_chunks = 0;
        self.received_mask = 0;
        self.completed = false;
        self.entries.clear();
    }

    pub fn completed_count(&self) -> u64 {
        self.completed_count
    }

    /// Feeds one validated `PopPresenceManifest` fragment into the assembler.
    pub fn ingest(
        &mut self,
        pop_epoch: u32,
        manifest_seq: u16,
        chunk_idx: u8,
        chunk_count: u8,
        entries: &[(u16, u16)],
    ) -> ManifestIngest {
        if chunk_count == 0
            || usize::from(chunk_count) > MAX_POP_MANIFEST_CHUNKS
            || chunk_idx >= chunk_count
        {
            return ManifestIngest::Ignored;
        }
        // Epoch fence: ignore stale epochs; reset on newer epoch.
        if self.has_seq && pop_epoch < self.epoch {
            return ManifestIngest::Ignored;
        }
        if !self.has_seq || pop_epoch > self.epoch {
            self.epoch = pop_epoch;
            self.has_seq = true;
            self.pending_seq = manifest_seq;
            self.expected_chunks = chunk_count;
            self.received_mask = 0;
            self.completed = false;
            self.entries.clear();
        } else if manifest_seq != self.pending_seq {
            let delta = manifest_seq.wrapping_sub(self.pending_seq);
            if delta == 0 || delta >= 32_768 {
                // Older sequence arriving late.
                return ManifestIngest::Ignored;
            }
            // Newer manifest started: abandon any incomplete prior manifest cleanly
            // (never falsely expiring entities because a prior chunk was dropped!).
            self.pending_seq = manifest_seq;
            self.expected_chunks = chunk_count;
            self.received_mask = 0;
            self.completed = false;
            self.entries.clear();
        } else if self.completed || self.expected_chunks != chunk_count {
            return ManifestIngest::Ignored;
        }

        let bit = 1u8 << chunk_idx;
        if self.received_mask & bit != 0 {
            return ManifestIngest::Ignored;
        }
        self.received_mask |= bit;
        self.entries.extend_from_slice(entries);

        let full_mask = ((1u16 << self.expected_chunks) - 1) as u8;
        if self.received_mask == full_mask {
            self.completed = true;
            self.completed_count = self.completed_count.saturating_add(1);
            let out = std::mem::take(&mut self.entries);
            ManifestIngest::Complete(out)
        } else {
            ManifestIngest::Partial
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_classification_prioritizes_police_combat_mission_and_proximity() {
        assert_eq!(classify_veh_tier(120.0, 0.0, PopVehKind::Police, vflag::POLICE_UNIT, false), PopTier::Tier0);
        assert_eq!(classify_veh_tier(140.0, 0.0, PopVehKind::Ambient, vflag::SIRENS, false), PopTier::Tier0);
        assert_eq!(classify_veh_tier(55.0, 15.0, PopVehKind::Ambient, vflag::ENGINE_ON, false), PopTier::Tier0);
        assert_eq!(classify_veh_tier(60.0, 5.0, PopVehKind::Ambient, vflag::ENGINE_ON, false), PopTier::Tier1);
        assert_eq!(classify_veh_tier(110.0, 5.0, PopVehKind::Ambient, vflag::ENGINE_ON, false), PopTier::Tier2);
        assert_eq!(classify_veh_tier(60.0, 0.0, PopVehKind::Ambient, 0, false), PopTier::Tier3);
        assert_eq!(classify_veh_tier(110.0, 0.0, PopVehKind::Ambient, 0, true), PopTier::Tier0);

        assert_eq!(classify_ped_tier(130.0, 0.0, PopPedKind::Police, 0, false), PopTier::Tier0);
        assert_eq!(classify_ped_tier(120.0, 0.0, PopPedKind::Ambient, pop_pflag::COMBAT, false), PopTier::Tier0);
        assert_eq!(classify_ped_tier(50.0, 1.5, PopPedKind::Ambient, pop_pflag::IN_VEH, false), PopTier::Tier3);
        assert_eq!(classify_ped_tier(20.0, 1.5, PopPedKind::Ambient, pop_pflag::IN_VEH, false), PopTier::Tier0);
        assert_eq!(classify_ped_tier(60.0, 1.5, PopPedKind::Ambient, 0, false), PopTier::Tier1);
        assert_eq!(classify_ped_tier(60.0, 0.0, PopPedKind::Ambient, 0, false), PopTier::Tier2);
        assert_eq!(classify_ped_tier(120.0, 0.0, PopPedKind::Ambient, 0, false), PopTier::Tier3);
    }

    #[test]
    fn rotation_scheduler_registers_all_700_entities_nearest_first_with_zero_starvation() {
        let mut sched = PopRotationScheduler::new();
        // 700 vehicles across all 4 tiers, with 10 police cars mixed at the back of the slice.
        let mut cands = Vec::with_capacity(700);
        for i in 1..=700u16 {
            let (tier, dist) = if i > 690 {
                (PopTier::Tier0, 90.0)
            } else if i <= 40 {
                (PopTier::Tier0, f32::from(i) * 0.8)
            } else if i <= 180 {
                (PopTier::Tier1, 35.0 + f32::from(i - 40) * 0.35)
            } else if i <= 400 {
                (PopTier::Tier2, 85.0 + f32::from(i - 180) * 0.3)
            } else {
                (PopTier::Tier3, 120.0 + f32::from(i - 400) * 0.1)
            };
            cands.push(RotationCandidate { net_id: i, tier, dist_m: dist, urgent: false, est_bytes: 41 });
        }

        let mut seen: HashMap<u16, u32> = HashMap::new();
        let mut first_tick_ids = Vec::new();
        // Simulate 5 seconds at 15 Hz (66 ms/tick) with hard cap 3 datagrams/tick.
        // Initial sends are 41 B keyframes; steady-state deltas are 33 B.
        for tick in 0..76u64 {
            let now = tick * 66;
            for c in &mut cands {
                c.est_bytes = if sched.has_sent(c.net_id) { 33 } else { 41 };
            }
            let picked = sched.select_batch(now, &cands, MAX_POP_VEH_DATAGRAMS_PER_TICK, 32, MAX_POP_BATCH_BODY_BYTES);
            // Each datagram holds at most floor(1011 / 33) = 30 delta vehicles -> <= 90 vehicles/tick.
            assert!(picked.len() <= 90, "tick {tick} exceeded hard 3-datagram budget: {}", picked.len());
            if tick == 0 {
                first_tick_ids = picked.clone();
            }
            for id in picked {
                *seen.entry(id).or_insert(0) += 1;
            }
        }

        // Tick 0 MUST include all 50 Tier-0 entities (1..=40 + 691..=700) before Tier-3 parked cars!
        for id in (1..=40u16).chain(691..=700u16) {
            assert!(first_tick_ids.contains(&id), "Tier-0 entity {id} missed tick 0");
        }
        // Within 5 seconds, ALL 700 entities must have been transmitted at least twice (zero starvation!).
        assert_eq!(seen.len(), 700, "all 700 entities must be scheduled");
        let min_tier0 = (1..=40u16).map(|id| seen[&id]).min().unwrap();
        let max_tier3 = (401..=690u16).map(|id| seen[&id]).max().unwrap();
        assert!(min_tier0 > max_tier3 * 4, "Tier-0 ({min_tier0}) must update much more frequently than Tier-3 ({max_tier3})");
        assert!(seen.values().all(|&c| c >= 2), "no entity may starve over 5 s");
    }

    #[test]
    fn rotation_scheduler_never_starves_birth_reconfirm_under_constrained_solo_budget() {
        let mut sched = PopRotationScheduler::new();
        // 110 Tier-0 vehicles + 100 Tier-2 vehicles under a tight 1-datagram / 250 ms Solo budget.
        let mut cands = Vec::with_capacity(210);
        for i in 1..=210u16 {
            let tier = if i <= 110 { PopTier::Tier0 } else { PopTier::Tier2 };
            cands.push(RotationCandidate { net_id: i, tier, dist_m: f32::from(i) * 0.3, urgent: false, est_bytes: 52 });
        }
        let mut counts: HashMap<u16, u32> = HashMap::new();
        for tick in 0..48u64 {
            let now = tick * 250;
            for id in sched.select_batch(now, &cands, 1, 32, MAX_POP_BATCH_BODY_BYTES) {
                *counts.entry(id).or_insert(0) += 1;
            }
        }
        assert_eq!(counts.len(), 210);
        assert!(
            (111..=210u16).all(|id| counts[&id] >= 2),
            "every Tier-2 birth must reach >= 2 sends (reconfirm) without starving behind Tier-0"
        );
    }

    #[test]
    fn manifest_assembler_handles_4_chunks_loss_reordering_and_epoch_fencing() {
        let mut asm = ManifestAssembler::new();

        // Manifest seq 1 with 4 chunks (768 entries total): lose chunk 2, receive 0, 1, 3.
        assert_eq!(asm.ingest(1, 1, 0, 4, &[(1, 1), (2, 1)]), ManifestIngest::Partial);
        assert_eq!(asm.ingest(1, 1, 3, 4, &[(767, 1), (768, 1)]), ManifestIngest::Partial);
        assert_eq!(asm.ingest(1, 1, 1, 4, &[(221, 1)]), ManifestIngest::Partial);
        // Duplicate chunk ignored.
        assert_eq!(asm.ingest(1, 1, 1, 4, &[(221, 1)]), ManifestIngest::Ignored);
        assert_eq!(asm.completed_count(), 0);

        // Next manifest seq 2 arrives before seq 1 completed -> seq 1 discarded cleanly without completing!
        assert_eq!(asm.ingest(1, 2, 1, 2, &[(10, 2)]), ManifestIngest::Partial);
        // Late chunk of seq 1 ignored.
        assert_eq!(asm.ingest(1, 1, 2, 4, &[(441, 1)]), ManifestIngest::Ignored);
        // Completing chunk 0 of seq 2 produces complete list.
        let done = asm.ingest(1, 2, 0, 2, &[(1, 2), (2, 2)]);
        assert_eq!(done, ManifestIngest::Complete(vec![(10, 2), (1, 2), (2, 2)]));
        assert_eq!(asm.completed_count(), 1);

        // Epoch fence rejects old epoch and resets on newer epoch.
        assert_eq!(asm.ingest(0, 99, 0, 1, &[(5, 1)]), ManifestIngest::Ignored);
        assert_eq!(asm.ingest(2, 1, 0, 1, &[(99, 1)]), ManifestIngest::Complete(vec![(99, 1)]));
        assert_eq!(asm.completed_count(), 2);
    }
}
