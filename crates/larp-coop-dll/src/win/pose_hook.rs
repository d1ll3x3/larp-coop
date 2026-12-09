//! Lock-free universal skeletal pose reader, pre-expressions `crFrame` hook (`+0x48b_3530`),
//! and `crSkeleton::PoseFromFrameAndUpdate` hook (`+0x4da_5740`).
//!
//! - **Sender (script thread)**: [`sample_local_pose`] inspects the local player's
//!   `crSkeleton` + `crSkeletonData` (`vtable[+0xa8]` / `Site::GetEntitySkeleton`) and packs
//!   up to [`MAX_POSE_BONES`] core body bone local rotations + root/pelvis translation deltas.
//! - **Receiver (script thread)**: [`publish_remote_pose`] resolves incoming `bone_id`s
//!   against the target ped's own `crSkeletonData` hash table (retaining native limb lengths
//!   and bind defaults) and writes a lock-free seqlock entry keyed by `crSkeleton*` pointer
//!   (`MAX_SYNC_SKELETONS = 16`, covering all 4 remote players plus up to 12 close synced NPCs).
//! - **Pre-expressions anim-worker hook (`+0x48b_3530`)**: [`expr_pose_hook`] runs BEFORE
//!   `crExpressions` evaluates, blending synced core `SKEL_*` joints + root/pelvis positions
//!   directly into `crFrame` via the engine's `dof_map` (`12` bytes/bone) so the title's own
//!   expression graphs and cloth solver (`0x48aa_a10`) compute every secondary `MH_*`, `RB_*`,
//!   and multi-part clothing deformer bone natively.
//! - **Pose-update anim-worker hook (`+0x4da_5740`)**: [`skeleton_pose_hook`] injects into
//!   `crFrame` before `PoseFromFrameAndUpdate` whenever no expression job ran on that frame,
//!   and falls back to selective post-pose `crSkeleton` patching only for bones absent from
//!   `dof_map` (`quat_off == 0`). Non-synced skeletons exit in one relaxed atomic load (~1 ns).

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

use coop_ipc::{MAX_POSE_BONES, PoseSlot};
use coop_proto::pose::{decode_delta_mm, unpack_quat};

use super::rt;
use crate::layout;
use crate::native::Entity;
use crate::pose::{
    DofMapEntry, MAX_SKEL_BONES, QTransform, SampledBone, apply_pose_local, apply_pose_to_crframe, build_pose_slot,
    interpolate_bone_targets, lerp3, pose_interp_alpha, recompute_object_transforms, root_xy_scale,
};

/// Total concurrent skeletons supported (slots `0..4` = remote players, `4..16` = future NPCs).
pub const MAX_SYNC_SKELETONS: usize = 16;

/// Trampoline address of the original `crSkeleton::PoseFromFrameAndUpdate` (`+0x4da_5740`).
pub static ORIGINAL_SKELETON_POSE: AtomicUsize = AtomicUsize::new(0);
/// Trampoline address of the original `crmtComposer` expression job (`+0x48b_3530`).
pub static ORIGINAL_EXPR_JOB: AtomicUsize = AtomicUsize::new(0);
/// Verified address of `crSkeleton::Update(crSkeleton*)` (`+0x4da_4db0`), recomputing ALL parts
/// (`part 0..num_parts`, `extra_parents` + LOD-culled ancestor bind chains) with zero locks.
pub static SKELETON_UPDATE_FN: AtomicUsize = AtomicUsize::new(0);
/// Whether the inline skeleton hook (`+0x4da_5740`) was installed cleanly on this build.
pub static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
/// Whether the pre-expressions `crFrame` hook (`+0x48b_3530`) was installed cleanly on this build.
pub static EXPR_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
/// Count of currently active slots in [`POSE_SLOTS`] for O(1) fast-path exit.
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static LOGGED_LOCAL_SKEL: AtomicBool = AtomicBool::new(false);
static LOGGED_LOCAL_FAIL: AtomicBool = AtomicBool::new(false);
static LOGGED_REMOTE_POSE: AtomicBool = AtomicBool::new(false);
static HOOK_CALLED_COUNT: AtomicUsize = AtomicUsize::new(0);
static HOOK_APPLIED_COUNT: AtomicUsize = AtomicUsize::new(0);
static EXPR_HOOK_CALLED_COUNT: AtomicUsize = AtomicUsize::new(0);
static EXPR_HOOK_APPLIED_COUNT: AtomicUsize = AtomicUsize::new(0);
static FRAME_FALLBACK_APPLIED_COUNT: AtomicUsize = AtomicUsize::new(0);
static SKEL_FALLBACK_APPLIED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Hard upper bound on `u32` words probed from `crFrame` when `frame_data` byte size is not passed directly.
const MAX_CRFRAME_U32S: usize = 16_384;

#[derive(Clone, Copy)]
struct ResolvedPose {
    weight: f32,
    root_idx: u16,
    pelvis_idx: u16,
    count: u8,
    root_default_pos: [f32; 3],
    root_delta: [f32; 3],
    pelvis_default_pos: [f32; 3],
    pelvis_delta: [f32; 3],
    bones: [(u16, [f32; 4]); MAX_POSE_BONES],
    default_quats: [[f32; 4]; MAX_POSE_BONES],
}

impl Default for ResolvedPose {
    fn default() -> Self {
        Self {
            weight: 0.0,
            root_idx: u16::MAX,
            pelvis_idx: u16::MAX,
            count: 0,
            root_default_pos: [0.0; 3],
            root_delta: [0.0; 3],
            pelvis_default_pos: [0.0; 3],
            pelvis_delta: [0.0; 3],
            bones: [(u16::MAX, [0.0, 0.0, 0.0, 1.0]); MAX_POSE_BONES],
            default_quats: [[0.0, 0.0, 0.0, 1.0]; MAX_POSE_BONES],
        }
    }
}

#[derive(Clone, Copy)]
struct PosePair {
    has_prev: bool,
    curr_at_ms: f64,
    span_ms: f64,
    last_time_ms: u32,
    prev: ResolvedPose,
    curr: ResolvedPose,
}

impl PosePair {
    const fn empty() -> Self {
        let empty_pose = ResolvedPose {
            weight: 0.0,
            root_idx: u16::MAX,
            pelvis_idx: u16::MAX,
            count: 0,
            root_default_pos: [0.0; 3],
            root_delta: [0.0; 3],
            pelvis_default_pos: [0.0; 3],
            pelvis_delta: [0.0; 3],
            bones: [(u16::MAX, [0.0, 0.0, 0.0, 1.0]); MAX_POSE_BONES],
            default_quats: [[0.0, 0.0, 0.0, 1.0]; MAX_POSE_BONES],
        };
        Self { has_prev: false, curr_at_ms: 0.0, span_ms: 33.0, last_time_ms: 0, prev: empty_pose, curr: empty_pose }
    }
}

struct PoseTargetSlot {
    skel_ptr: AtomicUsize,
    seq: AtomicU32,
    data: UnsafeCell<PosePair>,
    /// `frame_buf` address patched by [`expr_pose_hook`] for this skeleton's in-flight frame
    /// (`0` once consumed by [`skeleton_pose_hook`] or cleared).
    expr_patched_frame: AtomicUsize,
    expr_patched_mask: AtomicU64,
    expr_patched_root: AtomicBool,
    expr_patched_pelvis: AtomicBool,
}

// SAFETY: `data` is exclusively written by the single script thread under the odd-seq
// seqlock protocol, and only copied out by animation-worker hooks when `seq` is even and unchanged.
unsafe impl Sync for PoseTargetSlot {}

impl PoseTargetSlot {
    const fn new() -> Self {
        Self {
            skel_ptr: AtomicUsize::new(0),
            seq: AtomicU32::new(0),
            data: UnsafeCell::new(PosePair::empty()),
            expr_patched_frame: AtomicUsize::new(0),
            expr_patched_mask: AtomicU64::new(0),
            expr_patched_root: AtomicBool::new(false),
            expr_patched_pelvis: AtomicBool::new(false),
        }
    }

    fn write_sample(&self, skel_ptr: usize, pose: ResolvedPose, pose_time_ms: u32, now_ms: f64) {
        let prev_ptr = self.skel_ptr.load(Ordering::Relaxed);
        // SAFETY: single writer (script thread) owns `self.data` before incrementing `seq`.
        let cur_pair = unsafe { std::ptr::read(self.data.get()) };
        let next_pair = if prev_ptr != skel_ptr || !cur_pair.has_prev && cur_pair.curr_at_ms <= 0.0 {
            PosePair { has_prev: false, curr_at_ms: now_ms, span_ms: 33.0, last_time_ms: pose_time_ms, prev: pose, curr: pose }
        } else if pose_time_ms == cur_pair.last_time_ms && now_ms - cur_pair.curr_at_ms < 250.0 {
            // Same pose tick (only blend weight may be advancing): keep interpolation timeline smooth.
            let mut p = cur_pair;
            p.curr.weight = pose.weight;
            p
        } else {
            let dt = (now_ms - cur_pair.curr_at_ms).clamp(16.0, 90.0);
            let span_ms = if now_ms - cur_pair.curr_at_ms <= 250.0 {
                (cur_pair.span_ms * 0.7 + dt * 0.3).clamp(18.0, 85.0)
            } else {
                33.0
            };
            let continuous = now_ms - cur_pair.curr_at_ms <= 250.0;
            PosePair {
                has_prev: continuous,
                curr_at_ms: now_ms,
                span_ms,
                last_time_ms: pose_time_ms,
                prev: if continuous { cur_pair.curr } else { pose },
                curr: pose,
            }
        };

        let s = self.seq.load(Ordering::Relaxed);
        let odd = (s + 1) | 1;
        self.seq.store(odd, Ordering::Release);
        fence(Ordering::Release);
        // SAFETY: single writer (script thread); readers retry while `seq` is odd.
        unsafe {
            std::ptr::write(self.data.get(), next_pair);
        }
        fence(Ordering::Release);
        self.seq.store(odd.wrapping_add(1), Ordering::Release);
        self.skel_ptr.store(skel_ptr, Ordering::Release);
        if prev_ptr == 0 && skel_ptr != 0 {
            ACTIVE_COUNT.fetch_add(1, Ordering::Relaxed);
        } else if prev_ptr != 0 && skel_ptr == 0 {
            ACTIVE_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn clear(&self) {
        self.expr_patched_frame.store(0, Ordering::Release);
        let prev = self.skel_ptr.swap(0, Ordering::Release);
        if prev != 0 {
            ACTIVE_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn read_if_match(&self, skel_ptr: usize) -> Option<PosePair> {
        if self.skel_ptr.load(Ordering::Acquire) != skel_ptr {
            return None;
        }
        for _ in 0..2 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                continue;
            }
            // SAFETY: POD copy; validated by matching `s2 == s1` after Acquire fence.
            let copy = unsafe { std::ptr::read_volatile(self.data.get()) };
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 && self.skel_ptr.load(Ordering::Acquire) == skel_ptr {
                return Some(copy);
            }
        }
        None
    }
}

static POSE_SLOTS: [PoseTargetSlot; MAX_SYNC_SKELETONS] = [const { PoseTargetSlot::new() }; MAX_SYNC_SKELETONS];

#[inline]
fn valid_ptr(p: usize, align: usize) -> bool {
    (0x1_0000..0x0000_7fff_ffff_0000).contains(&p) && p.is_multiple_of(align)
}

/// Clears a stand-in or NPC pose slot (`0..MAX_SYNC_SKELETONS`).
pub fn clear_slot(slot_idx: usize) {
    if let Some(slot) = POSE_SLOTS.get(slot_idx) {
        slot.clear();
    }
}

/// Clears all pose slots (called on disconnect / teardown).
pub fn clear_all_slots() {
    for slot in &POSE_SLOTS {
        slot.clear();
    }
}

/// Diagnostic counters for the pose hooks:
/// `(pose_calls, pose_overlays, expr_calls, expr_pre_applied, frame_fb_applied, skel_fb_applied)`.
pub fn hook_stats() -> (usize, usize, usize, usize, usize, usize) {
    (
        HOOK_CALLED_COUNT.load(Ordering::Relaxed),
        HOOK_APPLIED_COUNT.load(Ordering::Relaxed),
        EXPR_HOOK_CALLED_COUNT.load(Ordering::Relaxed),
        EXPR_HOOK_APPLIED_COUNT.load(Ordering::Relaxed),
        FRAME_FALLBACK_APPLIED_COUNT.load(Ordering::Relaxed),
        SKEL_FALLBACK_APPLIED_COUNT.load(Ordering::Relaxed),
    )
}

fn find_slot(skel_addr: usize) -> Option<(&'static PoseTargetSlot, PosePair)> {
    for slot in &POSE_SLOTS {
        if let Some(pair) = slot.read_if_match(skel_addr) {
            return Some((slot, pair));
        }
    }
    None
}

struct InterpPose {
    weight: f32,
    cnt: usize,
    root_idx: Option<u16>,
    pelvis_idx: Option<u16>,
    root_default_pos: [f32; 3],
    root_delta: [f32; 3],
    pelvis_default_pos: [f32; 3],
    pelvis_delta: [f32; 3],
    bones: [(u16, [f32; 4]); MAX_POSE_BONES],
    default_quats: [[f32; 4]; MAX_POSE_BONES],
}

fn interpolate_pair(pair: &PosePair) -> Option<InterpPose> {
    let alpha = if pair.has_prev {
        pose_interp_alpha(super::clock_ms(), pair.curr_at_ms, pair.span_ms)
    } else {
        1.0
    };
    let weight = if pair.has_prev {
        pair.prev.weight + (pair.curr.weight - pair.prev.weight) * alpha
    } else {
        pair.curr.weight
    };
    let curr_cnt = usize::from(pair.curr.count).min(MAX_POSE_BONES);
    if weight <= 1e-4 || curr_cnt == 0 {
        return None;
    }
    let prev_cnt = usize::from(pair.prev.count).min(MAX_POSE_BONES);
    let mut bones = [(u16::MAX, [0.0, 0.0, 0.0, 1.0]); MAX_POSE_BONES];
    let cnt = if pair.has_prev {
        interpolate_bone_targets(&pair.prev.bones[..prev_cnt], &pair.curr.bones[..curr_cnt], alpha, &mut bones)
    } else {
        bones[..curr_cnt].copy_from_slice(&pair.curr.bones[..curr_cnt]);
        curr_cnt
    };
    let root_delta = if pair.has_prev && pair.prev.root_idx == pair.curr.root_idx {
        lerp3(pair.prev.root_delta, pair.curr.root_delta, alpha)
    } else {
        pair.curr.root_delta
    };
    let pelvis_delta = if pair.has_prev && pair.prev.pelvis_idx == pair.curr.pelvis_idx {
        lerp3(pair.prev.pelvis_delta, pair.curr.pelvis_delta, alpha)
    } else {
        pair.curr.pelvis_delta
    };
    Some(InterpPose {
        weight,
        cnt,
        root_idx: (pair.curr.root_idx != u16::MAX).then_some(pair.curr.root_idx),
        pelvis_idx: (pair.curr.pelvis_idx != u16::MAX).then_some(pair.curr.pelvis_idx),
        root_default_pos: pair.curr.root_default_pos,
        root_delta,
        pelvis_default_pos: pair.curr.pelvis_default_pos,
        pelvis_delta,
        bones,
        default_quats: pair.curr.default_quats,
    })
}

/// Inline hook on the `crmtComposer` expression-evaluation job (`+0x48b_3530`).
///
/// Injects SLERP-interpolated core `SKEL_*` rotations and `SKEL_ROOT` / `SKEL_Pelvis` positions
/// directly into `crFrame` BEFORE `crExpressions` evaluates, so the title's own expression graphs
/// and cloth simulation (`0x48aa_a10`) compute every `MH_*`, `RB_*`, and multi-part outfit bone
/// natively with zero post-pose skew.
///
/// # Safety
/// Called on animation worker threads with `(job: *mut u8) -> u8`. Must never allocate, lock, or panic.
pub extern "system" fn expr_pose_hook(job: *mut u8) -> u8 {
    EXPR_HOOK_CALLED_COUNT.fetch_add(1, Ordering::Relaxed);
    let job_addr = job as usize;
    if ACTIVE_COUNT.load(Ordering::Relaxed) != 0 && valid_ptr(job_addr, 8) {
        // SAFETY: job struct fields verified in build `1.0.2.1` (`0x02_df9e..0x02_e025`, `0x48b_3530`).
        unsafe {
            let skel_comp = std::ptr::read((job_addr + layout::EXPR_JOB_SKEL_COMP) as *const usize);
            if valid_ptr(skel_comp, 8) {
                let skel_addr = std::ptr::read((skel_comp + layout::SKEL_COMP_SKEL) as *const usize);
                if valid_ptr(skel_addr, 8)
                    && let Some((slot_ref, pair)) = find_slot(skel_addr)
                    && let Some(ip) = interpolate_pair(&pair)
                {
                    let frame_buf = std::ptr::read((job_addr + layout::EXPR_JOB_FRAME_BUF) as *const usize);
                    let frame_data = std::ptr::read((job_addr + layout::EXPR_JOB_FRAME_DATA) as *const usize);
                    let dof_map_ptr_addr = std::ptr::read((job_addr + layout::EXPR_JOB_DOF_MAP_PTR) as *const usize);
                    if valid_ptr(frame_buf, 16)
                        && valid_ptr(frame_data, 8)
                        && valid_ptr(dof_map_ptr_addr, 8)
                        && slot_ref.expr_patched_frame.load(Ordering::Acquire) != frame_buf
                    {
                        let frame_bytes = usize::from(std::ptr::read((frame_data + layout::FRAME_DATA_BYTE_SIZE) as *const u16));
                        let dof_entry = std::ptr::read(dof_map_ptr_addr as *const usize);
                        let part0_bones_i = std::ptr::read((skel_addr + layout::SKEL_PART0_BONES) as *const i32);
                        if (32..=MAX_CRFRAME_U32S * 4).contains(&frame_bytes)
                            && valid_ptr(dof_entry, 8)
                            && (1..=MAX_SKEL_BONES as i32).contains(&part0_bones_i)
                        {
                            let dof_map_addr = dof_entry + layout::DOF_MAP_ENTRY_HEADER;
                            let part0_bones = part0_bones_i as usize;
                            let frame_u32s = std::slice::from_raw_parts_mut(frame_buf as *mut u32, frame_bytes / 4);
                            let dof_slice = std::slice::from_raw_parts(dof_map_addr as *const DofMapEntry, part0_bones);
                            let res = apply_pose_to_crframe(
                                frame_u32s,
                                dof_slice,
                                part0_bones,
                                ip.weight,
                                ip.root_idx,
                                ip.root_default_pos,
                                ip.root_delta,
                                ip.pelvis_idx,
                                ip.pelvis_default_pos,
                                ip.pelvis_delta,
                                &ip.bones[..ip.cnt],
                                &ip.default_quats[..ip.cnt],
                            );
                            if res.patched_quats > 0 || res.patched_root || res.patched_pelvis {
                                slot_ref.expr_patched_mask.store(res.patched_mask, Ordering::Relaxed);
                                slot_ref.expr_patched_root.store(res.patched_root, Ordering::Relaxed);
                                slot_ref.expr_patched_pelvis.store(res.patched_pelvis, Ordering::Relaxed);
                                slot_ref.expr_patched_frame.store(frame_buf, Ordering::Release);
                                EXPR_HOOK_APPLIED_COUNT.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }
    }
    let orig_addr = ORIGINAL_EXPR_JOB.load(Ordering::Relaxed);
    if orig_addr != 0 {
        // SAFETY: verified trampoline copy of `0x48b_3530`'s 8-byte prologue + jump back.
        unsafe {
            let orig: unsafe extern "system" fn(*mut u8) -> u8 = std::mem::transmute(orig_addr);
            orig(job)
        }
    } else {
        1
    }
}

/// Inline hook on `crSkeleton::PoseFromFrameAndUpdate` (`+0x4da_5740`).
///
/// # Safety
/// Called by the title's animation jobs with `(crSkeleton*, frame_data*, dof_map*)`.
/// Must never allocate, panic, block, or acquire locks.
pub extern "system" fn skeleton_pose_hook(skel: *mut u8, frame: *mut u8, dof_map: *mut u8) {
    HOOK_CALLED_COUNT.fetch_add(1, Ordering::Relaxed);
    let skel_addr = skel as usize;
    let frame_addr = frame as usize;
    let dof_map_addr = dof_map as usize;

    // 1. Check whether this skeleton is synced BEFORE running `orig` so we can either consume
    //    `expr_pose_hook`'s pre-expressions `crFrame` patch OR patch `crFrame` right before
    //    `PoseFromFrameAndUpdate` (ensuring downstream `0x48aa_a10` cloth still sees our pose).
    let mut active_interp: Option<InterpPose> = None;
    let mut patched_mask = 0u64;
    let mut patched_root = false;
    let mut patched_pelvis = false;

    if ACTIVE_COUNT.load(Ordering::Relaxed) != 0
        && valid_ptr(skel_addr, 8)
        && let Some((slot_ref, pair)) = find_slot(skel_addr)
        && let Some(ip) = interpolate_pair(&pair)
    {
        let prev_frame = slot_ref.expr_patched_frame.swap(0, Ordering::AcqRel);
        if prev_frame != 0 && prev_frame == frame_addr {
            patched_mask = slot_ref.expr_patched_mask.load(Ordering::Relaxed);
            patched_root = slot_ref.expr_patched_root.load(Ordering::Relaxed);
            patched_pelvis = slot_ref.expr_patched_pelvis.load(Ordering::Relaxed);
        } else if valid_ptr(frame_addr, 16) && valid_ptr(dof_map_addr, 4) {
            // SAFETY: `frame` and `dof_map` are owned exclusively by this animation job right before `orig`.
            unsafe {
                let part0_bones_i = std::ptr::read((skel_addr + layout::SKEL_PART0_BONES) as *const i32);
                if (1..=MAX_SKEL_BONES as i32).contains(&part0_bones_i) {
                    let part0_bones = part0_bones_i as usize;
                    let dof_slice = std::slice::from_raw_parts(dof_map_addr as *const DofMapEntry, part0_bones);
                    // Derive tight frame word count from the engine's own `dof_map` entries (`orig` reads all of these).
                    let mut max_u32s = 0usize;
                    for entry in dof_slice {
                        for raw_off in [entry.pos_off, entry.quat_off, entry.scale_off] {
                            let off = usize::from(raw_off & 0x7fff);
                            if off >= 4 && off.is_multiple_of(4) && off + 4 <= MAX_CRFRAME_U32S {
                                max_u32s = max_u32s.max(off + 4);
                            }
                        }
                    }
                    if max_u32s >= 8 {
                        let frame_u32s = std::slice::from_raw_parts_mut(frame_addr as *mut u32, max_u32s);
                        let res = apply_pose_to_crframe(
                            frame_u32s,
                            dof_slice,
                            part0_bones,
                            ip.weight,
                            ip.root_idx,
                            ip.root_default_pos,
                            ip.root_delta,
                            ip.pelvis_idx,
                            ip.pelvis_default_pos,
                            ip.pelvis_delta,
                            &ip.bones[..ip.cnt],
                            &ip.default_quats[..ip.cnt],
                        );
                        patched_mask = res.patched_mask;
                        patched_root = res.patched_root;
                        patched_pelvis = res.patched_pelvis;
                        if res.patched_quats > 0 || res.patched_root || res.patched_pelvis {
                            FRAME_FALLBACK_APPLIED_COUNT.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        active_interp = Some(ip);
    }

    // 2. Run the original `crSkeleton::PoseFromFrameAndUpdate` so all 9 parts, LOD remap, face,
    //    fingers, and expression-computed clothing/muscle helper bones update natively from `frame`.
    let orig_addr = ORIGINAL_SKELETON_POSE.load(Ordering::Relaxed);
    if orig_addr != 0 {
        // SAFETY: verified trampoline copy of `0x4da_5740`'s 8-byte prologue + jump back.
        unsafe {
            let orig: unsafe extern "system" fn(*mut u8, *mut u8, *mut u8) = std::mem::transmute(orig_addr);
            orig(skel, frame, dof_map);
        }
    }

    let Some(ip) = active_interp else {
        return;
    };

    // 3. Selective post-pose fallback: ONLY patch bones whose `dof_map` slot was absent (`quat_off == 0`)
    //    so we never clobber `crExpressions` output when `crFrame` already carried every bone.
    let mut missing_bones = [(u16::MAX, [0.0, 0.0, 0.0, 1.0]); MAX_POSE_BONES];
    let mut missing_cnt = 0usize;
    for i in 0..ip.cnt {
        let covered = i < 64 && (patched_mask & (1u64 << i)) != 0;
        if !covered {
            missing_bones[missing_cnt] = ip.bones[i];
            missing_cnt += 1;
        }
    }
    let missing_root = if patched_root { None } else { ip.root_idx };
    let missing_pelvis = if patched_pelvis { None } else { ip.pelvis_idx };

    if missing_cnt == 0 && missing_root.is_none() && missing_pelvis.is_none() {
        HOOK_APPLIED_COUNT.fetch_add(1, Ordering::Relaxed);
        return;
    }

    // SAFETY: calling thread owns exclusive write access to `skel`'s bone buffer right after `orig`.
    unsafe {
        let buf_ptr = std::ptr::read((skel_addr + layout::SKEL_BUF) as *const usize);
        let num_parts = std::ptr::read((skel_addr + layout::SKEL_NUM_PARTS) as *const i32);
        let part0_ptr = std::ptr::read((skel_addr + layout::SKEL_PARTS) as *const usize);
        let part0_bones_i = std::ptr::read((skel_addr + layout::SKEL_PART0_BONES) as *const i32);
        let total_bones_i = std::ptr::read((skel_addr + layout::SKEL_TOTAL_BONES) as *const i32);
        let active_slots_i = std::ptr::read((skel_addr + layout::SKEL_ACTIVE_SLOTS) as *const i32);

        if !valid_ptr(buf_ptr, 16)
            || !valid_ptr(part0_ptr, 8)
            || num_parts < 1
            || !(1..=MAX_SKEL_BONES as i32).contains(&active_slots_i)
            || !(1..=MAX_SKEL_BONES as i32).contains(&total_bones_i)
        {
            return;
        }
        let sd_num_bones = usize::from(std::ptr::read((part0_ptr + layout::SKEL_DATA_NUM_BONES) as *const u16));
        if sd_num_bones == 0 || sd_num_bones > MAX_SKEL_BONES {
            return;
        }
        let active_slots = active_slots_i as usize;
        let total_bones = (total_bones_i as usize).max(sd_num_bones).min(MAX_SKEL_BONES);
        let part0_bones = (part0_bones_i.max(0) as usize).min(sd_num_bones).min(total_bones);
        let stride = layout::SKEL_QTRANSFORM_STRIDE;

        let local_slice = std::slice::from_raw_parts_mut(buf_ptr as *mut QTransform, active_slots);
        let remap_slice = std::slice::from_raw_parts((buf_ptr + active_slots * stride * 2 + stride) as *const i16, total_bones);

        if !apply_pose_local(
            local_slice,
            remap_slice,
            part0_bones,
            ip.weight,
            missing_root,
            ip.root_default_pos,
            ip.root_delta,
            missing_pelvis,
            ip.pelvis_default_pos,
            ip.pelvis_delta,
            &missing_bones[..missing_cnt],
        ) {
            return;
        }

        let update_fn = SKELETON_UPDATE_FN.load(Ordering::Relaxed);
        if update_fn != 0 {
            let skel_update: unsafe extern "system" fn(*mut u8) = std::mem::transmute(update_fn);
            skel_update(skel);
        } else {
            let parents_ptr = std::ptr::read((part0_ptr + layout::SKEL_DATA_PARENTS) as *const usize);
            if !valid_ptr(parents_ptr, 2) {
                return;
            }
            let extra_count = total_bones.saturating_sub(part0_bones);
            let extra_parents_ptr = std::ptr::read((skel_addr + layout::SKEL_EXTRA_PARENTS) as *const usize);
            let extra_parents_slice = if extra_count > 0 && valid_ptr(extra_parents_ptr, 2) {
                std::slice::from_raw_parts(extra_parents_ptr as *const i16, extra_count)
            } else {
                &[]
            };
            let root_ref = &*((buf_ptr + active_slots * stride) as *const QTransform);
            let obj_slice = std::slice::from_raw_parts_mut((buf_ptr + active_slots * stride + stride) as *mut QTransform, active_slots);
            let parents_slice = std::slice::from_raw_parts(parents_ptr as *const i16, part0_bones);
            recompute_object_transforms(
                local_slice,
                obj_slice,
                root_ref,
                remap_slice,
                parents_slice,
                extra_parents_slice,
                part0_bones,
                total_bones,
            );
        }
        fence(Ordering::Release);
        SKEL_FALLBACK_APPLIED_COUNT.fetch_add(1, Ordering::Relaxed);
        HOOK_APPLIED_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Looks up `bone_id` in `crSkeletonData`'s open-addressing hash table (`+0x18`/`+0x1c`/`+0x20`),
/// matching build `1.0.2.1`'s `0x140047dc0` exactly.
unsafe fn find_bone_index(part0_ptr: usize, sd_num_bones: usize, bone_id: u32) -> Option<u16> {
    if bone_id == u32::MAX || !valid_ptr(part0_ptr, 8) {
        return None;
    }
    // SAFETY: `part0_ptr` validated as `crSkeletonData*` on the script thread.
    unsafe {
        let hash_cap = std::ptr::read((part0_ptr + layout::SKEL_DATA_HASH_CAP) as *const u32);
        let hash_count = std::ptr::read((part0_ptr + layout::SKEL_DATA_HASH_COUNT) as *const u32);
        if hash_count == 0 {
            let idx = bone_id as usize;
            return (idx < sd_num_bones).then_some(idx as u16);
        }
        if hash_cap == 0 || !hash_cap.is_power_of_two() || hash_cap > 8192 {
            return None;
        }
        let table_ptr = std::ptr::read((part0_ptr + layout::SKEL_DATA_HASH_TABLE) as *const usize);
        if !valid_ptr(table_ptr, 4) {
            return None;
        }
        let mask = hash_cap - 1;
        let mut slot = bone_id & mask;
        for _ in 0..hash_cap {
            let entry_ptr = (table_ptr + (slot as usize) * 8) as *const u32;
            let key = std::ptr::read(entry_ptr);
            if key == u32::MAX {
                return None;
            }
            if key == bone_id {
                let idx = std::ptr::read(entry_ptr.add(1)) as usize;
                return (idx < sd_num_bones).then_some(idx as u16);
            }
            slot = (slot + 1) & mask;
        }
        None
    }
}

fn log_local_fail_once(msg: &str) {
    if !LOGGED_LOCAL_FAIL.swap(true, Ordering::Relaxed) {
        log!("universal pose sync: local sample skipped ({msg})");
    }
}

/// Samples the local player ped's live skeletal pose into an IPC [`PoseSlot`].
///
/// # Safety
/// Script thread; `entity` is a valid live ped handle.
pub unsafe fn sample_local_pose(entity: Entity, time_ms: u32) -> Option<PoseSlot> {
    // SAFETY: `ped_skeleton` acquires `SCRIPT_LOCK`.
    let Some(skel_addr) = (unsafe { rt::ped_skeleton(entity) }) else {
        log_local_fail_once("ped_skeleton returned None");
        return None;
    };
    if !valid_ptr(skel_addr, 8) {
        log_local_fail_once(&format!("invalid skel_addr={skel_addr:#x}"));
        return None;
    }
    // SAFETY: reading `me`'s live `crSkeleton` and `crSkeletonData` on the script thread.
    unsafe {
        let buf_ptr = std::ptr::read((skel_addr + layout::SKEL_BUF) as *const usize);
        let num_parts = std::ptr::read((skel_addr + layout::SKEL_NUM_PARTS) as *const i32);
        let part0_ptr = std::ptr::read((skel_addr + layout::SKEL_PARTS) as *const usize);
        let part0_bones_i = std::ptr::read((skel_addr + layout::SKEL_PART0_BONES) as *const i32);
        let total_bones_i = std::ptr::read((skel_addr + layout::SKEL_TOTAL_BONES) as *const i32);
        let active_slots_i = std::ptr::read((skel_addr + layout::SKEL_ACTIVE_SLOTS) as *const i32);

        if !valid_ptr(buf_ptr, 16)
            || !valid_ptr(part0_ptr, 8)
            || num_parts < 1
            || !(1..=MAX_SKEL_BONES as i32).contains(&active_slots_i)
        {
            log_local_fail_once(&format!(
                "skel header invalid: skel={skel_addr:#x} buf={buf_ptr:#x} parts={num_parts} part0={part0_ptr:#x} p0b={part0_bones_i} tot={total_bones_i} slots={active_slots_i}"
            ));
            return None;
        }

        let bones_ptr = std::ptr::read((part0_ptr + layout::SKEL_DATA_BONES) as *const usize);
        let parents_ptr = std::ptr::read((part0_ptr + layout::SKEL_DATA_PARENTS) as *const usize);
        let sd_num_bones = usize::from(std::ptr::read((part0_ptr + layout::SKEL_DATA_NUM_BONES) as *const u16));
        if !valid_ptr(bones_ptr, 8) || !valid_ptr(parents_ptr, 2) || sd_num_bones == 0 || sd_num_bones > MAX_SKEL_BONES {
            log_local_fail_once(&format!(
                "part0 data invalid: part0={part0_ptr:#x} bones={bones_ptr:#x} parents={parents_ptr:#x} sd_num={sd_num_bones} slots={active_slots_i}"
            ));
            return None;
        }

        let active_slots = active_slots_i as usize;
        let stride = layout::SKEL_QTRANSFORM_STRIDE;

        // Build `bone_idx -> bone_id` map from `crSkeletonData`'s hash table (`+0x20`),
        // falling back to identity index when `hash_count == 0`.
        let mut bone_ids = vec![u32::MAX; sd_num_bones];
        let hash_cap = std::ptr::read((part0_ptr + layout::SKEL_DATA_HASH_CAP) as *const u32);
        let hash_count = std::ptr::read((part0_ptr + layout::SKEL_DATA_HASH_COUNT) as *const u32);
        if hash_count > 0 && hash_cap > 0 && hash_cap <= 8192 {
            let table_ptr = std::ptr::read((part0_ptr + layout::SKEL_DATA_HASH_TABLE) as *const usize);
            if valid_ptr(table_ptr, 4) {
                for slot in 0..(hash_cap as usize) {
                    let entry_ptr = (table_ptr + slot * 8) as *const u32;
                    let key = std::ptr::read(entry_ptr);
                    if key != u32::MAX {
                        let idx = std::ptr::read(entry_ptr.add(1)) as usize;
                        if idx < sd_num_bones {
                            bone_ids[idx] = key;
                        }
                    }
                }
            }
        }
        for (idx, id) in bone_ids.iter_mut().enumerate() {
            if *id == u32::MAX {
                *id = idx as u32;
            }
        }

        let local_slice = std::slice::from_raw_parts(buf_ptr as *const QTransform, active_slots);
        let remap_slice = std::slice::from_raw_parts((buf_ptr + active_slots * stride * 2 + stride) as *const i16, sd_num_bones);
        let parents_slice = std::slice::from_raw_parts(parents_ptr as *const i16, sd_num_bones);

        let mut sampled = Vec::with_capacity(sd_num_bones);
        for bi in 0..sd_num_bones {
            let slot = remap_slice[bi];
            if slot < 0 || (slot as usize) >= active_slots {
                continue;
            }
            let lt = local_slice[slot as usize];
            if !lt.quat.iter().all(|c| c.is_finite()) || !lt.pos[..3].iter().all(|c| c.is_finite()) {
                continue;
            }
            let bdata = bones_ptr + bi * layout::SKEL_DATA_BONE_STRIDE;
            let default_quat = std::ptr::read(bdata as *const [f32; 4]);
            let default_pos_4 = std::ptr::read((bdata + 0x10) as *const [f32; 4]);
            sampled.push(SampledBone {
                bone_idx: bi as u16,
                bone_id: bone_ids[bi],
                parent_idx: parents_slice[bi],
                local_quat: lt.quat,
                local_pos: [lt.pos[0], lt.pos[1], lt.pos[2]],
                default_quat,
                default_pos: [default_pos_4[0], default_pos_4[1], default_pos_4[2]],
            });
        }

        let slot = build_pose_slot(&sampled, time_ms);
        if slot.active != 0 && !LOGGED_LOCAL_SKEL.swap(true, Ordering::Relaxed) {
            let preview: Vec<String> = slot.bones[..usize::from(slot.count).min(12)]
                .iter()
                .map(|b| format!("{:#x}", b.bone_id))
                .collect();
            log!(
                "universal pose sync: local skeleton active (parts={num_parts}, slots={active_slots}, sd_bones={sd_num_bones}, p0b={part0_bones_i}, tot={total_bones_i}, sampled={}, streaming={}, root={:#x}, pelvis={:#x}, hook={}, skel_update={}, top12=[{}])",
                sampled.len(),
                slot.count,
                slot.root_bone_id,
                slot.pelvis_bone_id,
                HOOK_INSTALLED.load(Ordering::Relaxed),
                SKELETON_UPDATE_FN.load(Ordering::Relaxed) != 0,
                preview.join(",")
            );
        } else if slot.active == 0 {
            log_local_fail_once(&format!(
                "0 active sampled bones (slots={active_slots}, sd_bones={sd_num_bones}, p0b={part0_bones_i}, tot={total_bones_i})"
            ));
        }
        Some(slot)
    }
}

/// Resolves an incoming remote [`PoseSlot`] against `entity`'s own `crSkeletonData` and
/// publishes it into lock-free `POSE_SLOTS[slot_idx]` for [`skeleton_pose_hook`].
///
/// # Safety
/// Script thread; `entity` is a valid live stand-in or world ped handle.
pub unsafe fn publish_remote_pose(
    slot_idx: usize,
    entity: Entity,
    pose: &PoseSlot,
    weight: f32,
    move_speed: f32,
    now_ms: f64,
) -> bool {
    let Some(target_slot) = POSE_SLOTS.get(slot_idx) else {
        return false;
    };
    if !HOOK_INSTALLED.load(Ordering::Relaxed) || pose.active == 0 || pose.count == 0 || weight <= 1e-4 {
        target_slot.clear();
        return false;
    }
    // SAFETY: `ped_skeleton` acquires `SCRIPT_LOCK`.
    let Some(skel_addr) = (unsafe { rt::ped_skeleton(entity) }) else {
        target_slot.clear();
        return false;
    };
    if !valid_ptr(skel_addr, 8) {
        target_slot.clear();
        return false;
    }
    // SAFETY: reading target ped's `crSkeletonData` hash table on script thread.
    unsafe {
        let num_parts = std::ptr::read((skel_addr + layout::SKEL_NUM_PARTS) as *const i32);
        let part0_ptr = std::ptr::read((skel_addr + layout::SKEL_PARTS) as *const usize);
        if !valid_ptr(part0_ptr, 8) || num_parts < 1 {
            target_slot.clear();
            return false;
        }
        let part0_bones_i = std::ptr::read((skel_addr + layout::SKEL_PART0_BONES) as *const i32);
        let total_bones_i = std::ptr::read((skel_addr + layout::SKEL_TOTAL_BONES) as *const i32);
        let active_slots_i = std::ptr::read((skel_addr + layout::SKEL_ACTIVE_SLOTS) as *const i32);
        let extra_parents_ptr = std::ptr::read((skel_addr + layout::SKEL_EXTRA_PARENTS) as *const usize);
        let bones_ptr = std::ptr::read((part0_ptr + layout::SKEL_DATA_BONES) as *const usize);
        let sd_num_bones = usize::from(std::ptr::read((part0_ptr + layout::SKEL_DATA_NUM_BONES) as *const u16));
        if sd_num_bones == 0 || sd_num_bones > MAX_SKEL_BONES {
            target_slot.clear();
            return false;
        }

        let read_default_pos = |idx: u16| -> [f32; 3] {
            let bi = usize::from(idx);
            if idx == u16::MAX || bi >= sd_num_bones || !valid_ptr(bones_ptr, 8) {
                return [0.0; 3];
            }
            let p4 = std::ptr::read((bones_ptr + bi * layout::SKEL_DATA_BONE_STRIDE + 0x10) as *const [f32; 4]);
            if p4[..3].iter().all(|c| c.is_finite()) { [p4[0], p4[1], p4[2]] } else { [0.0; 3] }
        };
        let read_default_quat = |idx: u16| -> [f32; 4] {
            let bi = usize::from(idx);
            if idx == u16::MAX || bi >= sd_num_bones || !valid_ptr(bones_ptr, 8) {
                return [0.0, 0.0, 0.0, 1.0];
            }
            let q = std::ptr::read((bones_ptr + bi * layout::SKEL_DATA_BONE_STRIDE) as *const [f32; 4]);
            if q.iter().all(|c| c.is_finite()) { q } else { [0.0, 0.0, 0.0, 1.0] }
        };

        let xy_scale = root_xy_scale(move_speed);
        let mut root_delta = decode_delta_mm(pose.root_delta_mm);
        root_delta[0] *= xy_scale;
        root_delta[1] *= xy_scale;
        let mut pelvis_delta = decode_delta_mm(pose.pelvis_delta_mm);
        pelvis_delta[0] *= xy_scale;
        pelvis_delta[1] *= xy_scale;

        let root_idx = find_bone_index(part0_ptr, sd_num_bones, pose.root_bone_id).unwrap_or(u16::MAX);
        let pelvis_idx = find_bone_index(part0_ptr, sd_num_bones, pose.pelvis_bone_id).unwrap_or(u16::MAX);
        let mut resolved = ResolvedPose {
            weight: weight.clamp(0.0, 1.0),
            root_idx,
            pelvis_idx,
            root_default_pos: read_default_pos(root_idx),
            root_delta,
            pelvis_default_pos: read_default_pos(pelvis_idx),
            pelvis_delta,
            count: 0,
            bones: [(u16::MAX, [0.0, 0.0, 0.0, 1.0]); MAX_POSE_BONES],
            default_quats: [[0.0, 0.0, 0.0, 1.0]; MAX_POSE_BONES],
        };
        let src_count = usize::from(pose.count).min(MAX_POSE_BONES);
        let mut matched = 0usize;
        for pb in &pose.bones[..src_count] {
            if let Some(dst_idx) = find_bone_index(part0_ptr, sd_num_bones, pb.bone_id) {
                resolved.bones[matched] = (dst_idx, unpack_quat(pb.quat));
                resolved.default_quats[matched] = read_default_quat(dst_idx);
                matched += 1;
            }
        }
        if matched == 0 {
            target_slot.clear();
            return false;
        }
        resolved.count = matched as u8;
        target_slot.write_sample(skel_addr, resolved, pose.time_ms, now_ms);
        if !LOGGED_REMOTE_POSE.swap(true, Ordering::Relaxed) {
            log!(
                "universal pose sync: stand-in matched {matched}/{src_count} bones (parts={num_parts}, slots={active_slots_i}, sd_bones={sd_num_bones}, p0b={part0_bones_i}, tot={total_bones_i}, extra_parents={}, skel_update={}, expr_hook={}, root_idx={}, pelvis_idx={})",
                valid_ptr(extra_parents_ptr, 2),
                SKELETON_UPDATE_FN.load(Ordering::Relaxed) != 0,
                EXPR_HOOK_INSTALLED.load(Ordering::Relaxed),
                resolved.root_idx,
                resolved.pelvis_idx
            );
        }
        true
    }
}
