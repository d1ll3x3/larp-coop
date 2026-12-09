//! Lock-free universal skeletal pose reader and `crSkeleton::PoseFromFrameAndUpdate` hook.
//!
//! - **Sender (script thread)**: [`sample_local_pose`] inspects the local player's
//!   `crSkeleton` + `crSkeletonData` (`vtable[+0xa8]` / `Site::GetEntitySkeleton`) and packs
//!   up to [`MAX_POSE_BONES`] core body bone local rotations + root/pelvis translation deltas.
//! - **Receiver (script thread)**: [`publish_remote_pose`] resolves incoming `bone_id`s
//!   against the target ped's own `crSkeletonData` hash table (retaining native limb lengths)
//!   and writes a lock-free seqlock entry keyed by `crSkeleton*` pointer (`MAX_SYNC_SKELETONS = 16`,
//!   covering all 4 remote players plus up to 12 close synced world NPCs).
//! - **Anim-worker hook (`+0x4da_5740`)**: [`skeleton_pose_hook`] runs the engine's original
//!   `crSkeleton::PoseFromFrameAndUpdate`, then if `skel` is registered in `POSE_SLOTS` applies
//!   the blended local rotations + root/pelvis delta and recomputes object transforms top-down.
//!   Non-synced skeletons exit in one relaxed atomic load (~1 ns overhead).

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, fence};

use coop_ipc::{MAX_POSE_BONES, PoseSlot};
use coop_proto::pose::{decode_delta_mm, unpack_quat};

use super::rt;
use crate::layout;
use crate::native::Entity;
use crate::pose::{
    MAX_SKEL_BONES, QTransform, SampledBone, apply_pose_local, build_pose_slot, interpolate_bone_targets, lerp3, pose_interp_alpha,
    recompute_object_transforms, root_xy_scale,
};

/// Total concurrent skeletons supported (slots `0..4` = remote players, `4..16` = future NPCs).
pub const MAX_SYNC_SKELETONS: usize = 16;

/// Trampoline address of the original `crSkeleton::PoseFromFrameAndUpdate` (`+0x4da_5740`).
pub static ORIGINAL_SKELETON_POSE: AtomicUsize = AtomicUsize::new(0);
/// Verified address of `crSkeleton::Update(crSkeleton*)` (`+0x4da_4db0`), recomputing ALL parts
/// (`part 0..num_parts`, `extra_parents` + LOD-culled ancestor bind chains) with zero locks.
pub static SKELETON_UPDATE_FN: AtomicUsize = AtomicUsize::new(0);
/// Whether the inline skeleton hook was installed cleanly on this build.
pub static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
/// Count of currently active slots in [`POSE_SLOTS`] for O(1) fast-path exit.
static ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static LOGGED_LOCAL_SKEL: AtomicBool = AtomicBool::new(false);
static LOGGED_LOCAL_FAIL: AtomicBool = AtomicBool::new(false);
static LOGGED_REMOTE_POSE: AtomicBool = AtomicBool::new(false);
static HOOK_CALLED_COUNT: AtomicUsize = AtomicUsize::new(0);
static HOOK_APPLIED_COUNT: AtomicUsize = AtomicUsize::new(0);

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
        };
        Self { has_prev: false, curr_at_ms: 0.0, span_ms: 33.0, last_time_ms: 0, prev: empty_pose, curr: empty_pose }
    }
}

struct PoseTargetSlot {
    skel_ptr: AtomicUsize,
    seq: AtomicU32,
    data: UnsafeCell<PosePair>,
}

// SAFETY: `data` is exclusively written by the single script thread under the odd-seq
// seqlock protocol, and only copied out by `skeleton_pose_hook` when `seq` is even and unchanged.
unsafe impl Sync for PoseTargetSlot {}

impl PoseTargetSlot {
    const fn new() -> Self {
        Self {
            skel_ptr: AtomicUsize::new(0),
            seq: AtomicU32::new(0),
            data: UnsafeCell::new(PosePair::empty()),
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

/// Total calls to `0x4da_5740` and total synced pose overlays applied so far (diagnostic).
pub fn hook_stats() -> (usize, usize) {
    (HOOK_CALLED_COUNT.load(Ordering::Relaxed), HOOK_APPLIED_COUNT.load(Ordering::Relaxed))
}

/// Inline hook on `crSkeleton::PoseFromFrameAndUpdate` (`+0x4da_5740`).
///
/// # Safety
/// Called by the title's animation jobs with `(crSkeleton*, frame_data*, dof_map*)`.
/// Must never allocate, panic, block, or acquire locks.
pub extern "system" fn skeleton_pose_hook(skel: *mut u8, frame: *mut u8, dof_map: *mut u8) {
    HOOK_CALLED_COUNT.fetch_add(1, Ordering::Relaxed);
    // 1. Run the original engine function so all bones, LOD remap, root, face, fingers, and cloth compute normally.
    let orig_addr = ORIGINAL_SKELETON_POSE.load(Ordering::Relaxed);
    if orig_addr != 0 {
        // SAFETY: verified trampoline copy of `0x4da_5740`'s 8-byte prologue + jump back.
        unsafe {
            let orig: unsafe extern "system" fn(*mut u8, *mut u8, *mut u8) = std::mem::transmute(orig_addr);
            orig(skel, frame, dof_map);
        }
    }
    // 2. Ultra-fast bailout when no skeletons are synced or `skel` is null.
    let skel_addr = skel as usize;
    if !valid_ptr(skel_addr, 8) || ACTIVE_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    // 3. Look up this exact `crSkeleton*` in the lock-free table.
    let mut matched = None;
    for slot in &POSE_SLOTS {
        if let Some(pose) = slot.read_if_match(skel_addr) {
            matched = Some(pose);
            break;
        }
    }
    let Some(pair) = matched else {
        return;
    };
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
        return;
    }
    let prev_cnt = usize::from(pair.prev.count).min(MAX_POSE_BONES);
    let mut interp_bones = [(u16::MAX, [0.0, 0.0, 0.0, 1.0]); MAX_POSE_BONES];
    let cnt = if pair.has_prev {
        interpolate_bone_targets(&pair.prev.bones[..prev_cnt], &pair.curr.bones[..curr_cnt], alpha, &mut interp_bones)
    } else {
        interp_bones[..curr_cnt].copy_from_slice(&pair.curr.bones[..curr_cnt]);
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
    // 4. Validate `crSkeleton` & `crSkeletonData` pointers (exact same fields `0x4da_5740` & `0x4da_4db0` use),
    //    blend local core body rotations + root/pelvis translations, then recompute ALL MetaPed parts
    //    (`part 0..num_parts`: body + pants + shirts + hair + eyes + accessories).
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

        let root_idx = (pair.curr.root_idx != u16::MAX).then_some(pair.curr.root_idx);
        let pelvis_idx = (pair.curr.pelvis_idx != u16::MAX).then_some(pair.curr.pelvis_idx);

        if !apply_pose_local(
            local_slice,
            remap_slice,
            part0_bones,
            weight,
            root_idx,
            pair.curr.root_default_pos,
            root_delta,
            pelvis_idx,
            pair.curr.pelvis_default_pos,
            pelvis_delta,
            &interp_bones[..cnt],
        ) {
            return;
        }

        // Recompute object-space transforms across ALL parts (`0..total_bones`, including pants/hair/eyes/cloth
        // in `part 1..num_parts` + any LOD-culled intermediate parents via `0x4da_4db0`).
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
        };
        let src_count = usize::from(pose.count).min(MAX_POSE_BONES);
        let mut matched = 0usize;
        for pb in &pose.bones[..src_count] {
            if let Some(dst_idx) = find_bone_index(part0_ptr, sd_num_bones, pb.bone_id) {
                resolved.bones[matched] = (dst_idx, unpack_quat(pb.quat));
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
                "universal pose sync: stand-in matched {matched}/{src_count} bones (parts={num_parts}, slots={active_slots_i}, sd_bones={sd_num_bones}, p0b={part0_bones_i}, tot={total_bones_i}, extra_parents={}, skel_update={}, root_idx={}, pelvis_idx={})",
                valid_ptr(extra_parents_ptr, 2),
                SKELETON_UPDATE_FN.load(Ordering::Relaxed) != 0,
                resolved.root_idx,
                resolved.pelvis_idx
            );
        }
        true
    }
}
