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
/// Passes per remote appearance (the second one retries what did not take).
pub const MAX_PASSES: u8 = 2;
/// The most entries read from a person's item list (43 chunks of 3 = 129 seen as the engine's ceiling).
pub const READ_ITEMS_LIMIT: usize = 192;

/// `(item, palette)` pairs.
pub type Item = (u32, u32);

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
    /// Lacking items left out because of the layer cap.
    pub over_budget: usize,
    pub layers: u32,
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

/// One stand-in's outfit sync: plan, a few items per tick, read back.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutfitSync {
    /// The remote appearance hash being (or last) applied; 0 none.
    hash: u32,
    pass: u8,
    queue: Vec<Item>,
    cursor: usize,
    next_ms: f64,
    verify_at: Option<f64>,
    /// The remote appearance is settled (verified, or nothing more can be done).
    done: bool,
}

impl OutfitSync {
    /// Forget everything (a new stand-in).
    pub fn reset(&mut self) {
        *self = OutfitSync::default();
    }

    /// Whether `hash` needs planning (a new remote appearance, or a retry pass).
    pub fn wants_plan(&self, hash: u32) -> bool {
        hash != 0 && (hash != self.hash || (!self.done && self.queue.is_empty() && self.verify_at.is_none()))
    }

    pub fn is_busy(&self) -> bool {
        self.cursor < self.queue.len() || self.verify_at.is_some()
    }

    /// Plans remote appearance `hash` against what the stand-in wears now.
    pub fn plan(&mut self, hash: u32, remote: &[Item], here: &[Item], layers: u32, now: f64) -> Plan {
        if hash != self.hash {
            self.hash = hash;
            self.pass = 0;
        }
        self.pass = self.pass.saturating_add(1);
        let lacking = missing(remote, here);
        let budget = layer_budget(layers);
        let to_apply = lacking.len().min(budget);
        let v = verify(remote, here);
        self.queue = lacking[..to_apply].to_vec();
        self.cursor = 0;
        self.next_ms = now;
        self.done = false;
        self.verify_at = (to_apply == 0).then_some(now);
        Plan { pass: self.pass, wanted: v.wanted, already: v.present, to_apply, over_budget: lacking.len() - to_apply, layers }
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

    /// The read-back result: whether another pass is wanted (items still
    /// lacking, layers left, passes left).
    pub fn verified(&mut self, v: Verified, layers: u32) -> bool {
        self.queue.clear();
        self.cursor = 0;
        let again = v.present < v.wanted && layer_budget(layers) > 0 && self.pass < MAX_PASSES;
        self.done = !again;
        again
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

    fn run(sync: &mut OutfitSync, ped: &mut Ped, hash: u32, remote: &[Item], mut now: f64) -> (Vec<Plan>, Vec<Verified>, f64) {
        let mut plans = Vec::new();
        let mut checks = Vec::new();
        for _ in 0..2000 {
            if sync.wants_plan(hash) {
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
                    checks.push(v);
                    sync.verified(v, ped.layers);
                }
            }
            if !sync.wants_plan(hash) && !sync.is_busy() && !checks.is_empty() {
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
        assert_eq!(checks, vec![Verified { present: 40, wanted: 40, wrong_colour: 0 }]);
        // Settled: nothing more for the same appearance.
        assert!(!sync.wants_plan(0x6941_4742));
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
    fn the_layer_cap_bounds_the_plan_and_a_second_pass_retries_once() {
        let r: Vec<Item> = (1..=30u32).map(|i| (i, 0)).collect();
        let mut sync = OutfitSync::default();
        let p = sync.plan(9, &r, &[], 20, 0.0);
        assert_eq!(layer_budget(20), 3);
        assert_eq!((p.to_apply, p.over_budget), (3, 27));
        assert_eq!(layer_budget(23), 0);
        assert_eq!(layer_budget(40), 0);
        // Nothing fits: no batch, straight to the read-back.
        let mut full = OutfitSync::default();
        let p = full.plan(9, &r, &[], 23, 0.0);
        assert_eq!(p.to_apply, 0);
        assert_eq!(full.step(0.0), OutfitStep::Verify);
        assert!(!full.verified(verify(&r, &[]), 23), "no layers left: settled");
        assert!(!full.wants_plan(9));
        // Streaming was slow: what did not take is tried once more, then left.
        let mut slow = OutfitSync::default();
        slow.plan(5, &r[..4], &[], 1, 0.0);
        assert!(slow.verified(verify(&r[..4], &r[..2]), 3), "two missing, room left: again");
        assert!(slow.wants_plan(5));
        let p = slow.plan(5, &r[..4], &r[..2], 3, 0.0);
        assert_eq!((p.pass, p.to_apply), (2, 2));
        assert!(!slow.verified(verify(&r[..4], &r[..3]), 4), "the last pass");
        assert!(!slow.wants_plan(5));
        // A new remote appearance starts over.
        assert!(slow.wants_plan(6));
        assert_eq!(slow.plan(6, &r[..1], &[], 4, 0.0).pass, 1);
        // stop() ends the queue early and still reads back.
        let mut s = OutfitSync::default();
        s.plan(8, &r, &[], 1, 0.0);
        assert!(matches!(s.step(0.0), OutfitStep::Apply(_)));
        s.stop(0.0);
        assert_eq!(s.step(VERIFY_AFTER_MS), OutfitStep::Verify);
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
        assert!(!s.wants_plan(0), "no appearance: nothing to do");
    }
}
