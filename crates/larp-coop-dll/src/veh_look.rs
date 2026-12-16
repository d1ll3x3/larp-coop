//! Pure, deterministic vehicle appearance recipe diffing, caching, and pacing.
//!
//! Keeps all recipe normalization, hashing, set-diff planning, capture cadence,
//! and apply/verify scheduling out of the Windows FFI layer so it is 100 %
//! unit-tested on every host.

use std::collections::{HashMap, HashSet};

use coop_ipc::{MAX_VEH_RECIPES, VehLookSlot};
use coop_proto::{VEH_LOOK_CATEGORIES, VEH_LOOK_FULL};

/// Verified lowercase JOAAT category hashes for the pure-native 5-category fallback.
pub const CAT_PAINT1_COLOUR: u32 = 0xfdb5_08cb;
pub const CAT_PAINT2_COLOUR: u32 = 0x9685_3611;
pub const CAT_PAINT3_COLOUR: u32 = 0x5a3d_8325;
pub const CAT_PAINT1_TYPE: u32 = 0xc22b_0bd3;
pub const CAT_LIVERY: u32 = 0x805d_8f10;

/// Ordered list of native fallback categories read via `GET_VEHICLE_RECIPE_IN_CATEGORY`.
pub const FALLBACK_CATEGORIES: [u32; 5] = [
    CAT_PAINT1_COLOUR,
    CAT_PAINT2_COLOUR,
    CAT_PAINT3_COLOUR,
    CAT_PAINT1_TYPE,
    CAT_LIVERY,
];

/// Re-read a live owned/published vehicle's recipes at most every 1.5 s (catches shop resprays).
pub const CAPTURE_RECHECK_MS: f64 = 1_500.0;
/// One verification pass after initial apply (catches late engine default-appearance settle).
pub const VERIFY_DELAY_MS: f64 = 600.0;
/// Maximum vehicles captured per script tick (keeps frame time flat in dense Full traffic).
pub const MAX_CAPTURES_PER_TICK: usize = 4;
/// Maximum vehicles modified per script tick (keeps native appearance updates smooth in Full traffic).
pub const MAX_APPLIES_PER_TICK: usize = 4;
/// Hard ceiling on cached remote desired looks (covers full 768-vehicle census + shared vehicles).
const MAX_DESIRED_CACHE: usize = 1024;

/// Validates a raw return value from `GET_VEHICLE_RECIPE_IN_CATEGORY(veh, category_hash)`.
/// Build `1.0.2.1` returns `0`, `-1` (`u32::MAX`), or echoes back `category_hash` itself when
/// a vehicle has no fitted item in that category; all three must be filtered out so invalid
/// category hashes are never sent to `ADD_VEHICLE_RECIPE`.
pub const fn is_valid_category_recipe(category_hash: u32, raw_result: i32) -> Option<u32> {
    let h = raw_result as u32;
    if h == 0 || h == u32::MAX || h == category_hash {
        None
    } else {
        Some(h)
    }
}

/// Canonical identifier of a vehicle across both shared and OneSync world streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VehLookKey {
    pub is_pop: bool,
    pub net_id: u32,
}

impl VehLookKey {
    pub const fn shared(net_id: u32) -> VehLookKey {
        VehLookKey { is_pop: false, net_id }
    }

    pub const fn pop(net_id: u16) -> VehLookKey {
        VehLookKey { is_pop: true, net_id: net_id as u32 }
    }
}

/// Filters zeroes, sorts, deduplicates, and caps a raw recipe hash slice.
pub fn normalize_recipes(raw: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = raw.iter().copied().filter(|&h| h != 0).collect();
    out.sort_unstable();
    out.dedup();
    out.truncate(MAX_VEH_RECIPES);
    out
}

/// Stable non-zero FNV-1a digest of `(mode, sorted_recipes)` (`0` only when empty).
pub fn look_hash(mode: u8, normalized: &[u32]) -> u32 {
    if normalized.is_empty() {
        return 0;
    }
    let mut h: u32 = 0x811c_9dc5;
    h ^= u32::from(mode);
    h = h.wrapping_mul(0x0100_0193);
    for &r in normalized {
        for b in r.to_le_bytes() {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    if h == 0 { 1 } else { h }
}

/// Minimal set delta to transform a local vehicle's appearance into the remote target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecipeDiff {
    pub remove: Vec<u32>,
    pub add: Vec<u32>,
}

impl RecipeDiff {
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty() && self.add.is_empty()
    }
}

/// Computes the exact `REMOVE` and `ADD` recipe lists given normalized or raw slices.
///
/// - In [`VEH_LOOK_FULL`] mode, removes recipes fitted locally that are absent from
///   `target` and adds recipes in `target` absent locally.
/// - In [`VEH_LOOK_CATEGORIES`] mode (native 5-category fallback), only adds missing
///   target recipes so unrelated body parts/wheels are never stripped.
pub fn plan_diff(mode: u8, current_raw: &[u32], target_raw: &[u32]) -> RecipeDiff {
    let cur = normalize_recipes(current_raw);
    let tgt = normalize_recipes(target_raw);

    let mut remove = Vec::new();
    let mut add = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);

    while i < cur.len() && j < tgt.len() {
        match cur[i].cmp(&tgt[j]) {
            std::cmp::Ordering::Less => {
                if mode == VEH_LOOK_FULL {
                    remove.push(cur[i]);
                }
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                add.push(tgt[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    if mode == VEH_LOOK_FULL {
        remove.extend_from_slice(&cur[i..]);
    }
    add.extend_from_slice(&tgt[j..]);

    RecipeDiff { remove, add }
}

#[derive(Debug, Clone)]
pub struct DesiredLook {
    pub mode: u8,
    pub hash: u32,
    pub recipes: Vec<u32>,
}

#[derive(Debug, Clone, Copy)]
struct CaptureState {
    last_checked_ms: f64,
    last_sent_hash: u32,
}

#[derive(Debug, Clone, Copy)]
struct AppliedState {
    entity: [u64; 2],
    applied_hash: u32,
    last_apply_ms: f64,
    verified: bool,
}

/// Tracks outbound vehicle appearance captures and inbound target looks with frame pacing.
#[derive(Debug, Default)]
pub struct VehLookLedger {
    captured: HashMap<VehLookKey, CaptureState>,
    desired: HashMap<VehLookKey, DesiredLook>,
    applied: HashMap<VehLookKey, AppliedState>,
}

impl VehLookLedger {
    /// Clears all cached looks (e.g. on disconnect or full resync).
    pub fn clear(&mut self) {
        self.captured.clear();
        self.desired.clear();
        self.applied.clear();
    }

    /// Clears only outbound capture dedup state (e.g. after reconnect or zone role change
    /// so every live owned/published vehicle re-publishes its appearance cleanly).
    pub fn clear_captured(&mut self) {
        self.captured.clear();
    }

    /// Clears only OneSync world-vehicle desired/applied cache (e.g. on zone switch).
    pub fn clear_pop(&mut self) {
        self.captured.retain(|k, _| !k.is_pop);
        self.desired.retain(|k, _| !k.is_pop);
        self.applied.retain(|k, _| !k.is_pop);
    }

    /// Drops cached state for a despawned vehicle.
    pub fn forget(&mut self, key: VehLookKey) {
        self.captured.remove(&key);
        self.desired.remove(&key);
        self.applied.remove(&key);
    }

    /// Drops outbound capture entries no longer present in `live_keys`.
    pub fn retain_captured(&mut self, is_pop: bool, live_keys: &HashSet<VehLookKey>) {
        self.captured.retain(|k, _| k.is_pop != is_pop || live_keys.contains(k));
    }

    /// Whether `key` is due for an outbound capture scan on this tick.
    pub fn needs_capture(&self, key: VehLookKey, now_ms: f64) -> bool {
        if key.net_id == 0 {
            return false;
        }
        match self.captured.get(&key) {
            None => true,
            Some(st) => now_ms - st.last_checked_ms >= CAPTURE_RECHECK_MS,
        }
    }

    /// Records a newly captured recipe list; returns `Some(VehLookSlot)` only when
    /// the canonical recipe digest actually changed and is non-empty.
    pub fn record_capture(&mut self, key: VehLookKey, mode: u8, raw_recipes: &[u32], now_ms: f64) -> Option<VehLookSlot> {
        let norm = normalize_recipes(raw_recipes);
        let hash = look_hash(mode, &norm);
        let prev = self.captured.get(&key).copied();
        if hash == 0 {
            // Vehicle appearance may still be populating right after spawn; recheck next tick.
            return None;
        }
        self.captured.insert(key, CaptureState { last_checked_ms: now_ms, last_sent_hash: hash });
        if prev.is_some_and(|p| p.last_sent_hash == hash) {
            return None;
        }
        Some(VehLookSlot::new(key.is_pop, key.net_id, mode, hash, &norm))
    }

    /// Stores an inbound target appearance received from `coop-client`.
    pub fn ingest_desired(&mut self, slot: &VehLookSlot) {
        if slot.net_id == 0 {
            return;
        }
        let key = VehLookKey { is_pop: slot.is_pop != 0, net_id: slot.net_id };
        let recipes = normalize_recipes(slot.as_slice());
        if recipes.is_empty() {
            return;
        }
        let mode = if slot.mode == VEH_LOOK_FULL { VEH_LOOK_FULL } else { VEH_LOOK_CATEGORIES };
        let hash = if slot.look_hash != 0 { slot.look_hash } else { look_hash(mode, &recipes) };

        if self.desired.len() >= MAX_DESIRED_CACHE && !self.desired.contains_key(&key) {
            // Evict any entry that has no applied state first to keep the cache bounded.
            if let Some(evict) = self.desired.keys().find(|k| !self.applied.contains_key(k)).copied() {
                self.desired.remove(&evict);
            } else {
                self.desired.clear();
            }
        }
        let changed = self.desired.get(&key).is_none_or(|d| d.hash != hash || d.mode != mode);
        if changed {
            self.desired.insert(key, DesiredLook { mode, hash, recipes });
            if let Some(ap) = self.applied.get_mut(&key) {
                ap.verified = false;
            }
        }
    }

    /// Returns the desired target look for `(key, entity)` if this entity needs either
    /// an initial apply (or entity changed, e.g. pool reuse) or its 600 ms post-apply verify.
    pub fn pending_apply(&self, key: VehLookKey, entity: [u64; 2], now_ms: f64) -> Option<(&DesiredLook, bool)> {
        let want = self.desired.get(&key)?;
        match self.applied.get(&key) {
            None => Some((want, false)),
            Some(ap) if ap.entity != entity || ap.applied_hash != want.hash => Some((want, false)),
            Some(ap) if !ap.verified && now_ms - ap.last_apply_ms >= VERIFY_DELAY_MS => Some((want, true)),
            Some(_) => None,
        }
    }

    /// Marks `(key, entity)` as applied (or verified on the second pass).
    pub fn mark_applied(&mut self, key: VehLookKey, entity: [u64; 2], hash: u32, is_verify: bool, now_ms: f64) {
        self.applied.insert(
            key,
            AppliedState {
                entity,
                applied_hash: hash,
                last_apply_ms: now_ms,
                verified: is_verify,
            },
        );
    }

    /// Number of currently cached remote desired looks (diagnostics).
    pub fn desired_count(&self) -> usize {
        self.desired.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_filters_zero_sorts_dedups_and_hashes_deterministically() {
        let a = normalize_recipes(&[0x33, 0, 0x11, 0x33, 0x22, 0]);
        let b = normalize_recipes(&[0x22, 0x11, 0x33]);
        assert_eq!(a, vec![0x11, 0x22, 0x33]);
        assert_eq!(a, b);
        assert_ne!(look_hash(VEH_LOOK_FULL, &a), 0);
        assert_eq!(look_hash(VEH_LOOK_FULL, &a), look_hash(VEH_LOOK_FULL, &b));
        assert_ne!(look_hash(VEH_LOOK_FULL, &a), look_hash(VEH_LOOK_CATEGORIES, &a));
        assert_eq!(look_hash(VEH_LOOK_FULL, &[]), 0);
    }

    #[test]
    fn full_mode_diffs_both_removals_and_additions_while_category_mode_only_adds() {
        let cur = [10, 20, 30, 40];
        let tgt = [20, 30, 50, 60];

        let full = plan_diff(VEH_LOOK_FULL, &cur, &tgt);
        assert_eq!(full.remove, vec![10, 40]);
        assert_eq!(full.add, vec![50, 60]);

        let cat = plan_diff(VEH_LOOK_CATEGORIES, &cur, &tgt);
        assert!(cat.remove.is_empty(), "5-category fallback must never strip fitted parts");
        assert_eq!(cat.add, vec![50, 60]);

        let identical = plan_diff(VEH_LOOK_FULL, &tgt, &tgt);
        assert!(identical.is_empty());
    }

    #[test]
    fn ledger_dedups_captures_and_resets_apply_on_entity_recycle() {
        let mut ledger = VehLookLedger::default();
        let key = VehLookKey::pop(7);

        // First capture emits a slot; unchanged recheck after 1.5 s does not.
        assert!(ledger.needs_capture(key, 100.0));
        let slot = ledger.record_capture(key, VEH_LOOK_FULL, &[300, 100, 200], 100.0).expect("first capture");
        assert_eq!(slot.as_slice(), &[100, 200, 300]);
        assert!(!ledger.needs_capture(key, 1_000.0));
        assert!(ledger.needs_capture(key, 1_700.0));
        assert!(ledger.record_capture(key, VEH_LOOK_FULL, &[200, 300, 100], 1_700.0).is_none());
        // Changed recipe list re-emits immediately on due recheck.
        assert!(ledger.record_capture(key, VEH_LOOK_FULL, &[100, 200, 400], 3_500.0).is_some());

        // Mirror ingest -> initial apply -> wait 600 ms -> verify -> done.
        ledger.ingest_desired(&slot);
        let ent_a = [1, 1];
        let (want, is_verify) = ledger.pending_apply(key, ent_a, 100.0).expect("initial apply");
        assert!(!is_verify);
        let h = want.hash;
        ledger.mark_applied(key, ent_a, h, false, 100.0);
        assert!(ledger.pending_apply(key, ent_a, 500.0).is_none());
        let (_, is_verify2) = ledger.pending_apply(key, ent_a, 800.0).expect("verify pass");
        assert!(is_verify2);
        ledger.mark_applied(key, ent_a, h, true, 800.0);
        assert!(ledger.pending_apply(key, ent_a, 5_000.0).is_none());

        // Pool reuse gives a different entity handle for the same net_id -> reapplies immediately!
        let ent_b = [2, 2];
        let (_, is_verify3) = ledger.pending_apply(key, ent_b, 5_000.0).expect("reapply on recycled entity");
        assert!(!is_verify3);
    }

    #[test]
    fn category_recipe_guard_filters_zero_minus_one_and_echoed_category_hash_and_cache_holds_full_pop() {
        assert_eq!(is_valid_category_recipe(CAT_PAINT1_COLOUR, 0), None);
        assert_eq!(is_valid_category_recipe(CAT_PAINT1_COLOUR, -1), None);
        assert_eq!(is_valid_category_recipe(CAT_PAINT1_COLOUR, CAT_PAINT1_COLOUR as i32), None);
        assert_eq!(is_valid_category_recipe(CAT_PAINT1_COLOUR, 0x1234_5678), Some(0x1234_5678));

        // Full-density cache must hold >= 150 mirrored vehicles without clearing desired entries.
        let mut ledger = VehLookLedger::default();
        for nid in 1..=150u16 {
            let slot = VehLookSlot::new(true, u32::from(nid), VEH_LOOK_FULL, u32::from(nid), &[0x1000 + u32::from(nid)]);
            ledger.ingest_desired(&slot);
        }
        assert_eq!(ledger.desired_count(), 150);
    }
}
