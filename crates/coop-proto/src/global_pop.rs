//! Wire `v30` Global Active World Population types, distance-only LOD tiering,
//! and MTU-safe (`<= 1,050 B` sealed) pagination/delta/despawn chunkers.
//!
//! Pure deterministic Rust (zero `unsafe`). Shared by `coop-server` (global active
//! directory + per-recipient paged catch-up & LOD streaming) and `coop-client`
//! (unbounded global authoritative cache + anticipatory Layer-2 IPC projection).
//!
//! Design invariants (`qa/PROPOSED_GLOBAL_WORLD.md` Option A):
//! - **Distance controls detail (LOD cadence & payload compactness) ONLY — NEVER membership.**
//! - Every connected client (`Owner`, `Mirror`, and `Solo`) holds 100% of active
//!   server entities (`> 640` peds / `> 768` vehicles supported natively via `u16`
//!   canonical IDs `1..=65_535` paired with wrap-safe `entity_gen: u16`).
//! - Every entity carries its single authoritative simulating `owner_id` so clients
//!   never double/triple-simulate and never mirror their own locally owned entities.

use crate::{MAX_COORD, PopPedKind, PopVehKind, ReliableMsg, UnreliableMsg, VehicleKind, pop_pflag, vflag};

/// Maximum full [`GlobalPopEntry`] records in one `PopGlobalPage` datagram (`<= 1,032 B` sealed).
pub const MAX_GLOBAL_PAGE_ENTRIES: usize = 26;
/// Maximum compact [`GlobalPopDelta`] records in one `PopGlobalDelta` datagram (`<= 1,013 B` sealed).
pub const MAX_GLOBAL_DELTA_ENTRIES: usize = 39;
/// Maximum missing page indices per kind requested in one `PopGlobalSyncReq` frame.
pub const MAX_GLOBAL_SYNC_REQ_PAGES: usize = 64;
/// Maximum `(net_id, entity_gen)` pairs per kind in one `PopGlobalDespawn` frame (`<= 1,011 B` sealed).
pub const MAX_GLOBAL_DESPAWN_PAIRS: usize = 120;

/// Distance threshold (m) for Tier 0 immediate full-kinematic streaming (`10 Hz`).
pub const GLOBAL_LOD_TIER0_M: f32 = 60.0;
/// Distance threshold (m) for Tier 1 approach/pre-warm full-kinematic streaming (`3–4 Hz`).
pub const GLOBAL_LOD_TIER1_M: f32 = 280.0;
/// Distance threshold (m) for Tier 2 mid-map compact delta streaming (`0.5–1 Hz`).
pub const GLOBAL_LOD_TIER2_M: f32 = 800.0;
/// Anticipatory Layer-2 IPC projection distance (m) for foreign entities while `Solo` or `Owner`,
/// matching `larp-coop-dll`'s `step_foreign_vehicle_preloader` (`<= 450 m`) with zero physical spawns.
pub const GLOBAL_IPC_PREWARM_RANGE_M: f32 = 450.0;

/// 4-tier distance-only LOD cadence for global active population updates.
///
/// Membership is 100% global across all four tiers; only update cadence and
/// displacement suppression thresholds vary with distance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum GlobalLodTier {
    /// `<= 60 m` or critical (`Police`, `Mission`, `Combat`, discrete edge): full kinematics (`10 Hz`).
    Tier0Immediate = 0,
    /// `60..=280 m` (or forward approach corridor): full kinematics (`3–4 Hz`).
    Tier1Corridor = 1,
    /// `280..=800 m`: compact `PopGlobalDelta` (`1 Hz` moving / `10 s` keepalive, `>= 2 m` delta).
    Tier2MidMap = 2,
    /// `> 800 m` (kilometers away): compact `PopGlobalDelta` (`0.2 Hz` / `20 s` keepalive, `>= 20 m` delta).
    #[default]
    Tier3FarMap = 3,
}

impl GlobalLodTier {
    pub const fn from_u8(v: u8) -> GlobalLodTier {
        match v {
            0 => GlobalLodTier::Tier0Immediate,
            1 => GlobalLodTier::Tier1Corridor,
            2 => GlobalLodTier::Tier2MidMap,
            _ => GlobalLodTier::Tier3FarMap,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Minimum interval (ms) between position updates in this LOD tier.
    pub const fn update_period_ms(self) -> u64 {
        match self {
            GlobalLodTier::Tier0Immediate => 100,
            GlobalLodTier::Tier1Corridor => 250,
            GlobalLodTier::Tier2MidMap => 1_000,
            GlobalLodTier::Tier3FarMap => 5_000,
        }
    }

    /// Periodic keepalive interval (ms) when stationary in Tier 2/3.
    pub const fn keepalive_ms(self) -> u64 {
        match self {
            GlobalLodTier::Tier0Immediate => 1_500,
            GlobalLodTier::Tier1Corridor => 2_500,
            GlobalLodTier::Tier2MidMap => 10_000,
            GlobalLodTier::Tier3FarMap => 20_000,
        }
    }

    /// Minimum horizontal displacement (m) before a Tier 2/3 delta triggers ahead of keepalive.
    pub const fn min_move_delta_m(self) -> f32 {
        match self {
            GlobalLodTier::Tier0Immediate => 0.05,
            GlobalLodTier::Tier1Corridor => 0.25,
            GlobalLodTier::Tier2MidMap => 2.0,
            GlobalLodTier::Tier3FarMap => 20.0,
        }
    }

    /// Returns `true` when this tier should receive full-kinematic `PopPedBatch`/`PopVehBatch`
    /// streams (in addition to global identity presence).
    pub const fn uses_full_kinematics(self) -> bool {
        matches!(self, GlobalLodTier::Tier0Immediate | GlobalLodTier::Tier1Corridor)
    }
}

/// Classifies one global entity into its distance-only LOD tier for a specific recipient.
pub fn classify_global_lod(dist_m: f32, speed_mps: f32, critical: bool, in_corridor: bool) -> GlobalLodTier {
    let d = if dist_m.is_finite() { dist_m.max(0.0) } else { f32::MAX };
    let spd = if speed_mps.is_finite() { speed_mps.max(0.0) } else { 0.0 };
    if d <= GLOBAL_LOD_TIER0_M || (critical && d <= GLOBAL_LOD_TIER1_M) || (spd >= 12.0 && d <= 115.0) {
        GlobalLodTier::Tier0Immediate
    } else if d <= GLOBAL_LOD_TIER1_M || (in_corridor && d <= GLOBAL_LOD_TIER1_M + 40.0) {
        GlobalLodTier::Tier1Corridor
    } else if d <= GLOBAL_LOD_TIER2_M {
        GlobalLodTier::Tier2MidMap
    } else {
        GlobalLodTier::Tier3FarMap
    }
}

/// Quantizes horizontal linear speed (`m/s`) into `0.25 m/s` steps (`0..=63.75 m/s`).
#[inline]
pub fn pack_speed_q(speed_mps: f32) -> u8 {
    if !speed_mps.is_finite() || speed_mps <= 0.0 {
        return 0;
    }
    (speed_mps * 4.0).round().clamp(0.0, 255.0) as u8
}

/// Dequantizes a packed speed byte back to `m/s`.
#[inline]
pub fn unpack_speed_q(q: u8) -> f32 {
    f32::from(q) * 0.25
}

/// Full identity + initial pose record carried inside [`UnreliableMsg::PopGlobalPage`] (`38 B` wire).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GlobalPopEntry {
    pub net_id: u16,
    pub entity_gen: u16,
    /// Authoritative simulating owner `player_id` (`1..=255`).
    pub owner_id: u8,
    /// `PopPedKind as u8` (when `!is_veh`) or `PopVehKind as u8` (when `is_veh`).
    pub kind: u8,
    /// `VehicleKind as u8` (when `is_veh`) or `seat as u8` (`i8` cast, when `!is_veh`).
    pub sub_kind: u8,
    /// Raw engine `pop_type` (vehicles) or `0` (peds).
    pub pop_type: u8,
    pub flags: u16,
    pub model_hash: u64,
    /// Parent shared or population vehicle ID for seated peds (`0` for vehicles / on-foot peds).
    pub veh_net_id: u32,
    pub pos: [f32; 3],
    pub heading: f32,
}

impl GlobalPopEntry {
    /// Strict structural validation before accepting from wire.
    pub fn is_valid(&self, is_veh: bool) -> bool {
        if self.net_id == 0
            || self.entity_gen == 0
            || self.owner_id == 0
            || self.model_hash == 0
            || self.pos.iter().any(|c| !c.is_finite() || c.abs() > MAX_COORD)
            || !self.heading.is_finite()
        {
            return false;
        }
        if is_veh {
            PopVehKind::from_u8(self.kind).is_some()
                && VehicleKind::from_u8(self.sub_kind).is_some()
                && (u32::from(self.flags) & !u32::from(vflag::KNOWN)) == 0
        } else {
            PopPedKind::from_u8(self.kind).is_some() && (self.flags & !pop_pflag::KNOWN) == 0
        }
    }
}

/// Compact pose + state delta carried inside [`UnreliableMsg::PopGlobalDelta`] (`25 B` wire).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GlobalPopDelta {
    pub net_id: u16,
    pub entity_gen: u16,
    pub owner_id: u8,
    pub tier: u8,
    pub flags: u16,
    pub pos: [f32; 3],
    pub heading: f32,
    /// Quantized horizontal speed (`0.25 m/s` steps, via [`pack_speed_q`]).
    pub speed_q: u8,
}

impl GlobalPopDelta {
    pub fn is_valid(&self, is_veh: bool) -> bool {
        if self.net_id == 0
            || self.entity_gen == 0
            || self.owner_id == 0
            || self.tier > 3
            || self.pos.iter().any(|c| !c.is_finite() || c.abs() > MAX_COORD)
            || !self.heading.is_finite()
        {
            return false;
        }
        if is_veh {
            (u32::from(self.flags) & !u32::from(vflag::KNOWN)) == 0
        } else {
            (self.flags & !pop_pflag::KNOWN) == 0
        }
    }
}

/// Packs a slice of [`GlobalPopEntry`] records into numbered `PopGlobalPage` datagrams
/// (`<= MAX_GLOBAL_PAGE_ENTRIES` per page, each sealed strictly `<= 1,050 B`).
///
/// When `snapshot_seq != 0` and `entries` is empty, emits a single empty page (`page_idx = 0`,
/// `page_count = 1`) so the receiver can explicitly mark an empty snapshot complete.
/// When `snapshot_seq == 0` (live incremental births), returns an empty `Vec` if `entries` is empty.
pub fn pop_global_pages(
    sync_epoch: u32,
    snapshot_seq: u16,
    is_veh: bool,
    server_total_peds: u16,
    server_total_vehs: u16,
    entries: &[GlobalPopEntry],
) -> Vec<UnreliableMsg> {
    if entries.is_empty() {
        if snapshot_seq == 0 {
            return Vec::new();
        }
        return vec![UnreliableMsg::PopGlobalPage {
            sync_epoch,
            snapshot_seq,
            is_veh,
            page_idx: 0,
            page_count: 1,
            server_total_peds,
            server_total_vehs,
            entries: Vec::new(),
        }];
    }
    let chunks: Vec<&[GlobalPopEntry]> = entries.chunks(MAX_GLOBAL_PAGE_ENTRIES).collect();
    let page_count = if snapshot_seq == 0 {
        0
    } else {
        chunks.len().min(usize::from(u16::MAX)) as u16
    };
    chunks
        .into_iter()
        .take(usize::from(u16::MAX))
        .enumerate()
        .map(|(idx, slice)| UnreliableMsg::PopGlobalPage {
            sync_epoch,
            snapshot_seq,
            is_veh,
            page_idx: if snapshot_seq == 0 { 0 } else { idx as u16 },
            page_count,
            server_total_peds,
            server_total_vehs,
            entries: slice.to_vec(),
        })
        .collect()
}

/// Packs [`GlobalPopDelta`] records into MTU-safe `PopGlobalDelta` datagrams (`<= 1,050 B` sealed).
pub fn pop_global_delta_batches(
    sync_epoch: u32,
    is_veh: bool,
    server_total_peds: u16,
    server_total_vehs: u16,
    deltas: &[GlobalPopDelta],
) -> Vec<UnreliableMsg> {
    if deltas.is_empty() {
        return Vec::new();
    }
    deltas
        .chunks(MAX_GLOBAL_DELTA_ENTRIES)
        .map(|slice| UnreliableMsg::PopGlobalDelta {
            sync_epoch,
            is_veh,
            server_total_peds,
            server_total_vehs,
            deltas: slice.to_vec(),
        })
        .collect()
}

/// Splits arbitrary-length generation-fenced `(net_id, entity_gen)` retirement lists
/// into MTU-safe `ReliableMsg::PopGlobalDespawn` frames (`<= 120` pairs per kind).
pub fn pop_global_despawn_chunks(
    sync_epoch: u32,
    reason: u8,
    server_total_peds: u16,
    server_total_vehs: u16,
    peds: &[(u16, u16)],
    vehicles: &[(u16, u16)],
) -> Vec<ReliableMsg> {
    if peds.is_empty() && vehicles.is_empty() {
        return Vec::new();
    }
    let p_chunks: Vec<&[(u16, u16)]> = peds.chunks(MAX_GLOBAL_DESPAWN_PAIRS).collect();
    let v_chunks: Vec<&[(u16, u16)]> = vehicles.chunks(MAX_GLOBAL_DESPAWN_PAIRS).collect();
    let frames = p_chunks.len().max(v_chunks.len());
    let mut out = Vec::with_capacity(frames);
    for i in 0..frames {
        out.push(ReliableMsg::PopGlobalDespawn {
            sync_epoch,
            reason,
            server_total_peds,
            server_total_vehs,
            peds: p_chunks.get(i).map_or_else(Vec::new, |s| s.to_vec()),
            vehicles: v_chunks.get(i).map_or_else(Vec::new, |s| s.to_vec()),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Key, MAX_POP_DATAGRAM_BYTES, Packet, ReliableChannel, open_packet, seal_reliable, seal_unreliable};

    #[test]
    fn global_lod_classifies_by_distance_corridor_and_critical_flags_without_filtering_membership() {
        assert_eq!(classify_global_lod(20.0, 0.0, false, false), GlobalLodTier::Tier0Immediate);
        assert_eq!(classify_global_lod(220.0, 0.0, true, false), GlobalLodTier::Tier0Immediate);
        assert_eq!(classify_global_lod(110.0, 15.0, false, false), GlobalLodTier::Tier0Immediate);
        assert_eq!(classify_global_lod(200.0, 3.0, false, false), GlobalLodTier::Tier1Corridor);
        assert_eq!(classify_global_lod(310.0, 5.0, false, true), GlobalLodTier::Tier1Corridor);
        assert_eq!(classify_global_lod(500.0, 5.0, false, false), GlobalLodTier::Tier2MidMap);
        assert_eq!(classify_global_lod(4_500.0, 10.0, true, false), GlobalLodTier::Tier3FarMap);
    }

    #[test]
    fn wire_v30_global_pages_deltas_sync_req_and_despawns_roundtrip_strictly_under_mtu() {
        let key = Key::from_secret("global-v30-mtu-test");

        // 1. 1,600 vehicles -> paginated strictly <= 1,050 B sealed.
        let entries: Vec<GlobalPopEntry> = (1..=1_600u16)
            .map(|id| GlobalPopEntry {
                net_id: id,
                entity_gen: (id % 97) + 1,
                owner_id: ((id % 4) + 1) as u8,
                kind: PopVehKind::Ambient as u8,
                sub_kind: VehicleKind::Ground as u8,
                pop_type: 2,
                flags: vflag::ENGINE_ON,
                model_hash: 0xdead_0000 + u64::from(id),
                veh_net_id: 0,
                pos: [f32::from(id), -2_500.0, 10.0],
                heading: 1.25,
            })
            .collect();
        let pages = pop_global_pages(7, 3, true, 900, 1_600, &entries);
        assert_eq!(pages.len(), 62); // ceil(1600 / 26) = 62 pages
        let mut unpacked = 0usize;
        for (i, msg) in pages.iter().enumerate() {
            let pkt = seal_unreliable(&key, 0, 1, i as u32 + 1, msg);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "page {i} sealed {} B > {MAX_POP_DATAGRAM_BYTES}", pkt.len());
            let (_, Packet::Unreliable(decoded)) = open_packet(&key, &pkt).expect("decode page") else {
                panic!("expected unreliable");
            };
            assert_eq!(&decoded, msg);
            if let UnreliableMsg::PopGlobalPage { entries, page_idx, page_count, .. } = decoded {
                assert_eq!(page_idx, i as u16);
                assert_eq!(page_count, 62);
                unpacked += entries.len();
            }
        }
        assert_eq!(unpacked, 1_600);

        // 2. Worst-case PopGlobalDelta batch (80 deltas -> 3 datagrams, each <= 1,050 B).
        let deltas: Vec<GlobalPopDelta> = (1..=80u16)
            .map(|id| GlobalPopDelta {
                net_id: id,
                entity_gen: 5,
                owner_id: 2,
                tier: GlobalLodTier::Tier3FarMap as u8,
                flags: pop_pflag::NON_HUMAN,
                pos: [4_200.0, f32::from(id), 12.0],
                heading: 0.5,
                speed_q: pack_speed_q(14.25),
            })
            .collect();
        let dbatches = pop_global_delta_batches(7, false, 900, 1_600, &deltas);
        assert_eq!(dbatches.len(), 3);
        for (i, msg) in dbatches.iter().enumerate() {
            let pkt = seal_unreliable(&key, 0, 1, 100 + i as u32, msg);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "delta {i} sealed {} B", pkt.len());
            let (_, Packet::Unreliable(decoded)) = open_packet(&key, &pkt).expect("decode delta") else {
                panic!("expected unreliable");
            };
            assert_eq!(&decoded, msg);
        }

        // 3. PopGlobalSyncReq (worst-case 64 + 64 missing pages) roundtrips <= 1,050 B.
        let req = ReliableMsg::PopGlobalSyncReq {
            sync_epoch: 7,
            snapshot_seq: 3,
            full_resync: false,
            missing_ped_pages: (0..64u16).collect(),
            missing_veh_pages: (0..64u16).collect(),
        };
        let mut rc = ReliableChannel::new();
        rc.enqueue(req.kind(), crate::encode_reliable_payload(&req));
        let frame = rc.poll_sends(0).into_iter().next().unwrap();
        let pkt = seal_reliable(&key, 1, 9, 1, &frame);
        assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "sync req sealed {} B", pkt.len());
        let (_, Packet::Reliable { msg, .. }) = open_packet(&key, &pkt).unwrap() else {
            panic!("expected reliable");
        };
        assert_eq!(msg, req);

        // 4. PopGlobalDespawn (300 peds + 250 vehs -> 3 frames, each <= 1,050 B).
        let p_pairs: Vec<(u16, u16)> = (1..=300u16).map(|i| (i, 2)).collect();
        let v_pairs: Vec<(u16, u16)> = (1..=250u16).map(|i| (i, 4)).collect();
        let dframes = pop_global_despawn_chunks(7, crate::pop_despawn_reason::EXPLICIT_OWNER, 600, 1_350, &p_pairs, &v_pairs);
        assert_eq!(dframes.len(), 3);
        for (i, df) in dframes.iter().enumerate() {
            let mut ch = ReliableChannel::new();
            ch.enqueue(df.kind(), crate::encode_reliable_payload(df));
            let fr = ch.poll_sends(0).into_iter().next().unwrap();
            let pkt = seal_reliable(&key, 0, 1, 200 + i as u32, &fr);
            assert!(pkt.len() <= MAX_POP_DATAGRAM_BYTES, "global despawn {i} sealed {} B", pkt.len());
            let (_, Packet::Reliable { msg, .. }) = open_packet(&key, &pkt).unwrap() else {
                panic!("expected reliable");
            };
            assert_eq!(&msg, df);
        }
    }
}
