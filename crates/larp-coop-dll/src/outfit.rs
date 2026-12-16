//! Layered outfit sync onto a stand-in, as pure logic.
//!
//! What build 1.0.2.1 does with an item handed to `ApplyOutfit`
//! (`+0x2797ae0`), read from the binary (read only):
//!
//! - `ApplyOutfit` only asks the streamer for the item's asset
//!   (`+0x7a0e80`): one request per asset in a growable hash map, the
//!   callback appended to a growable list. Nothing is dropped there, however
//!   many items are asked for in one tick.
//! - When the asset is in, the callback (`+0x2797be0` -> `+0x19e4e60` ->
//!   `+0x2778520`) adds the item as **one new layer** of the person. That
//!   step refuses the item when the person already has more than 23 layers
//!   (`MetaPed + 0x154 > 0x17`, so [`MAX_PED_LAYERS`] = 24), and when the
//!   title's pending-layer ring (256 entries, shared by every person) is
//!   full. Both refusals are silent.
//! - Mode 1 (`r8b`) adds one item as a layer; mode 2 expands a whole outfit
//!   (`+0x3999740`) first. The fifth argument is the asset request's
//!   streaming class; byte `0xa` of the handle (`LayerPriority`) is its
//!   streaming priority (`0xf` highest, then 7, 3, 1).
//! - An entry of the item list (`MetaPed + 0x168`, 0x28 bytes) is
//!   `{material*, item*, ?, drawable*, extra*}`; the colour is the
//!   material's hash (`material + 0x3c`), already sent as `palette`.
//!
//! So layering every remote item on top of the outfit `PickOutfit` gave the
//! stand-in (about 30 items in one layer) ran into the 24-layer cap after 23
//! items: everything past that, the upper half of the hash-sorted list, was
//! refused while the log said "applied". Here only the items the stand-in
//! lacks (missing, or present in another colour) are layered, at most as
//! many as the cap leaves, a few per tick, and the result is read back.

/// The most layers the title lets one person have.
pub const MAX_PED_LAYERS: u32 = 24;
/// Layers kept free below the cap (the title's own scripts may add one).
pub const LAYER_HEADROOM: u32 = 1;
/// Items handed to `ApplyOutfit` per batch, and how often.
pub const BATCH_ITEMS: usize = 4;
pub const BATCH_EVERY_MS: f64 = 60.0;
/// How long after the last batch the stand-in is read back.
pub const VERIFY_AFTER_MS: f64 = 1000.0;
/// Cooldown before scheduling a bounded retry pass when layers remain below cap.
pub const RETRY_COOLDOWN_MS: f64 = 1500.0;
/// Bounded read-only settle re-check delay when an applied pass hits the 23/24 layer cap.
pub const CAPPED_RECHECK_MS: f64 = 2000.0;
/// Maximum bounded read-only re-checks at the 23/24 layer cap per appearance hash.
pub const MAX_CAPPED_RECHECKS: u8 = 1;
/// Passes per remote appearance (the second one retries what did not take).
pub const MAX_PASSES: u8 = 2;
/// The most entries read from a person's item list (43 chunks of 3 = 129 seen as the engine's ceiling).
pub const READ_ITEMS_LIMIT: usize = 192;

/// `(item, palette)` pairs.
pub type Item = (u32, u32);

/// Engine-verified applicability of a remote `(item, palette)` pair on a stand-in's model
/// (`Site::ItemHandlePalette` / `Site::ItemHandle` in build `1.0.2.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// Handle lookup returned 0: cannot be layered and must never consume a layer-budget slot.
    Unapplicable,
    /// Single drawable garment/hair/accessory with a verified palette swatch.
    DrawableWithPalette,
    /// Single drawable garment/hair/accessory without a palette swatch (`flags & 0xf == 1`).
    Drawable,
    /// Composite/tag/bundle handle (`flags & 0xf == 0`).
    Composite,
}

/// Result of filtering and prioritizing missing remote items before slicing to `layer_budget`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrioritizedMissing {
    /// Applicable missing items sorted highest visual impact first (deterministic tie-break).
    pub applicable: Vec<Item>,
    /// Distinct missing items that cannot resolve on this model (dropped before budgeting).
    pub skipped_unapplicable: usize,
}

/// Visual priority tier for an applicable missing item (lower value = applied first):
/// completely absent visible garments/hair ahead of composite tags and colour-only tweaks.
fn visual_priority_rank(kind: ItemKind, already_worn_wrong_colour: bool) -> u8 {
    match (already_worn_wrong_colour, kind) {
        (false, ItemKind::DrawableWithPalette) => 0,
        (false, ItemKind::Drawable) => 1,
        (false, ItemKind::Composite) => 2,
        (true, ItemKind::DrawableWithPalette) => 3,
        (true, ItemKind::Drawable) => 4,
        (true, ItemKind::Composite) => 5,
        (_, ItemKind::Unapplicable) => u8::MAX,
    }
}

/// Filters unapplicable remote items and orders remaining missing items by visual impact
/// so reaching the 23/24 layer cap drops the least-impactful items instead of arbitrary high hashes.
pub fn prioritize_missing(remote: &[Item], here: &[Item], mut classify: impl FnMut(Item) -> ItemKind) -> PrioritizedMissing {
    let lacking = missing(remote, here);
    let mut ranked: Vec<(u8, usize, Item)> = Vec::with_capacity(lacking.len());
    let mut skipped_unapplicable = 0usize;
    for (idx, item) in lacking.into_iter().enumerate() {
        let kind = classify(item);
        if kind == ItemKind::Unapplicable {
            skipped_unapplicable += 1;
            continue;
        }
        let already_worn_wrong_colour = here.iter().any(|&(h_item, _)| h_item == item.0);
        ranked.push((visual_priority_rank(kind, already_worn_wrong_colour), idx, item));
    }
    ranked.sort_by_key(|&(rank, idx, _)| (rank, idx));
    PrioritizedMissing {
        applicable: ranked.into_iter().map(|(_, _, it)| it).collect(),
        skipped_unapplicable,
    }
}

/// Remote items the stand-in lacks: not there at all, or there in another
/// colour (a remote palette of 0 accepts any). In the remote order, no item twice.
pub fn missing(remote: &[Item], here: &[Item]) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    for &(item, palette) in remote {
        if item == 0 || out.iter().any(|(i, _)| *i == item) {
            continue;
        }
        let present = here.iter().any(|&(i, p)| i == item && (palette == 0 || p == palette));
        if !present {
            out.push((item, palette));
        }
    }
    out
}

/// How many more items the title takes on a person with `layers` layers.
pub fn layer_budget(layers: u32) -> usize {
    MAX_PED_LAYERS.saturating_sub(LAYER_HEADROOM).saturating_sub(layers) as usize
}

/// How a stand-in compares with what the remote player wears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Verified {
    /// Remote items on the stand-in in the right colour.
    pub present: usize,
    /// Remote items (distinct, non-zero).
    pub wanted: usize,
    /// Remote items on the stand-in but in another colour.
    pub wrong_colour: usize,
}

pub fn verify(remote: &[Item], here: &[Item]) -> Verified {
    let lacking = missing(remote, here);
    let mut wanted = 0;
    let mut seen: Vec<u32> = Vec::new();
    for &(item, _) in remote {
        if item != 0 && !seen.contains(&item) {
            seen.push(item);
            wanted += 1;
        }
    }
    let wrong_colour = lacking.iter().filter(|(item, _)| here.iter().any(|(i, _)| i == item)).count();
    Verified { present: wanted - lacking.len(), wanted, wrong_colour }
}

/// What one remote appearance came to when it was planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub pass: u8,
    pub wanted: usize,
    pub already: usize,
    pub to_apply: usize,
    /// Missing items skipped up-front because the model cannot resolve a handle for them.
    pub skipped_unapplicable: usize,
    /// Applicable lacking items left out because of the 23/24 layer cap.
    pub over_budget: usize,
    pub layers: u32,
}

/// Honest outcome of a read-back check (`OutfitSync::verified`).
/// Only [`VerifyOutcome::Verified`] means every wanted remote item matched in the right colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Every distinct remote item is present on the stand-in in the right palette.
    Verified,
    /// Incomplete with layers and passes remaining: a bounded retry pass is scheduled after cooldown.
    RetryScheduled {
        pass: u8,
        next_pass: u8,
        present: usize,
        wanted: usize,
        missing: usize,
        wrong_colour: usize,
        layers: u32,
    },
    /// Hit the 23/24 layer cap right after applying a batch: one bounded read-only settle check scheduled
    /// (zero extra `ApplyOutfit` calls).
    CappedRecheckScheduled {
        pass: u8,
        present: usize,
        wanted: usize,
        missing: usize,
        wrong_colour: usize,
        layers: u32,
    },
    /// Settled incomplete at the 23/24 layer cap (never falsely reported as verified).
    CappedIncomplete {
        present: usize,
        wanted: usize,
        missing: usize,
        wrong_colour: usize,
        skipped_unapplicable: usize,
        layers: u32,
    },
    /// Settled incomplete after exhausting bounded retry passes or with only unapplicable items left.
    IncompleteExhausted {
        present: usize,
        wanted: usize,
        missing: usize,
        wrong_colour: usize,
        skipped_unapplicable: usize,
        layers: u32,
    },
}

impl VerifyOutcome {
    pub fn is_verified(self) -> bool {
        matches!(self, VerifyOutcome::Verified)
    }

    pub fn will_retry_or_recheck(self) -> bool {
        matches!(self, VerifyOutcome::RetryScheduled { .. } | VerifyOutcome::CappedRecheckScheduled { .. })
    }
}

/// What [`OutfitSync::step`] asks the caller to do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutfitStep {
    Nothing,
    /// Hand these to `ApplyOutfit` (mode 1).
    Apply(Vec<Item>),
    /// Read the stand-in back and call [`OutfitSync::verified`].
    Verify,
}

/// One stand-in's outfit sync: prioritize applicable items, apply a few per tick,
/// read back honestly, and bound all retries without ever raising [`MAX_PED_LAYERS`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutfitSync {
    /// The remote appearance hash being (or last) applied; 0 none.
    hash: u32,
    pass: u8,
    queue: Vec<Item>,
    cursor: usize,
    next_ms: f64,
    retry_after_ms: f64,
    verify_at: Option<f64>,
    applied_this_pass: usize,
    capped_rechecks: u8,
    last_skipped_unapplicable: usize,
    last_applicable_missing: usize,
    /// The remote appearance is settled (verified, layer-capped, or bounded retries exhausted).
    done: bool,
}

impl OutfitSync {
    /// Forget everything (a new stand-in).
    pub fn reset(&mut self) {
        *self = OutfitSync::default();
    }

    /// Whether `hash` needs planning now (a new remote appearance, or a bounded retry whose cooldown elapsed).
    pub fn wants_plan(&self, hash: u32, now: f64) -> bool {
        if hash == 0 {
            return false;
        }
        hash != self.hash || (!self.done && self.queue.is_empty() && self.verify_at.is_none() && now >= self.retry_after_ms)
    }

    pub fn is_busy(&self) -> bool {
        self.cursor < self.queue.len() || self.verify_at.is_some()
    }

    /// Plans remote appearance `hash` against what the stand-in wears now (treating all
    /// non-zero remote items as [`ItemKind::Drawable`]).
    pub fn plan(&mut self, hash: u32, remote: &[Item], here: &[Item], layers: u32, now: f64) -> Plan {
        self.plan_with_kinds(hash, remote, here, layers, now, |(_, pal)| {
            if pal != 0 { ItemKind::DrawableWithPalette } else { ItemKind::Drawable }
        })
    }

    /// Plans remote appearance `hash` using engine-probed [`ItemKind`] classification:
    /// excludes unapplicable items, prioritizes visible missing garments ahead of colour-only
    /// swaps, and strictly respects `layer_budget(layers)` (`<= 23/24` layers).
    pub fn plan_with_kinds(
        &mut self,
        hash: u32,
        remote: &[Item],
        here: &[Item],
        layers: u32,
        now: f64,
        classify: impl FnMut(Item) -> ItemKind,
    ) -> Plan {
        if hash != self.hash {
            self.hash = hash;
            self.pass = 0;
            self.capped_rechecks = 0;
            self.retry_after_ms = f64::MIN;
        }
        self.pass = self.pass.saturating_add(1);
        let prioritized = prioritize_missing(remote, here, classify);
        let budget = layer_budget(layers);
        let to_apply = prioritized.applicable.len().min(budget);
        let over_budget = prioritized.applicable.len().saturating_sub(to_apply);
        let v = verify(remote, here);
        self.queue = prioritized.applicable[..to_apply].to_vec();
        self.cursor = 0;
        self.next_ms = now;
        self.applied_this_pass = to_apply;
        self.last_skipped_unapplicable = prioritized.skipped_unapplicable;
        self.last_applicable_missing = prioritized.applicable.len();
        self.done = false;
        self.verify_at = (to_apply == 0).then_some(now);
        Plan {
            pass: self.pass,
            wanted: v.wanted,
            already: v.present,
            to_apply,
            skipped_unapplicable: prioritized.skipped_unapplicable,
            over_budget,
            layers,
        }
    }

    /// The next thing to do at `now`.
    pub fn step(&mut self, now: f64) -> OutfitStep {
        if self.cursor < self.queue.len() {
            if now < self.next_ms {
                return OutfitStep::Nothing;
            }
            let end = (self.cursor + BATCH_ITEMS).min(self.queue.len());
            let batch = self.queue[self.cursor..end].to_vec();
            self.cursor = end;
            self.next_ms = now + BATCH_EVERY_MS;
            if self.cursor == self.queue.len() {
                self.verify_at = Some(now + VERIFY_AFTER_MS);
            }
            return OutfitStep::Apply(batch);
        }
        match self.verify_at {
            Some(t) if now >= t => {
                self.verify_at = None;
                OutfitStep::Verify
            }
            _ => OutfitStep::Nothing,
        }
    }

    /// The layer cap was reached before the queue was done: stop here.
    pub fn stop(&mut self, now: f64) {
        if self.cursor < self.queue.len() {
            self.cursor = self.queue.len();
            self.verify_at = Some(now + VERIFY_AFTER_MS);
        }
    }

    /// Evaluates the read-back result honestly:
    /// - Returns [`VerifyOutcome::Verified`] ONLY when every wanted item matched in the right colour.
    /// - Schedules at most one bounded read-only settle re-check at the 23/24 layer cap after an applied pass,
    ///   then settles in [`VerifyOutcome::CappedIncomplete`] (never falsely verified, zero extra `ApplyOutfit` calls).
    /// - Schedules bounded cooldown retries only while layers and passes remain and applicable items exist.
    pub fn verified(&mut self, v: Verified, layers: u32, now: f64) -> VerifyOutcome {
        self.queue.clear();
        self.cursor = 0;
        let missing = v.wanted.saturating_sub(v.present);
        if missing == 0 && v.wrong_colour == 0 {
            self.done = true;
            return VerifyOutcome::Verified;
        }
        if self.last_applicable_missing == 0 {
            self.done = true;
            return if layer_budget(layers) == 0 {
                VerifyOutcome::CappedIncomplete {
                    present: v.present,
                    wanted: v.wanted,
                    missing,
                    wrong_colour: v.wrong_colour,
                    skipped_unapplicable: self.last_skipped_unapplicable,
                    layers,
                }
            } else {
                VerifyOutcome::IncompleteExhausted {
                    present: v.present,
                    wanted: v.wanted,
                    missing,
                    wrong_colour: v.wrong_colour,
                    skipped_unapplicable: self.last_skipped_unapplicable,
                    layers,
                }
            };
        }
        if layer_budget(layers) == 0 {
            if self.applied_this_pass > 0 && self.capped_rechecks < MAX_CAPPED_RECHECKS {
                self.capped_rechecks = self.capped_rechecks.saturating_add(1);
                self.applied_this_pass = 0;
                self.verify_at = Some(now + CAPPED_RECHECK_MS);
                self.done = false;
                return VerifyOutcome::CappedRecheckScheduled {
                    pass: self.pass,
                    present: v.present,
                    wanted: v.wanted,
                    missing,
                    wrong_colour: v.wrong_colour,
                    layers,
                };
            }
            self.done = true;
            return VerifyOutcome::CappedIncomplete {
                present: v.present,
                wanted: v.wanted,
                missing,
                wrong_colour: v.wrong_colour,
                skipped_unapplicable: self.last_skipped_unapplicable,
                layers,
            };
        }
        if self.pass < MAX_PASSES {
            self.done = false;
            self.retry_after_ms = now + RETRY_COOLDOWN_MS;
            return VerifyOutcome::RetryScheduled {
                pass: self.pass,
                next_pass: self.pass.saturating_add(1),
                present: v.present,
                wanted: v.wanted,
                missing,
                wrong_colour: v.wrong_colour,
                layers,
            };
        }
        self.done = true;
        VerifyOutcome::IncompleteExhausted {
            present: v.present,
            wanted: v.wanted,
            missing,
            wrong_colour: v.wrong_colour,
            skipped_unapplicable: self.last_skipped_unapplicable,
            layers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pretend stand-in: `PickOutfit` gave it `base` in one layer; each
    /// applied item is a new layer, refused past the cap.
    struct Ped {
        items: Vec<Item>,
        layers: u32,
        refused: usize,
    }

    impl Ped {
        fn new(base: &[Item]) -> Ped {
            Ped { items: base.to_vec(), layers: 1, refused: 0 }
        }
        fn apply(&mut self, batch: &[Item]) {
            for &(item, palette) in batch {
                if self.layers > MAX_PED_LAYERS - 1 {
                    self.refused += 1;
                    continue;
                }
                self.layers += 1;
                self.items.retain(|(i, _)| *i != item);
                self.items.push((item, palette));
            }
        }
    }

    const WHITE: u32 = 0x44e2_1c90;
    const RED: u32 = 0x1e2f_0834;

    fn remote() -> Vec<Item> {
        // 40 items, ascending: the body the stand-in shares, plus a cap,
        // a red shirt and shoes at the top of the hash range.
        let mut r: Vec<Item> = (1..=37u32).map(|i| (i * 0x0100_0000, WHITE)).collect();
        r.push((0xa100_0000, RED));
        r.push((0xc300_0000, WHITE));
        r.push((0xf000_0001, WHITE));
        r
    }

    fn base() -> Vec<Item> {
        // `PickOutfit`: the same body, a white shirt (the remote's item in another colour), no cap or shoes.
        let mut b: Vec<Item> = (1..=37u32).map(|i| (i * 0x0100_0000, WHITE)).collect();
        b.push((0xa100_0000, WHITE));
        b.push((0x0000_0042, WHITE));
        b
    }

    fn run(
        sync: &mut OutfitSync,
        ped: &mut Ped,
        hash: u32,
        remote: &[Item],
        mut now: f64,
    ) -> (Vec<Plan>, Vec<(Verified, VerifyOutcome)>, f64) {
        let mut plans = Vec::new();
        let mut checks = Vec::new();
        for _ in 0..2000 {
            if sync.wants_plan(hash, now) {
                plans.push(sync.plan(hash, remote, &ped.items, ped.layers, now));
            }
            match sync.step(now) {
                OutfitStep::Nothing => {}
                OutfitStep::Apply(batch) => {
                    assert!(batch.len() <= BATCH_ITEMS);
                    ped.apply(&batch);
                }
                OutfitStep::Verify => {
                    let v = verify(remote, &ped.items);
                    let outcome = sync.verified(v, ped.layers, now);
                    checks.push((v, outcome));
                }
            }
            if !sync.wants_plan(hash, now) && !sync.is_busy() && !checks.is_empty() && !checks.last().unwrap().1.will_retry_or_recheck() {
                break;
            }
            now += 10.0;
        }
        (plans, checks, now)
    }

    #[test]
    fn only_what_the_stand_in_lacks_is_layered_and_it_is_all_there_after() {
        let r = remote();
        let mut ped = Ped::new(&base());
        let mut sync = OutfitSync::default();
        let (plans, checks, _) = run(&mut sync, &mut ped, 0x6941_4742, &r, 0.0);
        assert_eq!(plans.len(), 1);
        let p = plans[0];
        assert_eq!((p.wanted, p.already, p.to_apply, p.over_budget), (40, 37, 3, 0), "{p:?}");
        assert_eq!(ped.refused, 0);
        assert_eq!(ped.layers, 4);
        assert_eq!(checks, vec![(Verified { present: 40, wanted: 40, wrong_colour: 0 }, VerifyOutcome::Verified)]);
        // Settled: nothing more for the same appearance.
        assert!(!sync.wants_plan(0x6941_4742, 1e9));
        assert_eq!(sync.step(1e9), OutfitStep::Nothing);
    }

    #[test]
    fn the_old_way_hits_the_layer_cap_and_loses_the_top_of_the_list() {
        // Every remote item layered on (what the 32-item version did): refused past 23.
        let r = remote();
        let mut ped = Ped::new(&base());
        ped.apply(&r);
        assert_eq!(ped.layers, MAX_PED_LAYERS);
        assert_eq!(ped.refused, r.len() - (MAX_PED_LAYERS as usize - 1));
        let v = verify(&r, &ped.items);
        assert!(v.present < v.wanted, "{v:?}");
        assert!(!ped.items.contains(&(0xa100_0000, RED)), "the red shirt never made it");
    }

    #[test]
    fn items_go_out_a_few_per_batch_on_a_timer() {
        let r: Vec<Item> = (1..=10u32).map(|i| (i, 0)).collect();
        let mut sync = OutfitSync::default();
        let p = sync.plan(7, &r, &[], 1, 100.0);
        assert_eq!(p.to_apply, 10);
        assert_eq!(sync.step(100.0), OutfitStep::Apply(r[..4].to_vec()));
        assert_eq!(sync.step(100.0 + BATCH_EVERY_MS - 1.0), OutfitStep::Nothing, "not before the next slot");
        assert_eq!(sync.step(100.0 + BATCH_EVERY_MS), OutfitStep::Apply(r[4..8].to_vec()));
        let last = 100.0 + 2.0 * BATCH_EVERY_MS;
        assert_eq!(sync.step(last), OutfitStep::Apply(r[8..].to_vec()));
        assert!(sync.is_busy());
        assert_eq!(sync.step(last + VERIFY_AFTER_MS - 1.0), OutfitStep::Nothing, "read back a second later");
        assert_eq!(sync.step(last + VERIFY_AFTER_MS), OutfitStep::Verify);
        assert_eq!(sync.step(last + VERIFY_AFTER_MS + 1.0), OutfitStep::Nothing);
    }

    #[test]
    fn the_layer_cap_bounds_the_plan_and_a_second_pass_retries_once_after_cooldown() {
        let r: Vec<Item> = (1..=30u32).map(|i| (i, 0)).collect();
        let mut sync = OutfitSync::default();
        let p = sync.plan(9, &r, &[], 20, 0.0);
        assert_eq!(layer_budget(20), 3);
        assert_eq!((p.to_apply, p.over_budget), (3, 27));
        assert_eq!(layer_budget(23), 0);
        assert_eq!(layer_budget(40), 0);
        // Nothing fits at 23/24 cap: no batch, straight to read-back, reports CappedIncomplete (never Verified!).
        let mut full = OutfitSync::default();
        let p = full.plan(9, &r, &[], 23, 0.0);
        assert_eq!(p.to_apply, 0);
        assert_eq!(full.step(0.0), OutfitStep::Verify);
        let outcome = full.verified(verify(&r, &[]), 23, 0.0);
        assert!(matches!(outcome, VerifyOutcome::CappedIncomplete { present: 0, wanted: 30, missing: 30, layers: 23, .. }));
        assert!(!outcome.is_verified());
        assert!(!full.wants_plan(9, 10_000.0));

        // Streaming was slow: bounded retry runs only after RETRY_COOLDOWN_MS, then stops in IncompleteExhausted.
        let mut slow = OutfitSync::default();
        slow.plan(5, &r[..4], &[], 1, 0.0);
        let o1 = slow.verified(verify(&r[..4], &r[..2]), 3, 1_000.0);
        assert!(matches!(o1, VerifyOutcome::RetryScheduled { pass: 1, next_pass: 2, missing: 2, .. }));
        assert!(!slow.wants_plan(5, 1_000.0 + RETRY_COOLDOWN_MS - 1.0), "must respect retry cooldown");
        assert!(slow.wants_plan(5, 1_000.0 + RETRY_COOLDOWN_MS));
        let p = slow.plan(5, &r[..4], &r[..2], 3, 1_000.0 + RETRY_COOLDOWN_MS);
        assert_eq!((p.pass, p.to_apply), (2, 2));
        let o2 = slow.verified(verify(&r[..4], &r[..3]), 4, 4_000.0);
        assert!(matches!(o2, VerifyOutcome::IncompleteExhausted { present: 3, wanted: 4, missing: 1, .. }));
        assert!(!o2.is_verified());
        assert!(!slow.wants_plan(5, 100_000.0));
        // A new remote appearance starts over immediately.
        assert!(slow.wants_plan(6, 4_001.0));
        assert_eq!(slow.plan(6, &r[..1], &[], 4, 4_001.0).pass, 1);
        // stop() ends the queue early and still reads back.
        let mut s = OutfitSync::default();
        s.plan(8, &r, &[], 1, 0.0);
        assert!(matches!(s.step(0.0), OutfitStep::Apply(_)));
        s.stop(0.0);
        assert_eq!(s.step(VERIFY_AFTER_MS), OutfitStep::Verify);
    }

    #[test]
    fn secondary_23_layer_cap_prioritizes_applicable_visuals_and_never_falsely_verifies() {
        // Reproduces real RC1 secondary protagonist case: 24 base items already worn, 54 total remote items
        // (30 lacking: 4 unapplicable, 18 missing palette garments, 4 missing plain garments, 4 colour-only tweaks).
        let base_items: Vec<Item> = (1..=24u32).map(|i| (i * 10, WHITE)).collect();
        let mut here = base_items.clone();
        // Put 4 colour-only mismatches at the LOWEST hashes (which naive hash order used to pick first!).
        for i in 1..=4u32 {
            here.push((i, WHITE));
        }
        let mut remote_items: Vec<Item> = Vec::new();
        // Low-hash colour-only tweaks (4)
        for i in 1..=4u32 {
            remote_items.push((i, RED));
        }
        // Low-hash unapplicable items (4) that must NOT steal layer slots
        for i in 5..=8u32 {
            remote_items.push((i, RED));
        }
        // Shared base items (24)
        remote_items.extend_from_slice(&base_items);
        // High-hash missing plain drawables (4)
        for i in 1000..1004u32 {
            remote_items.push((i, 0));
        }
        // Highest-hash missing outer garments with explicit palettes (18) — previously clipped at 23/24!
        for i in 2000..2018u32 {
            remote_items.push((i, RED));
        }
        assert_eq!(remote_items.len(), 54);

        let classify = |(id, pal): Item| match id {
            5..=8 => ItemKind::Unapplicable,
            _ if pal != 0 => ItemKind::DrawableWithPalette,
            _ => ItemKind::Drawable,
        };

        let mut ped = Ped::new(&here);
        let mut sync = OutfitSync::default();
        let plan = sync.plan_with_kinds(0x1b87_0a63, &remote_items, &ped.items, ped.layers, 0.0, classify);
        // Hard engine limit stays strictly 23/24 (layer_budget(1) == 22, never raised).
        assert_eq!(MAX_PED_LAYERS, 24);
        assert_eq!(LAYER_HEADROOM, 1);
        assert_eq!(plan.wanted, 54);
        assert_eq!(plan.already, 24);
        assert_eq!(plan.skipped_unapplicable, 4);
        assert_eq!(plan.to_apply, 22);
        assert_eq!(plan.over_budget, 4);

        // Drain all batches and verify every single high-priority missing garment landed!
        let mut now = 0.0;
        let mut outcomes = Vec::new();
        for _ in 0..1000 {
            match sync.step(now) {
                OutfitStep::Nothing => {}
                OutfitStep::Apply(batch) => ped.apply(&batch),
                OutfitStep::Verify => {
                    let v = verify(&remote_items, &ped.items);
                    outcomes.push((v, sync.verified(v, ped.layers, now)));
                }
            }
            if !sync.is_busy() && !outcomes.is_empty() && !outcomes.last().unwrap().1.will_retry_or_recheck() {
                break;
            }
            now += 10.0;
        }
        assert_eq!(ped.layers, 23, "must never exceed 23/24 layers");
        assert_eq!(ped.refused, 0);
        // All 18 high-hash palette garments + 4 missing plain garments landed (0 slots wasted on unapplicable or colour tweaks).
        for i in 2000..2018u32 {
            assert!(ped.items.contains(&(i, RED)), "missing prioritized garment {i}");
        }
        for i in 1000..1004u32 {
            assert!(ped.items.contains(&(i, 0)), "missing prioritized plain drawable {i}");
        }
        // First read-back schedules at most 1 bounded read-only settle re-check; second settles in CappedIncomplete (NEVER Verified!).
        assert_eq!(outcomes.len(), 2);
        assert!(matches!(outcomes[0].1, VerifyOutcome::CappedRecheckScheduled { present: 46, wanted: 54, missing: 8, wrong_colour: 4, layers: 23, .. }));
        assert!(matches!(outcomes[1].1, VerifyOutcome::CappedIncomplete { present: 46, wanted: 54, missing: 8, wrong_colour: 4, skipped_unapplicable: 4, layers: 23 }));
        assert!(!outcomes[1].1.is_verified());
        // Bounded: no further plan or apply churn after settling.
        assert!(!sync.wants_plan(0x1b87_0a63, now + 60_000.0));
        assert_eq!(sync.step(now + 60_000.0), OutfitStep::Nothing);

        // New remote hash while already at 23/24 cap: zero Apply calls, zero recheck loop, honest CappedIncomplete immediately.
        assert!(sync.wants_plan(0xed4a_01f4, now + 100.0));
        let p2 = sync.plan_with_kinds(0xed4a_01f4, &remote_items, &ped.items, ped.layers, now + 100.0, classify);
        assert_eq!(p2.to_apply, 0);
        assert_eq!(sync.step(now + 100.0), OutfitStep::Verify);
        let o_new = sync.verified(verify(&remote_items, &ped.items), ped.layers, now + 100.0);
        assert!(matches!(o_new, VerifyOutcome::CappedIncomplete { present: 46, wanted: 54, layers: 23, .. }));
        assert!(!sync.wants_plan(0xed4a_01f4, now + 60_000.0));
    }

    #[test]
    fn unapplicable_only_missing_items_never_retry_or_falsely_verify() {
        let remote = [(1, RED), (2, RED), (3, RED)];
        let here = [(1, RED)];
        let mut sync = OutfitSync::default();
        let p = sync.plan_with_kinds(0xaaaa, &remote, &here, 5, 0.0, |_| ItemKind::Unapplicable);
        assert_eq!((p.to_apply, p.skipped_unapplicable, p.over_budget), (0, 2, 0));
        assert_eq!(sync.step(0.0), OutfitStep::Verify);
        let o = sync.verified(verify(&remote, &here), 5, 0.0);
        assert!(matches!(
            o,
            VerifyOutcome::IncompleteExhausted { present: 1, wanted: 3, missing: 2, skipped_unapplicable: 2, layers: 5, .. }
        ));
        assert!(!o.is_verified());
        assert!(!sync.wants_plan(0xaaaa, 60_000.0));
    }

    #[test]
    fn bounded_recheck_recovers_once_if_layers_drop_below_cap_and_stays_under_limit() {
        let r: Vec<Item> = (1..=25u32).map(|i| (i, RED)).collect();
        let mut sync = OutfitSync::default();
        let p1 = sync.plan(0xbbbb, &r, &[], 1, 0.0);
        assert_eq!((p1.pass, p1.to_apply, p1.over_budget), (1, 22, 3));
        // After pass 1 settles at 23/24 with 22/25 present, first verify schedules 1 read-only re-check.
        let o1 = sync.verified(verify(&r, &r[..22]), 23, 1_500.0);
        assert!(matches!(o1, VerifyOutcome::CappedRecheckScheduled { present: 22, wanted: 25, layers: 23, .. }));
        assert_eq!(sync.step(1_500.0 + CAPPED_RECHECK_MS - 1.0), OutfitStep::Nothing);
        assert_eq!(sync.step(1_500.0 + CAPPED_RECHECK_MS), OutfitStep::Verify);
        // Suppose engine freed 1 layer (layers dropped to 22): bounded pass 2 runs once after cooldown.
        let o2 = sync.verified(verify(&r, &r[..22]), 22, 3_500.0);
        assert!(matches!(o2, VerifyOutcome::RetryScheduled { pass: 1, next_pass: 2, layers: 22, .. }));
        assert!(!sync.wants_plan(0xbbbb, 3_500.0 + RETRY_COOLDOWN_MS - 1.0));
        let p2 = sync.plan(0xbbbb, &r, &r[..22], 22, 3_500.0 + RETRY_COOLDOWN_MS);
        assert_eq!((p2.pass, p2.to_apply, p2.over_budget), (2, 1, 2));
        // Pass 2 reaches 23/24 again with 23/25 present -> bounded cap re-check already spent, settles honestly!
        let o3 = sync.verified(verify(&r, &r[..23]), 23, 6_500.0);
        assert!(matches!(o3, VerifyOutcome::CappedIncomplete { present: 23, wanted: 25, missing: 2, layers: 23, .. }));
        assert!(!o3.is_verified());
        assert!(!sync.wants_plan(0xbbbb, 60_000.0));
    }

    #[test]
    fn colour_differences_count_as_missing_and_verification_says_so() {
        let r = [(1, RED), (2, 0), (3, WHITE), (3, WHITE), (0, RED)];
        let here = [(1, WHITE), (2, 77), (4, WHITE)];
        assert_eq!(missing(&r, &here), vec![(1, RED), (3, WHITE)]);
        assert_eq!(verify(&r, &here), Verified { present: 1, wanted: 3, wrong_colour: 1 });
        assert_eq!(verify(&[], &here), Verified::default());
        let mut s = OutfitSync::default();
        s.reset();
        assert!(!s.wants_plan(0, 0.0), "no appearance: nothing to do");
    }
}
