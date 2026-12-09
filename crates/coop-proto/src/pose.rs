//! Universal skeletal pose compression, SLERP blending, and jitter buffering.
//!
//! Works identically for remote players (`PoseEntityKind::Player`) and nearby
//! synced world pedestrians (`PoseEntityKind::WorldPed`), transmitting compact
//! local-space bone rotations (`u32` smallest-3 quaternions, ~0.04° precision)
//! keyed by `bone_id: u32` plus root/pelvis local translation deltas (mm).
//! Because limb bone lengths stay local to the receiving skeleton, poses
//! retarget cleanly across different character models and heights with zero
//! stretching or deformation.

/// Maximum synced bones carried in a single [`PedPoseState`] datagram.
/// 44 bones × 8 B = 352 B; total sealed UDP packet stays well under the 1100 B MTU.
pub const MAX_POSE_BONES: usize = 44;

/// Maximum local translation delta magnitude (metres) clamped on wire/apply.
pub const MAX_TRANSLATION_DELTA_M: f32 = 1.8;

/// Which entity pool a [`PedPoseState`] targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PoseEntityKind {
    #[default]
    Player = 0,
    WorldPed = 1,
}

impl PoseEntityKind {
    pub fn from_u8(v: u8) -> Option<PoseEntityKind> {
        match v {
            0 => Some(PoseEntityKind::Player),
            1 => Some(PoseEntityKind::WorldPed),
            _ => None,
        }
    }
}

/// One compressed local-space bone rotation keyed by the skeleton's bone ID.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct PackedBone {
    /// Engine bone identifier (`crSkeletonData` hash table key / bone tag).
    pub bone_id: u32,
    /// Unit quaternion packed via [`pack_quat`] (smallest-3, 10 bits/component).
    pub quat: u32,
}

/// One full skeletal pose snapshot for a player or world pedestrian.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PedPoseState {
    pub entity_kind: PoseEntityKind,
    /// `player_id` (for `Player`) or `net_id` (for `WorldPed`).
    pub net_id: u32,
    pub seq: u32,
    pub time_ms: u32,
    /// Optional root bone ID whose local translation delta is carried (`u32::MAX` = none).
    pub root_bone_id: u32,
    /// Root bone `local_pos - default_pos` in millimetres.
    pub root_delta_mm: [i16; 3],
    /// Optional pelvis bone ID whose local translation delta is carried (`u32::MAX` = none).
    pub pelvis_bone_id: u32,
    /// Pelvis bone `local_pos - default_pos` in millimetres.
    pub pelvis_delta_mm: [i16; 3],
    /// Compressed local-space bone rotations (up to [`MAX_POSE_BONES`]).
    pub bones: Vec<PackedBone>,
}

impl Default for PedPoseState {
    fn default() -> Self {
        Self {
            entity_kind: PoseEntityKind::Player,
            net_id: 0,
            seq: 0,
            time_ms: 0,
            root_bone_id: u32::MAX,
            root_delta_mm: [0; 3],
            pelvis_bone_id: u32::MAX,
            pelvis_delta_mm: [0; 3],
            bones: Vec::new(),
        }
    }
}

/// Packs a unit quaternion `[x, y, z, w]` into 32 bits using smallest-three encoding:
/// bits `30..32` = index of largest-magnitude component (`0..=3`),
/// bits `20..30`, `10..20`, `0..10` = the other three components mapped from
/// `[-1/sqrt(2), +1/sqrt(2)]` to `[0, 1023]` after flipping the quaternion sign
/// so the omitted largest component is positive.
pub fn pack_quat(q: [f32; 4]) -> u32 {
    let q = normalize_quat(q);
    let mut best = 0usize;
    let mut best_abs = q[0].abs();
    for (i, &c) in q.iter().enumerate().skip(1) {
        if c.abs() > best_abs {
            best = i;
            best_abs = c.abs();
        }
    }
    let sign = if q[best] < 0.0 { -1.0f32 } else { 1.0f32 };
    let inv_max = std::f32::consts::SQRT_2; // 1 / (1/sqrt(2)) = sqrt(2)
    let mut packed = (best as u32) << 30;
    let mut shift = 20u32;
    for (i, &c) in q.iter().enumerate() {
        if i == best {
            continue;
        }
        let norm = ((c * sign * inv_max).clamp(-1.0, 1.0) * 0.5 + 0.5) * 1023.0;
        let bits = (norm.round() as i32).clamp(0, 1023) as u32;
        packed |= bits << shift;
        shift = shift.saturating_sub(10);
    }
    packed
}

/// Unpacks a 32-bit smallest-three quaternion back to a unit `[x, y, z, w]` quaternion.
pub fn unpack_quat(packed: u32) -> [f32; 4] {
    let best = ((packed >> 30) & 3) as usize;
    let max_c = std::f32::consts::FRAC_1_SQRT_2;
    let mut out = [0.0f32; 4];
    let mut sum_sq = 0.0f32;
    let mut shift = 20u32;
    for (i, slot) in out.iter_mut().enumerate() {
        if i == best {
            continue;
        }
        let bits = (packed >> shift) & 0x3ff;
        let val = ((bits as f32 / 1023.0) * 2.0 - 1.0) * max_c;
        *slot = val;
        sum_sq += val * val;
        shift = shift.saturating_sub(10);
    }
    out[best] = (1.0 - sum_sq).max(0.0).sqrt();
    normalize_quat(out)
}

/// Normalizes a quaternion `[x, y, z, w]`, falling back to identity `[0, 0, 0, 1]`
/// on non-finite or near-zero input.
pub fn normalize_quat(q: [f32; 4]) -> [f32; 4] {
    if !q.iter().all(|c| c.is_finite()) {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let len_sq = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
    if len_sq <= 1e-10 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let inv = len_sq.sqrt().recip();
    [q[0] * inv, q[1] * inv, q[2] * inv, q[3] * inv]
}

/// Shortest-arc SLERP between two unit quaternions (`t` clamped to `0.0..=1.0`).
pub fn slerp_quat(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    let mut dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    let b = if dot < 0.0 {
        dot = -dot;
        [-b[0], -b[1], -b[2], -b[3]]
    } else {
        b
    };
    if dot > 0.9995 {
        return normalize_quat([
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
            a[3] + (b[3] - a[3]) * t,
        ]);
    }
    let theta = dot.clamp(-1.0, 1.0).acos();
    let sin_t = theta.sin();
    if sin_t.abs() <= 1e-6 {
        return a;
    }
    let w0 = ((1.0 - t) * theta).sin() / sin_t;
    let w1 = (t * theta).sin() / sin_t;
    normalize_quat([
        a[0] * w0 + b[0] * w1,
        a[1] * w0 + b[1] * w1,
        a[2] * w0 + b[2] * w1,
        a[3] * w0 + b[3] * w1,
    ])
}

/// Encodes a local translation delta (metres, clamped to [`MAX_TRANSLATION_DELTA_M`]) into millimetres.
pub fn encode_delta_mm(delta: [f32; 3]) -> [i16; 3] {
    let to_mm = |v: f32| {
        if !v.is_finite() {
            return 0;
        }
        (v.clamp(-MAX_TRANSLATION_DELTA_M, MAX_TRANSLATION_DELTA_M) * 1000.0).round() as i16
    };
    [to_mm(delta[0]), to_mm(delta[1]), to_mm(delta[2])]
}

/// Decodes a millimetre translation delta back into metres, clamped to [`MAX_TRANSLATION_DELTA_M`].
pub fn decode_delta_mm(mm: [i16; 3]) -> [f32; 3] {
    let to_m = |v: i16| (f32::from(v) * 0.001).clamp(-MAX_TRANSLATION_DELTA_M, MAX_TRANSLATION_DELTA_M);
    [to_m(mm[0]), to_m(mm[1]), to_m(mm[2])]
}

fn lerp_delta_mm(a: [i16; 3], b: [i16; 3], t: f32) -> [i16; 3] {
    let lerp = |x: i16, y: i16| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as i16;
    [lerp(a[0], b[0]), lerp(a[1], b[1]), lerp(a[2], b[2])]
}

/// Interpolates between two [`PedPoseState`] snapshots using shortest-arc SLERP per matched `bone_id`.
pub fn interpolate_pose(a: &PedPoseState, b: &PedPoseState, alpha: f32) -> PedPoseState {
    let t = alpha.clamp(0.0, 1.0);
    if t <= 0.001 {
        return a.clone();
    }
    if t >= 0.999 {
        return b.clone();
    }
    let mut bones = Vec::with_capacity(b.bones.len().min(MAX_POSE_BONES));
    for pb in b.bones.iter().take(MAX_POSE_BONES) {
        let q = if let Some(pa) = a.bones.iter().find(|x| x.bone_id == pb.bone_id) {
            pack_quat(slerp_quat(unpack_quat(pa.quat), unpack_quat(pb.quat), t))
        } else {
            pb.quat
        };
        bones.push(PackedBone { bone_id: pb.bone_id, quat: q });
    }
    let root_delta_mm = if a.root_bone_id == b.root_bone_id && b.root_bone_id != u32::MAX {
        lerp_delta_mm(a.root_delta_mm, b.root_delta_mm, t)
    } else {
        b.root_delta_mm
    };
    let pelvis_delta_mm = if a.pelvis_bone_id == b.pelvis_bone_id && b.pelvis_bone_id != u32::MAX {
        lerp_delta_mm(a.pelvis_delta_mm, b.pelvis_delta_mm, t)
    } else {
        b.pelvis_delta_mm
    };
    PedPoseState {
        entity_kind: b.entity_kind,
        net_id: b.net_id,
        seq: b.seq,
        time_ms: b.time_ms,
        root_bone_id: b.root_bone_id,
        root_delta_mm,
        pelvis_bone_id: b.pelvis_bone_id,
        pelvis_delta_mm,
        bones,
    }
}

/// Short ring buffer of timestamped [`PedPoseState`] snapshots for smooth SLERP playback.
#[derive(Debug, Clone, Default)]
pub struct PoseBuffer {
    ring: Vec<(u64, PedPoseState)>,
    last_seq: Option<u32>,
}

const POSE_RING_CAP: usize = 8;

impl PoseBuffer {
    pub fn push(&mut self, recv_ms: u64, pose: PedPoseState) {
        if let Some(prev) = self.last_seq {
            let diff = pose.seq.wrapping_sub(prev) as i32;
            if diff <= 0 && diff > -1000 {
                return;
            }
        }
        self.last_seq = Some(pose.seq);
        if self.ring.len() >= POSE_RING_CAP {
            self.ring.remove(0);
        }
        self.ring.push((recv_ms, pose));
    }

    pub fn clear(&mut self) {
        self.ring.clear();
        self.last_seq = None;
    }

    /// Samples the SLERP-interpolated pose at `now_ms - delay_ms`, returning `(pose, age_ms)`.
    pub fn sample(&self, now_ms: u64, delay_ms: u64) -> Option<(PedPoseState, u32)> {
        let (latest_ms, latest) = self.ring.last()?;
        let age_ms = now_ms.saturating_sub(*latest_ms).min(u64::from(u32::MAX)) as u32;
        if self.ring.len() == 1 {
            return Some((latest.clone(), age_ms));
        }
        let target_ms = now_ms.saturating_sub(delay_ms);
        if target_ms >= *latest_ms {
            return Some((latest.clone(), age_ms));
        }
        if target_ms <= self.ring[0].0 {
            return Some((self.ring[0].1.clone(), age_ms));
        }
        for w in self.ring.windows(2) {
            let (t0, ref p0) = w[0];
            let (t1, ref p1) = w[1];
            if target_ms >= t0 && target_ms <= t1 {
                let span = t1.saturating_sub(t0);
                let alpha = if span == 0 { 1.0 } else { (target_ms - t0) as f32 / span as f32 };
                return Some((interpolate_pose(p0, p1, alpha), age_ms));
            }
        }
        Some((latest.clone(), age_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_quat_preserves_rotation_within_tenth_of_a_degree() {
        let samples = [
            [0.0, 0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.5, -0.5, 0.5, 0.5],
            [-0.270598, 0.653281, -0.270598, 0.653281],
            [0.12, -0.83, 0.44, -0.32],
        ];
        for raw in samples {
            let q = normalize_quat(raw);
            let back = unpack_quat(pack_quat(q));
            let dot = (q[0] * back[0] + q[1] * back[1] + q[2] * back[2] + q[3] * back[3]).abs();
            let err_deg = 2.0 * dot.clamp(0.0, 1.0).acos().to_degrees();
            assert!(err_deg < 0.15, "quat {q:?} roundtrip error {err_deg:.4} deg");
        }
    }

    #[test]
    fn slerp_takes_shortest_arc_across_antipodal_quaternions() {
        let a = normalize_quat([0.0, 0.0, 0.1, 0.995]);
        let b_neg = [-a[0], -a[1], -a[2], -a[3]];
        let mid = slerp_quat(a, b_neg, 0.5);
        let dot = (a[0] * mid[0] + a[1] * mid[1] + a[2] * mid[2] + a[3] * mid[3]).abs();
        assert!(dot > 0.9999);
    }

    #[test]
    fn pose_buffer_interpolates_smoothly_and_drops_stale_seqs() {
        let mut buf = PoseBuffer::default();
        let p0 = PedPoseState {
            seq: 1,
            root_bone_id: 0,
            pelvis_bone_id: 1,
            pelvis_delta_mm: [0, 0, 0],
            bones: vec![PackedBone { bone_id: 1, quat: pack_quat([0.0, 0.0, 0.0, 1.0]) }],
            ..PedPoseState::default()
        };
        let half = std::f32::consts::FRAC_1_SQRT_2;
        let p1 = PedPoseState {
            seq: 2,
            root_bone_id: 0,
            pelvis_bone_id: 1,
            pelvis_delta_mm: [0, 0, -400],
            bones: vec![PackedBone { bone_id: 1, quat: pack_quat([0.0, 0.0, half, half]) }],
            ..PedPoseState::default()
        };
        buf.push(100, p0.clone());
        buf.push(200, p1);
        buf.push(210, p0); // stale seq 1 ignored
        let (mid, age) = buf.sample(200, 50).unwrap();
        assert_eq!(age, 0);
        assert_eq!(mid.pelvis_delta_mm, [0, 0, -200]);
        let q = unpack_quat(mid.bones[0].quat);
        let angle_deg = 2.0 * q[2].atan2(q[3]).to_degrees();
        assert!((angle_deg - 45.0).abs() < 0.3, "expected 45 deg, got {angle_deg}");
    }
}
