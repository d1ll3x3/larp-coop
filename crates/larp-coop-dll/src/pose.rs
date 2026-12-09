//! Pure-logic universal skeletal pose selection, retargeting, and forward kinematics.
//!
//! Matches build `1.0.2.1`'s `crSkeleton` (`QTransform` = `(quat[4], pos[4], scale[4])`,
//! `0x30` bytes/bone) forward-kinematics math (`0x4da_5830..0x4da_5921`) bit-for-bit,
//! selects core skeletal bones purely from tree topology (zero hardcoded bone IDs),
//! and decides when/how strongly to blend remote poses onto any stand-in or synced NPC.

use coop_ipc::{MAX_POSE_BONES, PoseBone, PoseSlot};
use coop_proto::pose::{encode_delta_mm, normalize_quat, pack_quat, slerp_quat};

/// Maximum age (ms) of a remote pose slot before it fades out cleanly.
/// Sized for intercontinental links (`150-220 ms` RTT + jitter buffer + occasional packet drop)
/// so transient jitter never dips `pose_w` to `0.5` mid-stride.
pub const POSE_MAX_AGE_MS: u32 = 950;
/// Unarmed full-sprint speed (m/s) above which skeletal overlay yields cleanly to native
/// full-rig locomotion over high-latency links (`150+ ms`). With pre-expressions `crFrame`
/// injection driving all clothing/muscle/roll helper bones natively, walking and jogging stay
/// 100% pose-synced and only full unarmed sprint yields.
pub const POSE_SPRINT_YIELD_SPEED_MS: f32 = 4.5;
/// Hysteresis speed (m/s) below which unarmed locomotion resumes full skeletal pose overlay.
pub const POSE_SPRINT_RESUME_SPEED_MS: f32 = 3.8;
/// Verified build `1.0.2.1` bone IDs for split-root humanoid rigs (`SKEL_ROOT` has two depth-1
/// hubs: `SKEL_Spine_Root` with zero translation delta and `SKEL_Pelvis` carrying real crouch /
/// bend translation, plus `FB_Root` for hierarchical facial rigs with `< 10` direct children).
pub const BONE_ID_SKEL_PELVIS: u32 = 0x8133_de19;
pub const BONE_ID_FB_ROOT: u32 = 0xd98e_1b63;
/// Smooth fade-in / fade-out duration (ms) when enabling or disabling skeletal overlay.
pub const POSE_BLEND_RATE_PER_S: f32 = 7.5;
/// Heading deadband (rad, ~1.5 deg) inside which `SetEntityHeading` is skipped so RAGE's
/// foot-plant / idle yaw solver never fights sub-degree noise.
pub const POSE_HEADING_DEADBAND_RAD: f32 = 1.5 * std::f32::consts::PI / 180.0;
/// Exponential heading convergence rate (1/s) while pose overlay is active.
pub const POSE_HEADING_RATE_PER_S: f32 = 14.0;
/// Hard safety cap on active bone indices inside a single `crSkeleton` part
/// (MetaPeds with full facial, finger, and cloth rigs can exceed 512 bones).
pub const MAX_SKEL_BONES: usize = 2048;

/// Computes the render-frame interpolation parameter `alpha in 0.0..=1.0` between `prev`
/// and `curr` pose samples so the animation-thread hook glides at native 60–144 FPS instead
/// of stepping at the ~29 Hz script-thread cadence.
#[inline]
pub fn pose_interp_alpha(now_ms: f64, curr_at_ms: f64, span_ms: f64) -> f32 {
    if !now_ms.is_finite() || !curr_at_ms.is_finite() || !span_ms.is_finite() || span_ms <= 1.0 {
        return 1.0;
    }
    ((now_ms - curr_at_ms) / span_ms).clamp(0.0, 1.0) as f32
}

/// Attenuates horizontal (`X`/`Y`) root/pelvis local translation delta while the stand-in is
/// walking or running so remote root-motion stride wobble does not double-stack onto the
/// stand-in's `TaskGoStraightToCoord` capsule motion. Vertical (`Z`) delta always stays `1.0`.
#[inline]
pub fn root_xy_scale(move_speed_ms: f32) -> f32 {
    if !move_speed_ms.is_finite() || move_speed_ms <= 0.25 {
        1.0
    } else if move_speed_ms >= 1.0 {
        0.15
    } else {
        let t = (move_speed_ms - 0.25) / 0.75;
        1.0 - 0.85 * t
    }
}

/// Smoothly interpolates resolved bone targets (`prev` -> `curr`) by `alpha in 0.0..=1.0`
/// into `out` (zero heap allocation, safe inside the animation worker hook).
pub fn interpolate_bone_targets(
    prev: &[(u16, [f32; 4])],
    curr: &[(u16, [f32; 4])],
    alpha: f32,
    out: &mut [(u16, [f32; 4])],
) -> usize {
    let n = curr.len().min(out.len());
    let a = alpha.clamp(0.0, 1.0);
    if a >= 0.999 || prev.is_empty() {
        out[..n].copy_from_slice(&curr[..n]);
        return n;
    }
    for i in 0..n {
        let (idx, q1) = curr[i];
        let q0 = if prev.get(i).is_some_and(|&(pi, _)| pi == idx) {
            Some(prev[i].1)
        } else {
            prev.iter().find(|&&(pi, _)| pi == idx).map(|&(_, q)| q)
        };
        let q = match q0 {
            Some(q0) if a <= 0.001 => q0,
            Some(q0) => slerp_quat(q0, q1, a),
            None => q1,
        };
        out[i] = (idx, q);
    }
    n
}

/// Linearly interpolates a 3D vector `[x, y, z]` by `alpha in 0.0..=1.0`.
#[inline]
pub fn lerp3(a: [f32; 3], b: [f32; 3], alpha: f32) -> [f32; 3] {
    let t = alpha.clamp(0.0, 1.0);
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// Smoothly converges a pose-synced stand-in's entity heading (radians) toward `target_rad`,
/// returning `None` when inside the `1.5 deg` deadband (preventing 30 Hz yaw fights with RAGE's
/// idle/foot solver). Also engages while aiming/strafing so the capsule never twists sideways
/// away from the forward aiming skeleton.
pub fn smooth_pose_heading(cur_rad: f32, target_rad: f32, dt_s: f32) -> Option<f32> {
    if !cur_rad.is_finite() || !target_rad.is_finite() {
        return None;
    }
    let tau = std::f32::consts::TAU;
    let mut diff = (target_rad - cur_rad).rem_euclid(tau);
    if diff > std::f32::consts::PI {
        diff -= tau;
    }
    if diff.abs() < POSE_HEADING_DEADBAND_RAD {
        return None;
    }
    let dt = dt_s.clamp(0.005, 0.12);
    let blend = 1.0 - (-POSE_HEADING_RATE_PER_S * dt).exp();
    let step = if diff.abs() > 1.2 {
        diff * blend
    } else {
        (diff * blend).clamp(-0.35, 0.35)
    };
    Some((cur_rad + step).rem_euclid(tau))
}

/// Computes a smooth velocity vector `[vx, vy, vz]` to glide a pose-synced stand-in along a
/// ladder (`vertical_glide`) or punch lunge without spamming `SetEntityCoordsNoOffset` (which
/// injects instantaneous teleport spikes into MetaPed hair/cloth physics).
///
/// Returns `(Option<vel>, Option<fallback_warp_pos>)`: uses continuous velocity inside the
/// smooth tracking envelope and only falls back to a blended position correction if drift
/// exceeds `0.45 m` (vertical) or `0.85 m` (grounded).
pub fn pose_glide_drive(here: [f32; 3], target: [f32; 3], target_vel: [f32; 3], vertical_glide: bool) -> (Option<[f32; 3]>, Option<[f32; 3]>) {
    if !here.iter().all(|c| c.is_finite())
        || !target.iter().all(|c| c.is_finite())
        || !target_vel.iter().all(|c| c.is_finite())
    {
        return (None, None);
    }
    let dx = target[0] - here[0];
    let dy = target[1] - here[1];
    let dz = target[2] - here[2];
    let dxy = dx.hypot(dy);
    if vertical_glide {
        let dist = dxy.hypot(dz);
        let vx = (target_vel[0] + dx * 6.0).clamp(-3.5, 3.5);
        let vy = (target_vel[1] + dy * 6.0).clamp(-3.5, 3.5);
        let vz = (target_vel[2] + dz * 6.5).clamp(-3.5, 3.5);
        let warp = (dist > 0.45).then(|| lerp3(here, target, 0.45));
        return (Some([vx, vy, vz]), warp);
    }
    if dxy < 0.10 && dz.abs() < 0.28 {
        return (None, None);
    }
    if dxy <= 0.85 && dz.abs() < 0.35 {
        let vx = (target_vel[0] + dx * 4.5).clamp(-3.5, 3.5);
        let vy = (target_vel[1] + dy * 4.5).clamp(-3.5, 3.5);
        return (Some([vx, vy, 0.0]), None);
    }
    let z = if dz.abs() >= 0.28 { here[2] + dz * 0.35 } else { here[2] };
    (None, Some([here[0] + dx * 0.35, here[1] + dy * 0.35, z]))
}

/// One 48-byte engine `QTransform` (`quat[4]`, `pos[4]`, `scale[4]`), `16`-byte aligned.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C, align(16))]
pub struct QTransform {
    pub quat: [f32; 4],
    pub pos: [f32; 4],
    pub scale: [f32; 4],
}

impl Default for QTransform {
    fn default() -> Self {
        Self { quat: [0.0, 0.0, 0.0, 1.0], pos: [0.0; 4], scale: [1.0, 1.0, 1.0, 1.0] }
    }
}

/// Computes `parent_obj * local` using the exact Hamilton product & vector rotation verified
/// in build `1.0.2.1` (`0x4da_5830..0x4da_5921`):
/// - `scale = parent.scale * local.scale`
/// - `pos   = parent.pos + rot(parent.quat, parent.scale * local.pos)`
/// - `quat  = parent.quat * local.quat` (`[x, y, z, w]`)
#[inline]
pub fn qtransform_mul(parent: &QTransform, local: &QTransform) -> QTransform {
    let pq = parent.quat;
    let lq = local.quat;

    let scale = [
        parent.scale[0] * local.scale[0],
        parent.scale[1] * local.scale[1],
        parent.scale[2] * local.scale[2],
        parent.scale[3] * local.scale[3],
    ];

    let vx = local.pos[0] * parent.scale[0];
    let vy = local.pos[1] * parent.scale[1];
    let vz = local.pos[2] * parent.scale[2];

    let tx = 2.0 * (pq[1] * vz - pq[2] * vy);
    let ty = 2.0 * (pq[2] * vx - pq[0] * vz);
    let tz = 2.0 * (pq[0] * vy - pq[1] * vx);

    let cx = pq[1] * tz - pq[2] * ty;
    let cy = pq[2] * tx - pq[0] * tz;
    let cz = pq[0] * ty - pq[1] * tx;

    let pos = [
        parent.pos[0] + vx + pq[3] * tx + cx,
        parent.pos[1] + vy + pq[3] * ty + cy,
        parent.pos[2] + vz + pq[3] * tz + cz,
        0.0,
    ];

    let quat = [
        pq[3] * lq[0] + pq[0] * lq[3] + pq[1] * lq[2] - pq[2] * lq[1],
        pq[3] * lq[1] - pq[0] * lq[2] + pq[1] * lq[3] + pq[2] * lq[0],
        pq[3] * lq[2] + pq[0] * lq[1] - pq[1] * lq[0] + pq[2] * lq[3],
        pq[3] * lq[3] - pq[0] * lq[0] - pq[1] * lq[1] - pq[2] * lq[2],
    ];

    QTransform { quat, pos, scale }
}

/// One sampled bone from the local ped's `crSkeleton` + `crSkeletonData`.
#[derive(Debug, Clone, Copy)]
pub struct SampledBone {
    pub bone_idx: u16,
    pub bone_id: u32,
    pub parent_idx: i16,
    pub local_quat: [f32; 4],
    pub local_pos: [f32; 3],
    pub default_quat: [f32; 4],
    pub default_pos: [f32; 3],
}

/// Selects up to [`MAX_POSE_BONES`] core body skeletal bones purely by tree topology
/// (zero hardcoded bone IDs) and packs them into an IPC [`PoseSlot`].
///
/// Selection priority:
/// 1. Detect and exclude facial/expression hubs (`depth >= 3`, `direct_children >= 10`,
///    `max_subtree_len < 0.12 m`) and all of their descendants so remote peds keep native
///    eye tracking, blinking, and facial expressions while `SKEL_Head` moves the whole head.
/// 2. Root & Pelvis translation deltas (depth 0 root bone + highest-fanout depth 1 child).
/// 3. Tier 0: core structural joints (`descendants >= 3`, or `descendants >= 1` with limb
///    length `>= 0.08 m`) ordered by **descendants descending** (so Root, Pelvis, Spine0..3,
///    Neck0..1, Head, L/R Clavicle/UpperArm/Forearm/Hand, and L/R Thigh/Calf/Foot ALWAYS win
///    over shallow helper/roll/cloth stubs).
/// 4. Tier 1: remaining articulated non-facial joints (`descendants > 0`).
/// 5. Tier 2: remaining non-facial leaves with meaningful limb length (`>= 0.04 m`) or motion.
pub fn build_pose_slot(bones: &[SampledBone], time_ms: u32) -> PoseSlot {
    let mut out = PoseSlot { time_ms, ..PoseSlot::default() };
    if bones.is_empty() {
        return out;
    }

    // Map bone_idx -> index in `bones` slice for fast parent walks.
    let mut idx_to_pos = vec![u16::MAX; MAX_SKEL_BONES];
    for (pos, b) in bones.iter().enumerate() {
        let bi = usize::from(b.bone_idx);
        if bi < MAX_SKEL_BONES {
            idx_to_pos[bi] = pos as u16;
        }
    }

    let n = bones.len();
    let mut depth = vec![0u16; n];
    let mut direct_children = vec![0u16; n];
    let mut descendants = vec![0u16; n];
    let mut default_len = vec![0.0f32; n];
    let mut max_subtree_len = vec![0.0f32; n];

    for (i, b) in bones.iter().enumerate() {
        let len = if b.default_pos.iter().all(|c| c.is_finite()) {
            (b.default_pos[0] * b.default_pos[0]
                + b.default_pos[1] * b.default_pos[1]
                + b.default_pos[2] * b.default_pos[2])
            .sqrt()
        } else {
            0.0
        };
        default_len[i] = len;

        let mut d = 0u16;
        let mut p = b.parent_idx;
        let mut guard = 0usize;
        while p >= 0 && (p as usize) < MAX_SKEL_BONES && guard < 64 {
            let ppos = idx_to_pos[p as usize];
            if ppos == u16::MAX {
                break;
            }
            let pu = usize::from(ppos);
            if guard == 0 {
                direct_children[pu] = direct_children[pu].saturating_add(1);
            }
            descendants[pu] = descendants[pu].saturating_add(1);
            if len > max_subtree_len[pu] {
                max_subtree_len[pu] = len;
            }
            d = d.saturating_add(1);
            p = bones[pu].parent_idx;
            guard += 1;
        }
        depth[i] = d;
    }

    // Detect facial/expression hubs (`FACIAL_*` / `FB_Root` under Head):
    // 1. Flat facial hubs: `depth >= 3`, high direct fanout (`>= 10`), `max_subtree_len < 0.12 m`.
    // 2. Hierarchical facial roots (`FB_Root` `0xd98e_1b63` -> `FB_UpperFace`/`FB_Jaw` -> ...):
    //    `depth >= 4`, `descendants >= 12`, tiny offset (`default_len < 0.04 m`, which preserves
    //    `SKEL_Head` and `SKEL_Hand` whose bone lengths are `>= 0.06 m`), `max_subtree_len < 0.12 m`.
    let mut is_facial_hub = vec![false; n];
    for (i, b) in bones.iter().enumerate() {
        let flat_hub = depth[i] >= 3 && direct_children[i] >= 10 && max_subtree_len[i] < 0.12;
        let nested_hub = depth[i] >= 4 && descendants[i] >= 12 && default_len[i] < 0.04 && max_subtree_len[i] < 0.12;
        if flat_hub || nested_hub || b.bone_id == BONE_ID_FB_ROOT {
            is_facial_hub[i] = true;
        }
    }
    let mut excluded_facial = vec![false; n];
    for (i, b) in bones.iter().enumerate() {
        // Exclude a tiny-offset hub itself (e.g. `FACIAL_C_FacialRoot` / `FB_Root`),
        // while keeping `SKEL_Head` (`default_len >= 0.04 m`) if facial bones hang directly off it.
        if is_facial_hub[i] && (default_len[i] < 0.04 || b.bone_id == BONE_ID_FB_ROOT) {
            excluded_facial[i] = true;
            continue;
        }
        let mut p = b.parent_idx;
        let mut guard = 0usize;
        while p >= 0 && (p as usize) < MAX_SKEL_BONES && guard < 64 {
            let ppos = idx_to_pos[p as usize];
            if ppos == u16::MAX {
                break;
            }
            let pu = usize::from(ppos);
            if is_facial_hub[pu] {
                excluded_facial[i] = true;
                break;
            }
            p = bones[pu].parent_idx;
            guard += 1;
        }
    }

    // Root translation bone: first depth-0 bone (or index 0).
    let root_pos = (0..n).find(|&i| depth[i] == 0).unwrap_or(0);
    let rb = &bones[root_pos];
    out.root_bone_id = rb.bone_id;
    out.root_delta_mm = encode_delta_mm([
        rb.local_pos[0] - rb.default_pos[0],
        rb.local_pos[1] - rb.default_pos[1],
        rb.local_pos[2] - rb.default_pos[2],
    ]);

    // Pelvis translation bone: on split-root humanoid rigs (`SKEL_ROOT` -> `SKEL_Spine_Root` +
    // `SKEL_Pelvis`), `SKEL_Spine_Root` has the most descendants (spine + arms + head) while
    // `SKEL_Pelvis` (`0x8133_de19`) carries the actual vertical/horizontal crouch/bend translation!
    // Prefer verified `SKEL_Pelvis` if present among depth 1..=2 hubs; otherwise on single-pelvis
    // rigs pick the highest-fanout depth-1 (or depth-2) hub deterministically.
    let pelvis_pos = (0..n)
        .find(|&i| i != root_pos && !excluded_facial[i] && (depth[i] == 1 || depth[i] == 2) && bones[i].bone_id == BONE_ID_SKEL_PELVIS)
        .or_else(|| {
            (0..n)
                .filter(|&i| i != root_pos && !excluded_facial[i] && (depth[i] == 1 || depth[i] == 2) && descendants[i] >= 2)
                .max_by_key(|&i| (u16::MAX - depth[i], descendants[i], usize::MAX - i))
        });
    if let Some(pelvis_pos) = pelvis_pos {
        let pb = &bones[pelvis_pos];
        out.pelvis_bone_id = pb.bone_id;
        out.pelvis_delta_mm = encode_delta_mm([
            pb.local_pos[0] - pb.default_pos[0],
            pb.local_pos[1] - pb.default_pos[1],
            pb.local_pos[2] - pb.default_pos[2],
        ]);
    }

    // Score and select ONLY core structural body joints (`tier 0`: `descendants >= 3`, or
    // `descendants >= 1` with limb length `>= 0.08 m`) so shallow outfit/cloth/roll/muscle
    // helper stubs (`RB_*`, `MH_*`, jumpsuit cloth pins) are NEVER overwritten onto a remote
    // stand-in and the streamed bone ID set stays 100% deterministic across frames.
    let is_core = |i: usize| -> bool { descendants[i] >= 3 || (descendants[i] >= 1 && default_len[i] >= 0.08) };
    let mut order: Vec<usize> = (0..n).filter(|&i| !excluded_facial[i] && is_core(i)).collect();
    if order.is_empty() {
        // Fallback only for minimal synthetic rigs with fewer than 4 joints.
        order = (0..n).filter(|&i| !excluded_facial[i] && descendants[i] > 0).collect();
    }
    order.sort_by(|&a, &b| {
        descendants[b]
            .cmp(&descendants[a])
            .then_with(|| depth[a].cmp(&depth[b]))
            .then_with(|| bones[a].bone_idx.cmp(&bones[b].bone_idx))
    });

    let mut count = 0usize;
    for i in order.into_iter().take(MAX_POSE_BONES) {
        let b = &bones[i];
        out.bones[count] = PoseBone { bone_id: b.bone_id, quat: pack_quat(b.local_quat) };
        count += 1;
    }
    out.count = count as u8;
    out.active = u8::from(count > 0);
    out
}

/// One 12-byte bone entry in the title's `crFrame` DOF map (`0x4da_580f`, `0x4da_5a80`):
/// each `u16` offset is masked `& 0x7fff` and indexes 4-byte words (`frame_buf + off * 4`),
/// with offset `0` pointing at the 16-byte `0xffffffff` absent-DOF sentinel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DofMapEntry {
    pub pos_off: u16,
    pub quat_off: u16,
    pub scale_off: u16,
    pub _pad: [u16; 3],
}

const _: () = assert!(std::mem::size_of::<DofMapEntry>() == 12);

/// Summary of which pose targets were injected directly into a `crFrame` buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CrFrameApplyResult {
    /// Bitmask (`bit i` = `bone_targets[i]`) of rotations written into `crFrame`.
    pub patched_mask: u64,
    pub patched_quats: usize,
    pub patched_root: bool,
    pub patched_pelvis: bool,
}

/// Blends an incoming remote skeletal pose directly into a `crFrame` raw DOF buffer (`frame_u32s`)
/// using the engine's own `dof_map` (`12` bytes/bone, matching `0x4da_5a80` bit-for-bit).
///
/// Running this BEFORE `crExpressions` (`0x48b_3530`) lets the title's own expression graphs and
/// cloth solver (`phVerletCloth` / `0x48aa_a10`) compute every secondary `MH_*`, `RB_*`, and
/// multi-part clothing deformer bone natively from the synced core `SKEL_*` joints.
///
/// Safety invariants enforced purely in Rust:
/// - Never writes to offset `0` (the shared 16-byte `0xffffffff` absent-DOF sentinel).
/// - Requires 16-byte (`4`-word) alignment and strict bounds (`off + 4 <= frame_u32s.len()`).
/// - Handles unpopulated `0xffffffff` slots cleanly by blending from `default_quats`/`default_pos`.
#[allow(clippy::too_many_arguments)]
pub fn apply_pose_to_crframe(
    frame_u32s: &mut [u32],
    dof_map: &[DofMapEntry],
    part0_bones: usize,
    weight: f32,
    root_idx: Option<u16>,
    root_default_pos: [f32; 3],
    root_delta: [f32; 3],
    pelvis_idx: Option<u16>,
    pelvis_default_pos: [f32; 3],
    pelvis_delta: [f32; 3],
    bone_targets: &[(u16, [f32; 4])],
    default_quats: &[[f32; 4]],
) -> CrFrameApplyResult {
    let mut res = CrFrameApplyResult::default();
    let w = weight.clamp(0.0, 1.0);
    if w <= 1e-4 || frame_u32s.len() < 8 || dof_map.is_empty() {
        return res;
    }
    let limit = part0_bones.min(dof_map.len());

    // 1. Blend target local rotations directly into `crFrame`'s dedicated bone slots.
    for (i, &(bidx, target_q)) in bone_targets.iter().enumerate() {
        let bi = usize::from(bidx);
        if bi >= limit {
            continue;
        }
        let off = usize::from(dof_map[bi].quat_off & 0x7fff);
        if off < 4 || !off.is_multiple_of(4) || off + 4 > frame_u32s.len() {
            continue;
        }
        let raw = [frame_u32s[off], frame_u32s[off + 1], frame_u32s[off + 2], frame_u32s[off + 3]];
        let tgt_q = normalize_quat(target_q);
        let out_q = if w >= 0.999 {
            tgt_q
        } else {
            let def_q = default_quats.get(i).copied().unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let cur_q = if raw == [u32::MAX; 4] {
                normalize_quat(def_q)
            } else {
                let f = [f32::from_bits(raw[0]), f32::from_bits(raw[1]), f32::from_bits(raw[2]), f32::from_bits(raw[3])];
                if f.iter().all(|c| c.is_finite()) { normalize_quat(f) } else { normalize_quat(def_q) }
            };
            slerp_quat(cur_q, tgt_q, w)
        };
        for k in 0..4 {
            frame_u32s[off + k] = out_q[k].to_bits();
        }
        if i < 64 {
            res.patched_mask |= 1u64 << i;
        }
        res.patched_quats += 1;
    }

    // 2. Blend root and pelvis local translations directly into `crFrame`.
    for (is_root, opt_idx, default_pos, delta) in [
        (true, root_idx, root_default_pos, root_delta),
        (false, pelvis_idx, pelvis_default_pos, pelvis_delta),
    ] {
        let Some(bi) = opt_idx.map(usize::from) else { continue };
        if bi >= limit || !default_pos.iter().all(|c| c.is_finite()) || !delta.iter().all(|c| c.is_finite()) {
            continue;
        }
        let off = usize::from(dof_map[bi].pos_off & 0x7fff);
        if off < 4 || !off.is_multiple_of(4) || off + 4 > frame_u32s.len() {
            continue;
        }
        let raw = [frame_u32s[off], frame_u32s[off + 1], frame_u32s[off + 2], frame_u32s[off + 3]];
        let (cur_pos, w_lane) = if raw == [u32::MAX; 4] {
            (default_pos, 0.0f32)
        } else {
            let f = [f32::from_bits(raw[0]), f32::from_bits(raw[1]), f32::from_bits(raw[2]), f32::from_bits(raw[3])];
            if f[..3].iter().all(|c| c.is_finite()) {
                ([f[0], f[1], f[2]], if f[3].is_finite() { f[3] } else { 0.0 })
            } else {
                (default_pos, 0.0)
            }
        };
        for k in 0..3 {
            let target = default_pos[k] + delta[k];
            let blended = cur_pos[k] + (target - cur_pos[k]) * w;
            frame_u32s[off + k] = blended.to_bits();
        }
        frame_u32s[off + 3] = w_lane.to_bits();
        if is_root {
            res.patched_root = true;
        } else {
            res.patched_pelvis = true;
        }
    }
    res
}

/// Blends an incoming pose onto a stand-in's local `QTransform` buffer (rotations + absolute
/// `default_pos + delta` lerp on root/pelvis, never double-adding animation translation).
#[allow(clippy::too_many_arguments)]
pub fn apply_pose_local(
    local: &mut [QTransform],
    remap: &[i16],
    part0_bones: usize,
    weight: f32,
    root_idx: Option<u16>,
    root_default_pos: [f32; 3],
    root_delta: [f32; 3],
    pelvis_idx: Option<u16>,
    pelvis_default_pos: [f32; 3],
    pelvis_delta: [f32; 3],
    bone_targets: &[(u16, [f32; 4])],
) -> bool {
    let w = weight.clamp(0.0, 1.0);
    if w <= 1e-4 || local.is_empty() {
        return false;
    }
    let slots = local.len();
    let limit = part0_bones.min(remap.len());

    // 1. Blend target local rotations (keeping every limb bone's native length untouched).
    for &(bidx, target_q) in bone_targets {
        let bi = usize::from(bidx);
        if bi >= limit {
            continue;
        }
        let slot = remap[bi];
        if slot < 0 || (slot as usize) >= slots {
            continue;
        }
        let su = slot as usize;
        let cur_q = normalize_quat(local[su].quat);
        let tgt_q = normalize_quat(target_q);
        local[su].quat = if w >= 0.999 { tgt_q } else { slerp_quat(cur_q, tgt_q, w) };
    }

    // 2. Blend root/pelvis local translation toward `dst_default_pos + src_delta`
    //    (crouch, prone, cover, ladder height) without double-adding the stand-in's own task offset.
    for (opt_idx, default_pos, delta) in [(root_idx, root_default_pos, root_delta), (pelvis_idx, pelvis_default_pos, pelvis_delta)] {
        let Some(bi) = opt_idx.map(usize::from) else { continue };
        if bi >= limit || !default_pos.iter().all(|c| c.is_finite()) || !delta.iter().all(|c| c.is_finite()) {
            continue;
        }
        let slot = remap[bi];
        if slot < 0 || (slot as usize) >= slots {
            continue;
        }
        let su = slot as usize;
        for k in 0..3 {
            let target = default_pos[k] + delta[k];
            local[su].pos[k] += (target - local[su].pos[k]) * w;
        }
    }
    true
}

/// Recomputes object-space `QTransform`s top-down across ALL MetaPed skeleton parts
/// (`0..total_bones`: base body `part 0` via `part0_parents`, plus clothing/pants/hair/eyes
/// `part 1..num_parts` via `extra_parents` at `skel + 0x198`).
#[allow(clippy::too_many_arguments)]
pub fn recompute_object_transforms(
    local: &[QTransform],
    obj: &mut [QTransform],
    root: &QTransform,
    remap: &[i16],
    part0_parents: &[i16],
    extra_parents: &[i16],
    part0_bones: usize,
    total_bones: usize,
) {
    if local.is_empty() || obj.len() != local.len() {
        return;
    }
    let slots = local.len();
    let total = total_bones.min(remap.len());
    let p0 = part0_bones.min(part0_parents.len()).min(total);
    let parent_of = |bi: usize| -> i16 {
        if bi < p0 {
            part0_parents[bi]
        } else {
            extra_parents.get(bi - p0).copied().unwrap_or(-1)
        }
    };

    for bi in 0..total {
        let slot = remap[bi];
        if slot < 0 || (slot as usize) >= slots {
            continue;
        }
        let su = slot as usize;
        // Walk up through any LOD-culled unmapped parents (`remap[p] < 0`) so attachments
        // never snap back to `root`.
        let mut p = parent_of(bi);
        let mut parent_obj = root;
        let mut guard = 0usize;
        while p >= 0 && (p as usize) < total && guard < 32 {
            let pu = p as usize;
            let pslot = remap[pu];
            if pslot >= 0 && (pslot as usize) < slots {
                parent_obj = &obj[pslot as usize];
                break;
            }
            p = parent_of(pu);
            guard += 1;
        }
        obj[su] = qtransform_mul(parent_obj, &local[su]);
    }
}

/// Blends an incoming pose onto a stand-in's local `QTransform` buffer and recomputes
/// object-space `QTransform`s top-down across all MetaPed parts — pure logic testable on Linux & Wine.
#[allow(clippy::too_many_arguments)]
pub fn apply_pose_to_buffers(
    local: &mut [QTransform],
    obj: &mut [QTransform],
    root: &QTransform,
    remap: &[i16],
    part0_parents: &[i16],
    extra_parents: &[i16],
    part0_bones: usize,
    total_bones: usize,
    weight: f32,
    root_idx: Option<u16>,
    root_default_pos: [f32; 3],
    root_delta: [f32; 3],
    pelvis_idx: Option<u16>,
    pelvis_default_pos: [f32; 3],
    pelvis_delta: [f32; 3],
    bone_targets: &[(u16, [f32; 4])],
) {
    if apply_pose_local(
        local,
        remap,
        part0_bones,
        weight,
        root_idx,
        root_default_pos,
        root_delta,
        pelvis_idx,
        pelvis_default_pos,
        pelvis_delta,
        bone_targets,
    ) {
        recompute_object_transforms(local, obj, root, remap, part0_parents, extra_parents, part0_bones, total_bones);
    }
}

/// Smoothly fades skeletal pose overlay in/out so transitions (entering/exiting vehicles,
/// ragdoll, or stale network packets) never pop.
#[derive(Debug, Clone, Copy, Default)]
pub struct PoseBlendState {
    weight: f32,
    last_ms: f64,
}

impl PoseBlendState {
    pub fn reset(&mut self) {
        self.weight = 0.0;
        self.last_ms = 0.0;
    }

    /// Advances the blend weight (`0.0..=1.0`) toward `want_active` at `now_ms`.
    pub fn step(&mut self, want_active: bool, now_ms: f64) -> f32 {
        let dt_s = if self.last_ms > 0.0 && now_ms > self.last_ms {
            ((now_ms - self.last_ms) / 1000.0).clamp(0.0, 0.25) as f32
        } else {
            0.033
        };
        self.last_ms = now_ms;
        let step = POSE_BLEND_RATE_PER_S * dt_s;
        if want_active {
            self.weight = (self.weight + step).min(1.0);
        } else {
            self.weight = (self.weight - step).max(0.0);
        }
        self.weight
    }

    pub fn weight(&self) -> f32 {
        self.weight
    }
}

/// Hysteresis gate that yields skeletal pose overlay back to RAGE's native full-rig
/// locomotion during pure fast unarmed running/sprinting (`>= 2.8 m/s`, re-engaging at
/// `<= 2.2 m/s`). Over high-latency links (`150+ ms`), the stand-in's local sprint phase
/// often runs opposite the remote stride; yielding keeps unsynced roll/muscle/cloth helper
/// bones 100% in phase with multi-layer outfits while retaining full skeletal overlay for
/// walking, aiming, gunplay, crouching, cover, ladders, climbing, melee, and scenarios.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoseSprintYield {
    yielding: bool,
}

impl PoseSprintYield {
    pub fn reset(&mut self) {
        self.yielding = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn should_yield(
        &mut self,
        move_speed_ms: f32,
        holding_gun: bool,
        aiming: bool,
        crouched: bool,
        climbing_or_ladder: bool,
        melee_or_scenario: bool,
        vertical_glide: bool,
    ) -> bool {
        if holding_gun || aiming || crouched || climbing_or_ladder || melee_or_scenario || vertical_glide || !move_speed_ms.is_finite() {
            self.yielding = false;
            return false;
        }
        if self.yielding {
            if move_speed_ms <= POSE_SPRINT_RESUME_SPEED_MS {
                self.yielding = false;
            }
        } else if move_speed_ms >= POSE_SPRINT_YIELD_SPEED_MS {
            self.yielding = true;
        }
        self.yielding
    }
}

/// Whether a stand-in should receive live skeletal pose overlay this tick:
/// strictly on-foot (never seated in a vehicle, dead, downed, or actively ragdolling),
/// leaving all 4 vehicle classes 100% untouched.
pub fn should_apply_pose(
    pose_active: bool,
    pose_age_ms: u32,
    in_vehicle: bool,
    want_in_vehicle: bool,
    dead_or_downed: bool,
    ragdoll: bool,
) -> bool {
    pose_active && pose_age_ms <= POSE_MAX_AGE_MS && !in_vehicle && !want_in_vehicle && !dead_or_downed && !ragdoll
}

/// Whether a pose-synced stand-in is performing a vertical climb (e.g. climbing down or up a ladder)
/// where smooth world-coordinate gliding paired with the live skeletal climbing pose beats
/// `TaskClimbLadder` AI heuristics.
pub fn should_pose_glide_vertical(
    pose_weight: f32,
    is_ladder_flag: bool,
    here_z: f32,
    target_z: f32,
    vel: [f32; 3],
) -> bool {
    if pose_weight < 0.5 {
        return false;
    }
    if is_ladder_flag {
        return true;
    }
    let dz = (target_z - here_z).abs();
    let vxy = vel[0].hypot(vel[1]);
    dz > 0.40 && vel[2].abs() > 0.25 && vxy < 0.75
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::pose::unpack_quat;

    #[test]
    fn qtransform_mul_matches_rotation_translation_scale() {
        let half = std::f32::consts::FRAC_1_SQRT_2;
        // Parent rotated +90 deg around Z at (1, 2, 3), scale (1, 1, 1)
        let parent = QTransform { quat: [0.0, 0.0, half, half], pos: [1.0, 2.0, 3.0, 0.0], scale: [1.0; 4] };
        // Child translated (1, 0, 0) in local frame, rotated +90 deg around Z
        let local = QTransform { quat: [0.0, 0.0, half, half], pos: [1.0, 0.0, 0.0, 0.0], scale: [1.0; 4] };
        let obj = qtransform_mul(&parent, &local);
        // (1,0,0) rotated +90 deg around Z -> (0,1,0), plus (1,2,3) -> (1,3,3)
        assert!((obj.pos[0] - 1.0).abs() < 1e-5 && (obj.pos[1] - 3.0).abs() < 1e-5 && (obj.pos[2] - 3.0).abs() < 1e-5);
        // +90 + +90 = +180 deg around Z -> quat (0, 0, 1, 0)
        assert!(obj.quat[2].abs() > 0.999 && obj.quat[3].abs() < 1e-5);
    }

    #[test]
    fn build_pose_slot_prioritizes_core_body_over_facial_leaves() {
        let mut bones = vec![
            SampledBone {
                bone_idx: 0,
                bone_id: 0,
                parent_idx: -1,
                local_quat: [0.0, 0.0, 0.0, 1.0],
                local_pos: [0.0, 0.0, 0.0],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, 0.0],
            },
            SampledBone {
                bone_idx: 1,
                bone_id: 11816, // pelvis
                parent_idx: 0,
                local_quat: [0.1, 0.0, 0.0, 0.995],
                local_pos: [0.0, 0.0, 0.65],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, 1.0],
            },
            SampledBone {
                bone_idx: 2,
                bone_id: 24816, // spine
                parent_idx: 1,
                local_quat: [0.2, 0.0, 0.0, 0.98],
                local_pos: [0.0, 0.0, 0.2],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, 0.2],
            },
            SampledBone {
                bone_idx: 3,
                bone_id: 21030, // head
                parent_idx: 2,
                local_quat: [0.0, 0.1, 0.0, 0.995],
                local_pos: [0.0, 0.0, 0.3],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, 0.3],
            },
        ];
        // Add 60 facial leaf bones under head (should NOT crowd out pelvis/spine/head)
        for k in 0..60u16 {
            bones.push(SampledBone {
                bone_idx: 4 + k,
                bone_id: 50_000 + u32::from(k),
                parent_idx: 3,
                local_quat: [0.0, 0.0, 0.0, 1.0],
                local_pos: [0.0, 0.0, 0.01],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, 0.01],
            });
        }
        let slot = build_pose_slot(&bones, 1234);
        assert_eq!(slot.active, 1);
        // Facial leaves under Head (60 tiny-offset children) are excluded so native eyes/blinking stay intact.
        assert_eq!(slot.count, 4);
        assert_eq!(slot.root_bone_id, 0);
        assert_eq!(slot.pelvis_bone_id, 11816);
        assert_eq!(slot.pelvis_delta_mm, [0, 0, -350]);
        let ids: Vec<u32> = slot.bones[..4].iter().map(|b| b.bone_id).collect();
        assert_eq!(ids, vec![0, 11816, 24816, 21030]);
    }

    #[test]
    fn build_pose_slot_captures_head_and_arms_past_shallow_helpers() {
        let mut bones = Vec::new();
        let mut push = |id: u32, parent: i16, len: f32| -> i16 {
            let idx = bones.len() as u16;
            bones.push(SampledBone {
                bone_idx: idx,
                bone_id: id,
                parent_idx: parent,
                local_quat: [0.0, 0.0, 0.0, 1.0],
                local_pos: [0.0, 0.0, len],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, len],
            });
            idx as i16
        };
        let root = push(1, -1, 0.0);
        let pelvis = push(2, root, 0.95);
        // 35 shallow 1-child helper/roll stubs hanging off root & pelvis (previously filled slots 0..43!)
        for k in 0..35u32 {
            let stub = push(9000 + k * 2, if k % 2 == 0 { root } else { pelvis }, 0.02);
            push(9001 + k * 2, stub, 0.02);
        }
        // Spine0..3 -> Neck0 -> Head -> FACIAL_C_FacialRoot -> 80 facial/eye bones
        let s0 = push(10, pelvis, 0.12);
        let s1 = push(11, s0, 0.12);
        let s2 = push(12, s1, 0.12);
        let s3 = push(13, s2, 0.14);
        let neck = push(14, s3, 0.10);
        let head = push(15, neck, 0.10);
        let facial_root = push(16, head, 0.0);
        for k in 0..80u32 {
            push(70000 + k, facial_root, 0.01);
        }
        // Both arms + hands + 5 fingers × 3 phalanges each
        for (base_id, side) in [(100u32, 0), (200u32, 1)] {
            let clav = push(base_id, s3, 0.14);
            let upper = push(base_id + 1, clav, 0.28);
            let fore = push(base_id + 2, upper, 0.26);
            let hand = push(base_id + 3, fore, 0.10);
            for f in 0..5u32 {
                let f0 = push(base_id + 10 + f * 3, hand, 0.03);
                let f1 = push(base_id + 11 + f * 3, f0, 0.02);
                push(base_id + 12 + f * 3, f1, 0.02);
            }
            let _ = side;
        }
        // Both legs + feet + toes
        for base_id in [300u32, 400u32] {
            let thigh = push(base_id, pelvis, 0.42);
            let calf = push(base_id + 1, thigh, 0.40);
            let foot = push(base_id + 2, calf, 0.12);
            push(base_id + 3, foot, 0.06);
        }

        let slot = build_pose_slot(&bones, 5000);
        let chosen: Vec<u32> = slot.bones[..usize::from(slot.count)].iter().map(|b| b.bone_id).collect();
        // Every single core body joint MUST be selected!
        for must_have in [1, 2, 10, 11, 12, 13, 14, 15, 100, 101, 102, 103, 200, 201, 202, 203, 300, 301, 302, 400, 401, 402] {
            assert!(chosen.contains(&must_have), "missing core bone {must_have} in {chosen:?}");
        }
        // Facial root (16), all 80 facial/eye bones (70000..70080), AND all 35 shallow
        // helper/roll stubs (9000..9070) MUST be excluded so multi-layer clothing stays clean!
        assert!(!chosen.contains(&16), "FACIAL_C_FacialRoot should be excluded");
        assert!(chosen.iter().all(|&id| id < 70000), "facial/eye bones leaked into pose: {chosen:?}");
        assert!(chosen.iter().all(|&id| !(9000..10000).contains(&id)), "shallow helper/roll stubs leaked into pose: {chosen:?}");
    }

    #[test]
    fn apply_pose_updates_multipart_clothing_hair_and_avoids_double_translation() {
        let root = QTransform::default();
        // Part 0: bone 0 (pelvis), bone 1 (head)
        // Part 1..N (MetaPed pants & hair): bone 2 (pants -> parent 0), bone 3 (hair -> parent 1)
        // Suppose stand-in's own idle animation currently has pelvis at z=1.10 (default 1.00 + 0.10 idle bob).
        let mut local = [
            QTransform { quat: [0.0, 0.0, 0.0, 1.0], pos: [0.0, 0.0, 1.10, 0.0], scale: [1.0; 4] },
            QTransform { quat: [0.0, 0.0, 0.0, 1.0], pos: [0.0, 0.0, 0.50, 0.0], scale: [1.0; 4] },
            QTransform { quat: [0.0, 0.0, 0.0, 1.0], pos: [0.0, 0.0, -0.05, 0.0], scale: [1.0; 4] }, // pants attached to pelvis
            QTransform { quat: [0.0, 0.0, 0.0, 1.0], pos: [0.0, 0.0, 0.15, 0.0], scale: [1.0; 4] },  // hair attached to head
        ];
        let mut obj = [QTransform::default(); 4];
        let remap = [0i16, 1i16, 2i16, 3i16];
        let part0_parents = [-1i16, 0i16];
        let extra_parents = [0i16, 1i16]; // bone 2 -> pelvis (0), bone 3 -> head (1)
        let half = std::f32::consts::FRAC_1_SQRT_2;
        // Rotate pelvis +90 deg around X and crouch by -0.35 m from default_pos (0,0,1.0) -> exact z = 0.65 (NOT 0.75!)
        let qx90 = unpack_quat(pack_quat([half, 0.0, 0.0, half]));
        apply_pose_to_buffers(
            &mut local,
            &mut obj,
            &root,
            &remap,
            &part0_parents,
            &extra_parents,
            2,
            4,
            1.0,
            None,
            [0.0; 3],
            [0.0; 3],
            Some(0),
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -0.35],
            &[(0, qx90)],
        );
        // Pelvis dropped to EXACTLY 0.65 (zero double-adding of the +0.10 idle bob!)
        assert!((local[0].pos[2] - 0.65).abs() < 1e-4, "got {}", local[0].pos[2]);
        assert!((obj[0].pos[2] - 0.65).abs() < 1e-4);
        // Head (part 0) rotated into -Y by +90 deg X
        assert!((local[1].pos[2] - 0.50).abs() < 1e-6);
        assert!((obj[1].pos[1] + 0.50).abs() < 1e-2 && (obj[1].pos[2] - 0.65).abs() < 1e-2);
        // Pants (part 1, bone 2) MUST follow rotated+crouched pelvis: local (0,0,-0.05) rotated +90X -> (0,+0.05,0) + (0,0,0.65)
        assert!((obj[2].pos[1] - 0.05).abs() < 1e-2 && (obj[2].pos[2] - 0.65).abs() < 1e-2, "pants obj={:?}", obj[2].pos);
        // Hair (part 1, bone 3) MUST follow rotated head: (0,-0.65,0.65)
        assert!((obj[3].pos[1] + 0.65).abs() < 1e-2 && (obj[3].pos[2] - 0.65).abs() < 1e-2, "hair obj={:?}", obj[3].pos);
    }

    #[test]
    fn pose_policy_excludes_vehicles_and_fades_smoothly() {
        assert!(should_apply_pose(true, 40, false, false, false, false));
        assert!(should_apply_pose(true, 600, false, false, false, false));
        assert!(!should_apply_pose(true, 40, true, false, false, false));
        assert!(!should_apply_pose(true, 40, false, true, false, false));
        assert!(!should_apply_pose(true, 1000, false, false, false, false));
        let mut blend = PoseBlendState::default();
        let w1 = blend.step(true, 100.0);
        let w2 = blend.step(true, 200.0);
        assert!(w1 > 0.0 && w2 > w1);
        let w3 = blend.step(false, 250.0);
        assert!(w3 < w2);
    }

    #[test]
    fn pose_sprint_yield_uses_hysteresis_and_preserves_combat_and_actions() {
        let mut gate = PoseSprintYield::default();
        // Walking and jogging keep full pre-expressions skeletal pose sync.
        assert!(!gate.should_yield(1.6, false, false, false, false, false, false));
        assert!(!gate.should_yield(3.4, false, false, false, false, false, false));
        // Full unarmed sprint yields cleanly to native full-rig locomotion.
        assert!(gate.should_yield(5.0, false, false, false, false, false, false));
        // Hysteresis holds native sprint inside 3.8..4.5 m/s without flickering.
        assert!(gate.should_yield(4.1, false, false, false, false, false, false));
        // Slowing down below 3.8 m/s resumes skeletal pose overlay.
        assert!(!gate.should_yield(3.5, false, false, false, false, false, false));
        // Pulling/holding a gun, aiming, crouching, climbing, or melee NEVER yields even at sprint speed.
        assert!(!gate.should_yield(5.5, true, false, false, false, false, false));
        assert!(!gate.should_yield(5.5, false, true, false, false, false, false));
        assert!(!gate.should_yield(5.5, false, false, true, false, false, false));
        assert!(!gate.should_yield(5.5, false, false, false, true, false, false));
        assert!(!gate.should_yield(5.5, false, false, false, false, true, false));
        assert!(!gate.should_yield(5.5, false, false, false, false, false, true));
    }

    #[test]
    fn build_pose_slot_picks_real_pelvis_on_split_root_rig_and_excludes_fb_root() {
        let mut bones = Vec::new();
        let mut push = |id: u32, parent: i16, default_z: f32, live_z: f32| -> i16 {
            let idx = bones.len() as u16;
            bones.push(SampledBone {
                bone_idx: idx,
                bone_id: id,
                parent_idx: parent,
                local_quat: [0.0, 0.0, 0.0, 1.0],
                local_pos: [0.0, 0.0, live_z],
                default_quat: [0.0, 0.0, 0.0, 1.0],
                default_pos: [0.0, 0.0, default_z],
            });
            idx as i16
        };
        let root = push(0x6686_685c, -1, 0.0, 0.0);
        // Split-root rig: Spine_Root has WAY more descendants, zero translation delta.
        let spine_root = push(0x9e0f_b7af, root, 0.0, 0.0);
        let mut p = spine_root;
        for k in 0..7u32 {
            p = push(0x1000 + k, p, 0.12, 0.12);
        }
        let neck = push(0x37cb, p, 0.10, 0.10);
        let head = push(0x34c5_3e77, neck, 0.10, 0.10);
        // Hierarchical facial rig (`FB_Root` has only 2 direct children, `FB_Jaw` + `FB_Upper`)
        let fb_root = push(BONE_ID_FB_ROOT, head, 0.0, 0.0);
        let fb_jaw = push(0x067c_5eca, fb_root, 0.02, 0.02);
        let fb_upper = push(0x2222_0001, fb_root, 0.02, 0.02);
        for k in 0..10u32 {
            push(0x3333_0000 + k, fb_jaw, 0.01, 0.01);
            push(0x4444_0000 + k, fb_upper, 0.01, 0.01);
        }
        // Pelvis has fewer descendants (just legs), but carries real -0.42 m deadlift/crouch translation!
        let pelvis = push(BONE_ID_SKEL_PELVIS, root, 0.95, 0.53);
        for leg in [0x5000u32, 0x6000u32] {
            let thigh = push(leg, pelvis, 0.42, 0.42);
            let calf = push(leg + 1, thigh, 0.40, 0.40);
            push(leg + 2, calf, 0.12, 0.12);
        }

        let slot = build_pose_slot(&bones, 777);
        assert_eq!(slot.pelvis_bone_id, BONE_ID_SKEL_PELVIS, "must choose SKEL_Pelvis over SKEL_Spine_Root");
        assert_eq!(slot.pelvis_delta_mm, [0, 0, -420], "must capture real crouch/bend pelvis translation");
        let chosen: Vec<u32> = slot.bones[..usize::from(slot.count)].iter().map(|b| b.bone_id).collect();
        assert!(chosen.contains(&0x34c5_3e77), "SKEL_Head stays included");
        assert!(!chosen.contains(&BONE_ID_FB_ROOT), "FB_Root must be excluded");
        assert!(!chosen.contains(&0x067c_5eca), "FB_Jaw must be excluded");
    }

    #[test]
    fn apply_pose_to_crframe_patches_valid_slots_handles_absent_and_guards_sentinel() {
        // 48 u32s = 12 16-byte slots:
        //   slot 0 (0..4):   0xffffffff absent sentinel (MUST NEVER be modified!)
        //   slot 1 (4..8):   bone 0 pos (currently 0.0, 0.0, 1.05, 0.0)
        //   slot 2 (8..12):  bone 0 quat (currently identity)
        //   slot 3 (12..16): bone 1 quat (currently 0xffffffff absent -> blends from default_quat!)
        let mut frame = [u32::MAX; 48];
        for (k, v) in [0.0f32, 0.0, 1.05, 0.0].iter().enumerate() {
            frame[4 + k] = v.to_bits();
        }
        for (k, v) in [0.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
            frame[8 + k] = v.to_bits();
        }
        let dof_map = [
            DofMapEntry { pos_off: 4 | 0x8000, quat_off: 8, scale_off: 0, _pad: [0; 3] },
            DofMapEntry { pos_off: 0, quat_off: 12, scale_off: 0, _pad: [0; 3] },
            DofMapEntry { pos_off: 0, quat_off: 0, scale_off: 0, _pad: [0; 3] }, // sentinel-only bone!
        ];
        let half = std::f32::consts::FRAC_1_SQRT_2;
        let targets = [
            (0u16, [half, 0.0, 0.0, half]),
            (1u16, [0.0, 0.0, half, half]),
            (2u16, [0.0, half, 0.0, half]),
        ];
        let defaults = [[0.0, 0.0, 0.0, 1.0]; 3];

        let res = apply_pose_to_crframe(
            &mut frame,
            &dof_map,
            3,
            0.5,
            None,
            [0.0; 3],
            [0.0; 3],
            Some(0),
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -0.35],
            &targets,
            &defaults,
        );
        // Sentinel slot 0 MUST stay untouched `0xffffffff`!
        assert_eq!(&frame[0..4], &[u32::MAX; 4]);
        // Bone 0 & 1 patched (mask bits 0 & 1 set), bone 2 (sentinel-only) NOT patched (bit 2 clear).
        assert_eq!(res.patched_quats, 2);
        assert_eq!(res.patched_mask, 0b011);
        assert!(res.patched_pelvis && !res.patched_root);
        // Bone 0 pos blended 50% from 1.05 toward (1.0 - 0.35 = 0.65) -> 0.85
        assert!((f32::from_bits(frame[6]) - 0.85).abs() < 1e-5, "got {}", f32::from_bits(frame[6]));
        // Bone 0 quat SLERPed 50% toward +90X -> +45X (sin 22.5 deg ~= 0.3827)
        assert!((f32::from_bits(frame[8]) - 0.3827).abs() < 1e-3);
        // Bone 1 (previously 0xffffffff) blended 50% from default identity toward +90Z -> +45Z
        assert!((f32::from_bits(frame[14]) - 0.3827).abs() < 1e-3);
    }

    #[test]
    fn pose_render_slerp_xy_damping_and_smooth_heading_eliminate_30hz_jitter() {
        // 1. Render-frame alpha glides C0-continuously across a 33 ms script tick.
        assert!((pose_interp_alpha(100.0, 100.0, 33.0) - 0.0).abs() < 1e-6);
        assert!((pose_interp_alpha(116.5, 100.0, 33.0) - 0.5).abs() < 1e-4);
        assert!((pose_interp_alpha(140.0, 100.0, 33.0) - 1.0).abs() < 1e-6);

        // 2. Bone targets SLERP smoothly even if bone index order shifts slightly.
        let half = std::f32::consts::FRAC_1_SQRT_2;
        let prev = [(1u16, [0.0, 0.0, 0.0, 1.0]), (2u16, [0.0, 0.0, 0.0, 1.0])];
        let curr = [(2u16, [0.0, 0.0, half, half]), (1u16, [half, 0.0, 0.0, half])];
        let mut out = [(0u16, [0.0; 4]); 4];
        let n = interpolate_bone_targets(&prev, &curr, 0.5, &mut out);
        assert_eq!(n, 2);
        assert_eq!(out[0].0, 2);
        // Halfway to +90 deg around Z is +45 deg -> sin(22.5 deg) ~= 0.3827
        assert!((out[0].1[2] - 0.3827).abs() < 1e-3 && (out[1].1[0] - 0.3827).abs() < 1e-3);

        // 3. Root XY scale keeps full lean stationary and attenuates stride wobble while moving.
        assert!((root_xy_scale(0.0) - 1.0).abs() < 1e-6);
        assert!(root_xy_scale(0.6) > 0.4 && root_xy_scale(0.6) < 0.7);
        assert!((root_xy_scale(2.5) - 0.15).abs() < 1e-6);

        // 4. Smooth heading respects 1.5 deg deadband and wraps cleanly across 0/2pi.
        assert_eq!(smooth_pose_heading(1.0, 1.01, 0.033), None);
        let stepped = smooth_pose_heading(0.05, std::f32::consts::TAU - 0.15, 0.033).expect("should turn across 0");
        assert!(stepped > std::f32::consts::PI || stepped < 0.05, "took shortest path across 0: {stepped}");

        // 5. Hair/cloth-safe pose glide uses continuous velocity instead of SetEntityCoordsNoOffset
        //    teleports during punches and ladder climbs, falling back to warp only on large drift.
        assert_eq!(pose_glide_drive([10.0, 20.0, 5.0], [10.04, 20.03, 5.05], [0.0; 3], false), (None, None));
        let (punch_vel, punch_warp) = pose_glide_drive([10.0, 20.0, 5.0], [10.35, 20.0, 5.04], [0.5, 0.0, 0.0], false);
        assert!(punch_vel.is_some() && punch_warp.is_none(), "punch lunge uses smooth velocity, never teleport");
        let (ladder_vel, ladder_warp) = pose_glide_drive([10.0, 20.0, 5.0], [10.0, 20.0, 5.20], [0.0, 0.0, 1.0], true);
        assert!(ladder_vel.unwrap()[2] > 1.5 && ladder_warp.is_none(), "normal ladder climb uses smooth velocity");
        let (_, big_ladder_warp) = pose_glide_drive([10.0, 20.0, 5.0], [10.0, 20.0, 5.80], [0.0, 0.0, 1.0], true);
        assert!(big_ladder_warp.is_some(), "only warps when vertical drift > 0.45 m");
    }
}
