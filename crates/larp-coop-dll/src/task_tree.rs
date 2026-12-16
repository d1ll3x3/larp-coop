//! Read-only observation of a ped's native task trees (diagnostic probe).
//!
//! The engine decides *what* a ped is doing in its task trees (aim, climb a
//! ladder, dive, swing, use a scenario...) and only then blends animations.
//! Mature multiplayer layers on this engine family replicate the task layer,
//! never individual motion-tree clips. This module is the first, strictly
//! read-only step: it walks the local ped's task trees the same way the
//! title's own task finder does and logs which task types are active, so the
//! next step can map each action to a native task command with evidence.
//!
//! Pure, deterministic and FFI-free: memory access goes through [`TaskMem`]
//! so the walker, bounds and change-detecting log formatter are unit-tested
//! against a fake memory map. The thin Windows adapter lives in `win/rt.rs`.

use crate::layout::{
    TASK_CHILD_COUNT, TASK_CHILDREN, TASK_MAX_CHILDREN, TASK_TREE_ACTIVE, TASK_TREE_MAX_SLOT, TASK_TREE_OFFSETS,
    TASK_TREE_SLOTS, TASK_TYPE_INVALID, TASK_TYPE_MASK, TASK_TYPE_WORD,
};

/// Number of ped task trees observed (see [`TASK_TREE_OFFSETS`]).
pub const TREE_COUNT: usize = TASK_TREE_OFFSETS.len();
/// Hard cap on nodes recorded per tree (the title's own walker uses a 33-entry stack).
pub const MAX_NODES_PER_TREE: usize = 16;
/// Hard cap on nesting depth recorded per tree.
pub const MAX_DEPTH: u8 = 8;
/// Minimum gap between two emitted log lines (ms).
pub const MIN_LOG_GAP_MS: f64 = 40.0;
/// Maximum log lines per session before the probe goes quiet.
pub const MAX_LOG_LINES: u32 = 1_500;

/// Task type ids whose meaning is verified from the title's own query commands
/// (each command's handler looks the id up with the task finder).
pub const KNOWN_TASK_TYPES: &[(u16, &str)] = &[
    (0x089, "melee-combat"),
    (0x08b, "melee-action"),
    (0x09d, "enter-vehicle"),
    (0x152, "aim-fire"),
];

/// Minimal read-only memory access used by the walker.
pub trait TaskMem {
    /// A non-null, plausibly mapped pointer stored at `at` (`None` if unreadable or null).
    fn ptr(&self, at: usize) -> Option<usize>;
    /// A `u32` stored at `at`.
    fn u32(&self, at: usize) -> Option<u32>;
    /// The image-relative offset of `addr` when it lies inside the title's image.
    fn image_rva(&self, addr: usize) -> Option<u32>;
}

/// One task observed in a tree (pre-order walk).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TaskNode {
    pub depth: u8,
    /// Decoded task type id (`raw & TASK_TYPE_MASK`).
    pub ty: u16,
    /// The whole type word (upper bits kept for later analysis).
    pub raw: u32,
    /// Image-relative offset of the task's vtable.
    pub vt_rva: u32,
    pub children: u8,
}

/// One tree's active branch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeSnapshot {
    /// Active priority slot (`None` = tree idle or unreadable).
    pub active: Option<u8>,
    pub nodes: Vec<TaskNode>,
    /// The walk hit a cap or an implausible value and stopped early.
    pub truncated: bool,
}

/// Every observed tree of one ped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskTreeSnapshot {
    pub trees: [TreeSnapshot; TREE_COUNT],
}

/// Logical layer corresponding to each entry in [`TASK_TREE_OFFSETS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum TreeLayer {
    /// Primary exclusive/script task tree (`+0x650`).
    Primary = 0,
    /// Secondary concurrent upper-body task tree (`+0x658`).
    Secondary = 1,
    /// Movement task tree (`+0x660`).
    Movement = 2,
    /// Internal motion blend tree (`+0x668`, read-only).
    Motion = 3,
}

impl TaskTreeSnapshot {
    /// Returns the snapshot for one specific task tree layer.
    pub fn tree(&self, layer: TreeLayer) -> &TreeSnapshot {
        &self.trees[layer as usize]
    }

    /// True when the secondary / upper-body task tree (`+0x658`) has at least one active task.
    pub fn has_secondary_active(&self) -> bool {
        let sec = self.tree(TreeLayer::Secondary);
        sec.active.is_some() && !sec.nodes.is_empty()
    }

    /// True when task type `ty` is currently active in `layer`.
    pub fn has_task_in(&self, layer: TreeLayer, ty: u16) -> bool {
        self.tree(layer).nodes.iter().any(|n| n.ty == ty)
    }
}

/// Bit shift and mask of the task FSM state integer inside `CTask + 0xd0`
/// (verified against build `1.0.2.1` state queries `(*(u32*)(task + 0xd0) >> 18) & 0x7f`).
pub const TASK_STATE_SHIFT: u32 = 18;
pub const TASK_STATE_MASK: u32 = 0x7f;

/// Decodes the read-only FSM state integer from a task's `+0xd0` type word.
pub const fn task_state(raw: u32) -> u8 {
    ((raw >> TASK_STATE_SHIFT) & TASK_STATE_MASK) as u8
}

/// Decodes a task type word; `None` for the invalid marker.
pub const fn task_type(raw: u32) -> Option<u16> {
    let t = raw & TASK_TYPE_MASK;
    if t == TASK_TYPE_INVALID { None } else { Some(t as u16) }
}

/// The active priority slot of a tree, bounded to the slots the title itself reads.
pub fn active_slot(raw: i32) -> Option<u8> {
    (0..=TASK_TREE_MAX_SLOT as i32).contains(&raw).then_some(raw as u8)
}

/// A task's child count, bounded by its inline child array.
pub fn child_count(raw: u32) -> Option<u8> {
    (raw as usize <= TASK_MAX_CHILDREN).then_some(raw as u8)
}

/// Walks one tree's active branch exactly like the title's task finder:
/// `[tree + ACTIVE]` picks the slot, `[tree + SLOTS + slot*8]` is the root task,
/// and each task lists `[task + CHILD_COUNT]` children at `[task + CHILDREN + k*8]`.
pub fn walk_tree(mem: &impl TaskMem, tree: usize) -> TreeSnapshot {
    let mut out = TreeSnapshot::default();
    let Some(active) = mem.u32(tree + TASK_TREE_ACTIVE).and_then(|v| active_slot(v as i32)) else {
        return out;
    };
    out.active = Some(active);
    let Some(root) = mem.ptr(tree + TASK_TREE_SLOTS + usize::from(active) * 8) else {
        return out;
    };
    let mut stack: Vec<(usize, u8)> = vec![(root, 0)];
    let mut seen: Vec<usize> = Vec::with_capacity(MAX_NODES_PER_TREE);
    while let Some((task, depth)) = stack.pop() {
        if out.nodes.len() >= MAX_NODES_PER_TREE || depth > MAX_DEPTH || seen.contains(&task) {
            out.truncated = true;
            break;
        }
        seen.push(task);
        let Some(vt_rva) = mem.ptr(task).and_then(|vt| mem.image_rva(vt)) else {
            out.truncated = true;
            break;
        };
        let Some(raw) = mem.u32(task + TASK_TYPE_WORD) else {
            out.truncated = true;
            break;
        };
        let Some(children) = mem.u32(task + TASK_CHILD_COUNT).and_then(child_count) else {
            out.truncated = true;
            break;
        };
        out.nodes.push(TaskNode { depth, ty: (raw & TASK_TYPE_MASK) as u16, raw, vt_rva, children });
        // Push in reverse so the first child is visited first (pre-order).
        for k in (0..usize::from(children)).rev() {
            if let Some(child) = mem.ptr(task + TASK_CHILDREN + k * 8) {
                stack.push((child, depth.saturating_add(1)));
            }
        }
    }
    out
}

/// Walks every observed tree of a ped given its task-tree holder.
pub fn walk_all(mem: &impl TaskMem, holder: usize) -> TaskTreeSnapshot {
    let mut snap = TaskTreeSnapshot::default();
    for (i, off) in TASK_TREE_OFFSETS.iter().enumerate() {
        if let Some(tree) = mem.ptr(holder + off) {
            snap.trees[i] = walk_tree(mem, tree);
        }
    }
    snap
}

fn label(ty: u16) -> Option<&'static str> {
    KNOWN_TASK_TYPES.iter().find(|(t, _)| *t == ty).map(|(_, n)| *n)
}

fn tree_signature(t: &TreeSnapshot) -> String {
    match t.active {
        None => "-".into(),
        Some(a) => {
            let nodes: Vec<String> = t.nodes.iter().map(|n| format!("{}:{:03x}", n.depth, n.ty)).collect();
            format!("a{a}[{}]{}", nodes.join(","), if t.truncated { "+" } else { "" })
        }
    }
}

fn tree_detail(t: &TreeSnapshot) -> String {
    match t.active {
        None => "-".into(),
        Some(a) => {
            let nodes: Vec<String> = t
                .nodes
                .iter()
                .map(|n| {
                    let mut s = format!("{}{:03x}", ">".repeat(usize::from(n.depth)), n.ty);
                    if let Some(name) = label(n.ty) {
                        s.push_str(&format!("({name})"));
                    }
                    if n.raw & !TASK_TYPE_MASK != 0 {
                        s.push_str(&format!("/w{:08x}", n.raw));
                    }
                    s.push_str(&format!("@{:x}", n.vt_rva));
                    s
                })
                .collect();
            format!("a{a} {}{}", nodes.join(" "), if t.truncated { " (truncated)" } else { "" })
        }
    }
}

/// Change-detecting, rate-limited formatter for the local task-tree probe.
#[derive(Debug, Clone, Default)]
pub struct TaskTreeLogger {
    last_sig: Option<String>,
    last_emit_ms: f64,
    emitted: u32,
}

impl TaskTreeLogger {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub const fn emitted(&self) -> u32 {
        self.emitted
    }

    /// Returns one log line when the set of active task types changed (never more often
    /// than [`MIN_LOG_GAP_MS`], at most [`MAX_LOG_LINES`] lines plus one cap notice).
    pub fn observe(&mut self, now_ms: f64, flags: u16, speed: f32, snap: &TaskTreeSnapshot) -> Option<String> {
        if self.emitted > MAX_LOG_LINES {
            return None;
        }
        let sig: Vec<String> = snap.trees.iter().map(tree_signature).collect();
        let sig = sig.join("|");
        if self.last_sig.as_deref() == Some(sig.as_str()) {
            return None;
        }
        if self.emitted > 0 && now_ms - self.last_emit_ms < MIN_LOG_GAP_MS {
            return None;
        }
        self.last_sig = Some(sig);
        self.last_emit_ms = now_ms;
        self.emitted += 1;
        if self.emitted > MAX_LOG_LINES {
            return Some(format!("task tree: {MAX_LOG_LINES} lines logged, probe quiet for the rest of the session"));
        }
        let trees: Vec<String> = TASK_TREE_OFFSETS
            .iter()
            .zip(snap.trees.iter())
            .map(|(off, t)| format!("t{off:x}={}", tree_detail(t)))
            .collect();
        let speed = if speed.is_finite() { speed } else { 0.0 };
        Some(format!("task tree: flags={flags:#06x} v={speed:.1} | {}", trees.join(" | ")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const IMAGE: usize = 0x1_4000_0000;
    const IMAGE_END: usize = IMAGE + 0x0800_0000;

    #[derive(Default)]
    struct FakeMem {
        q: HashMap<usize, u64>,
        d: HashMap<usize, u32>,
    }

    impl FakeMem {
        fn task(&mut self, at: usize, vt: usize, ty: u32, children: &[usize]) {
            self.q.insert(at, vt as u64);
            self.d.insert(at + TASK_TYPE_WORD, ty);
            self.d.insert(at + TASK_CHILD_COUNT, children.len() as u32);
            for (k, c) in children.iter().enumerate() {
                self.q.insert(at + TASK_CHILDREN + k * 8, *c as u64);
            }
        }
        fn tree(&mut self, at: usize, active: i32, slots: &[(usize, usize)]) {
            self.d.insert(at + TASK_TREE_ACTIVE, active as u32);
            for (slot, task) in slots {
                self.q.insert(at + TASK_TREE_SLOTS + slot * 8, *task as u64);
            }
        }
    }

    impl TaskMem for FakeMem {
        fn ptr(&self, at: usize) -> Option<usize> {
            self.q.get(&at).map(|v| *v as usize).filter(|p| *p >= 0x1_0000)
        }
        fn u32(&self, at: usize) -> Option<u32> {
            self.d.get(&at).copied()
        }
        fn image_rva(&self, addr: usize) -> Option<u32> {
            (IMAGE..IMAGE_END).contains(&addr).then(|| (addr - IMAGE) as u32)
        }
    }

    const VT: usize = IMAGE + 0x0633_0000;

    #[test]
    fn layout_matches_the_titles_task_finder() {
        assert_eq!(TASK_TREE_OFFSETS, [0x650, 0x658, 0x660, 0x668]);
        assert_eq!((TASK_TREE_ACTIVE, TASK_TREE_SLOTS, TASK_TREE_MAX_SLOT), (0x10, 0x20, 5));
        assert_eq!((TASK_CHILDREN, TASK_CHILD_COUNT, TASK_TYPE_WORD), (0x20, 0x68, 0xd0));
        assert_eq!(TASK_MAX_CHILDREN, 9);
        assert_eq!(task_type(0x0012_0152), Some(0x152));
        assert_eq!(task_type(0x7ff), None);
        // Verified build 1.0.2.1 FSM state bits `(raw >> 18) & 0x7f`.
        assert_eq!(task_state(0x0000_c089), 0);
        assert_eq!(task_state(0x0008_c162), 2);
        assert_eq!(task_state(0x0028_c089), 10);
        assert_eq!(task_state(0x142c_c089), 11);
        assert_eq!(active_slot(-1), None);
        assert_eq!(active_slot(5), Some(5));
        assert_eq!(active_slot(6), None);
        assert_eq!(child_count(9), Some(9));
        assert_eq!(child_count(10), None);
    }

    #[test]
    fn walks_active_branch_in_pre_order_with_depths() {
        let mut m = FakeMem::default();
        let (tree, root, a, b, a1) = (0x10_0000, 0x20_0000, 0x21_0000, 0x22_0000, 0x23_0000);
        m.tree(tree, 2, &[(0, 0x99_0000), (2, root)]);
        m.task(root, VT, 0x0d1, &[a, b]);
        m.task(a, VT + 0x100, 0x152, &[a1]);
        m.task(a1, VT + 0x200, 0x0a3, &[]);
        m.task(b, VT + 0x300, 0x0001_008b, &[]);
        let t = walk_tree(&m, tree);
        assert_eq!(t.active, Some(2));
        assert!(!t.truncated);
        let got: Vec<(u8, u16)> = t.nodes.iter().map(|n| (n.depth, n.ty)).collect();
        assert_eq!(got, vec![(0, 0x0d1), (1, 0x152), (2, 0x0a3), (1, 0x08b)]);
        assert_eq!(t.nodes[1].vt_rva, 0x0633_0100);
        assert_eq!(t.nodes[3].raw, 0x0001_008b);
    }

    #[test]
    fn idle_tree_bad_slot_and_bad_pointers_stay_safe() {
        let mut m = FakeMem::default();
        m.tree(0x10_0000, -1, &[]);
        assert_eq!(walk_tree(&m, 0x10_0000), TreeSnapshot::default());
        m.tree(0x11_0000, 7, &[]);
        assert_eq!(walk_tree(&m, 0x11_0000).active, None);
        // A vtable outside the image (freed or foreign memory) stops the walk.
        m.tree(0x12_0000, 0, &[(0, 0x30_0000)]);
        m.task(0x30_0000, 0x7fff_0000, 0x0d1, &[]);
        let t = walk_tree(&m, 0x12_0000);
        assert!(t.nodes.is_empty() && t.truncated);
        // An implausible child count stops the walk.
        m.tree(0x13_0000, 0, &[(0, 0x31_0000)]);
        m.task(0x31_0000, VT, 0x0d1, &[]);
        m.d.insert(0x31_0000 + TASK_CHILD_COUNT, 40);
        assert!(walk_tree(&m, 0x13_0000).truncated);
    }

    #[test]
    fn cycles_and_runaway_trees_are_capped() {
        let mut m = FakeMem::default();
        m.tree(0x10_0000, 0, &[(0, 0x40_0000)]);
        m.task(0x40_0000, VT, 0x001, &[0x41_0000]);
        m.task(0x41_0000, VT, 0x002, &[0x40_0000]);
        let t = walk_tree(&m, 0x10_0000);
        assert_eq!(t.nodes.len(), 2);
        assert!(t.truncated);
        // A deep chain stops at MAX_DEPTH.
        let mut m = FakeMem::default();
        m.tree(0x10_0000, 0, &[(0, 0x50_0000)]);
        for i in 0..20usize {
            m.task(0x50_0000 + i * 0x1000, VT, i as u32, &[0x50_0000 + (i + 1) * 0x1000]);
        }
        let t = walk_tree(&m, 0x10_0000);
        assert_eq!(t.nodes.len(), usize::from(MAX_DEPTH) + 1);
        assert!(t.truncated);
    }

    #[test]
    fn walk_all_reads_every_tree_from_the_holder() {
        let mut m = FakeMem::default();
        let holder = 0x60_0000;
        m.q.insert(holder + 0x650, 0x10_0000);
        m.q.insert(holder + 0x668, 0x11_0000);
        m.tree(0x10_0000, 1, &[(1, 0x20_0000)]);
        m.task(0x20_0000, VT, 0x152, &[]);
        m.tree(0x11_0000, 0, &[(0, 0x21_0000)]);
        m.task(0x21_0000, VT, 0x10d, &[]);
        let s = walk_all(&m, holder);
        assert_eq!(s.trees[0].nodes[0].ty, 0x152);
        assert_eq!(s.trees[1], TreeSnapshot::default());
        assert_eq!(s.trees[2], TreeSnapshot::default());
        assert_eq!(s.trees[3].nodes[0].ty, 0x10d);
        assert!(s.has_task_in(TreeLayer::Primary, 0x152));
        assert!(!s.has_secondary_active());
        assert!(s.has_task_in(TreeLayer::Motion, 0x10d));
    }

    #[test]
    fn logger_emits_only_on_change_rate_limited_and_capped() {
        let mut m = FakeMem::default();
        let holder = 0x60_0000;
        m.q.insert(holder + 0x650, 0x10_0000);
        m.tree(0x10_0000, 0, &[(0, 0x20_0000)]);
        m.task(0x20_0000, VT, 0x152, &[]);
        let aim = walk_all(&m, holder);
        let idle = TaskTreeSnapshot::default();

        let mut log = TaskTreeLogger::default();
        let line = log.observe(1000.0, 0x0001, 1.25, &aim).expect("first line");
        assert!(line.contains("t650=a0 152(aim-fire)@6330000"), "{line}");
        assert!(line.contains("t658=-"), "{line}");
        assert!(line.contains("flags=0x0001 v=1.2"), "{line}");
        // Changed but too soon: deferred, then emitted.
        assert_eq!(log.observe(1020.0, 0, 0.0, &idle), None);
        assert!(log.observe(1050.0, 0, 0.0, &idle).is_some());
        // Unchanged: silent, however long it lasts.
        assert_eq!(log.observe(5000.0, 0, 0.0, &idle), None);
        assert_eq!(log.emitted(), 2);

        let mut log = TaskTreeLogger::default();
        let mut t = 0.0;
        let mut lines = 0;
        for i in 0..(MAX_LOG_LINES * 2) {
            t += 100.0;
            let s = if i % 2 == 0 { &aim } else { &idle };
            if let Some(l) = log.observe(t, 0, 0.0, s) {
                lines += 1;
                if lines == MAX_LOG_LINES + 1 {
                    assert!(l.contains("probe quiet"));
                }
            }
        }
        assert_eq!(lines, MAX_LOG_LINES + 1);
    }
}
