//! Sync v3 / S0: strictly observational vehicle-slot accounting (pure logic).
//!
//! Answers one question with disjoint groups: which live vehicles carry the
//! population type counted by the title's script-vehicle ceiling (type 7), and
//! which of our own lifecycle paths last touched each of them.
//!
//! - [`RetireLedger`]: bounded ring of every retirement / release / destroy
//!   decision the world module takes on a vehicle (path + outcome), keyed by the
//!   script handle **and** the engine entity number so a recycled handle never
//!   matches an older retirement (the number is a lifetime stamp).
//! - [`Census`]: one pass over the vehicle pool, aggregated per population type,
//!   with type-7 vehicles split into exactly one [`Owner`] group each.
//! - [`ChainCounters`]: monotonic per-stage counters of the retire -> release
//!   chain (requested vs. confirmed are separate counters, never subtracted).
//!
//! Nothing here calls the title; the FFI side (`win/world.rs`) feeds it only when
//! `LARP_COOP_SYNC_S0=1`. Reports carry no memory addresses: only script handles'
//! low words, entity numbers, counts and times.

use std::collections::VecDeque;

use crate::native::Entity;

/// Ledger capacity: bounded so a long session never grows memory; overwrites count as drops.
pub const LEDGER_CAP: usize = 1024;
/// Unknown type-7 samples printed per census line.
pub const UNKNOWN_SAMPLES: usize = 6;
/// Census cadence (ms).
pub const CENSUS_EVERY_MS: f64 = 1_000.0;
/// Highest population type bucketed individually (larger values go to `other`).
pub const MAX_POP_TYPE: usize = 8;
/// The population type counted by the title's script-vehicle ceiling.
pub const SCRIPT_POP_TYPE: u32 = 7;

/// Which lifecycle path retired or released a vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RetirePath {
    /// Absent from the census / model change / beyond range.
    Despawn = 0,
    /// Demoted by the headroom replacement at the script ceiling.
    Rotation = 1,
    /// Promoted to a shared vehicle by the server (kept in place).
    Promoted = 2,
    /// Mirror -> Owner in-place adoption.
    AdoptOwner = 3,
    /// Mirror -> Solo natural release.
    ReleaseSolo = 4,
    /// Dormant cache eviction (TTL, trim or pressure) consumed by the destroy pump.
    Evict = 5,
    /// Every other caller of the mirror release (teardown, drain).
    Other = 6,
}

/// What actually happened at that step. Requested and confirmed outcomes are distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RetireOutcome {
    /// Parked hidden in the dormant cache (still a live vehicle).
    Parked = 0,
    /// Pushed straight to the paced destroy queue (dormant cap 0).
    QueuedDestroy = 1,
    /// Forgotten in place because shared/ridden/being entered (still a live vehicle).
    KeptInPlace = 2,
    /// The handle no longer existed when retired.
    GoneBefore = 3,
    /// The handle existed but its live record did not match: nothing was done.
    RecordMismatch = 4,
    /// Mission flag release was *requested* (no confirmation implied).
    ReleaseRequested = 5,
    /// Kept as a mission entity on purpose (mission-locked during a mission).
    KeptMission = 6,
    /// Destroy pump: entry dropped because the delete ledger claimed it recently.
    DropClaimDup = 7,
    /// Destroy pump: entry dropped because the live record no longer matched.
    DropNoRecord = 8,
    /// Destroy pump: already being destroyed by the title.
    DropBeingDestroyed = 9,
    /// Destroy pump: nothing destroyable remained after the release.
    DropAfterRelease = 10,
    /// Destroy pump: the handle was gone before the pump reached it.
    DropGone = 11,
    /// Destroy queued on the title's deferred queue (not yet confirmed gone).
    DestroyQueued = 12,
    /// Destroy refused: already pending in the title.
    DestroyAlreadyPending = 13,
    /// Destroy refused: not destroyable.
    DestroyNotDestroyable = 14,
}

pub const OUTCOMES: usize = 15;
pub const PATHS: usize = 7;

impl RetireOutcome {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Parked => "parked",
            Self::QueuedDestroy => "queued",
            Self::KeptInPlace => "kept_in_place",
            Self::GoneBefore => "gone_before",
            Self::RecordMismatch => "rec_mismatch",
            Self::ReleaseRequested => "release_req",
            Self::KeptMission => "kept_mission",
            Self::DropClaimDup => "drop_claim_dup",
            Self::DropNoRecord => "drop_no_rec",
            Self::DropBeingDestroyed => "drop_deleting",
            Self::DropAfterRelease => "drop_after_rel",
            Self::DropGone => "drop_gone",
            Self::DestroyQueued => "destroy_queued",
            Self::DestroyAlreadyPending => "destroy_pending",
            Self::DestroyNotDestroyable => "destroy_refused",
        }
    }

    const ALL: [Self; OUTCOMES] = [
        Self::Parked,
        Self::QueuedDestroy,
        Self::KeptInPlace,
        Self::GoneBefore,
        Self::RecordMismatch,
        Self::ReleaseRequested,
        Self::KeptMission,
        Self::DropClaimDup,
        Self::DropNoRecord,
        Self::DropBeingDestroyed,
        Self::DropAfterRelease,
        Self::DropGone,
        Self::DestroyQueued,
        Self::DestroyAlreadyPending,
        Self::DestroyNotDestroyable,
    ];
}

impl RetirePath {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Despawn => "despawn",
            Self::Rotation => "rotation",
            Self::Promoted => "promoted",
            Self::AdoptOwner => "adopt",
            Self::ReleaseSolo => "solo",
            Self::Evict => "evict",
            Self::Other => "other",
        }
    }
}

/// One ledger entry: the full script handle plus the engine entity number when it
/// could be read (`None` = no data; such an event never matches a live vehicle).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetireEvent {
    pub handle: Entity,
    pub number: Option<u32>,
    pub net_id: u16,
    /// Owner-side generation of the mirrored life (0 = unknown).
    pub generation: u16,
    /// When the census first saw the vehicle gone after a releasing outcome (S5 confirmation).
    pub confirmed_ms: Option<f64>,
    pub path: RetirePath,
    pub outcome: RetireOutcome,
    pub at_ms: f64,
}

/// Bounded retirement history plus monotonic chain counters.
#[derive(Debug, Default)]
pub struct RetireLedger {
    ring: VecDeque<RetireEvent>,
    pub overwritten: u64,
    pub counters: ChainCounters,
}

/// Monotonic counters per (path, outcome). Never subtract groups of different meaning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainCounters {
    pub by_outcome: [u64; OUTCOMES],
    pub by_path: [u64; PATHS],
}

impl RetireLedger {
    pub fn record(&mut self, ev: RetireEvent) {
        if self.ring.len() >= LEDGER_CAP {
            self.ring.pop_front();
            self.overwritten += 1;
        }
        self.counters.by_outcome[ev.outcome as usize] += 1;
        self.counters.by_path[ev.path as usize] += 1;
        self.ring.push_back(ev);
    }

    /// Latest event with the exact identity of this live vehicle (full handle and
    /// entity number). A different number means the handle was recycled: no match.
    /// When either number is missing the identity cannot be trusted: [`Match::NoData`].
    pub fn last_for(&self, handle: Entity, number: Option<u32>) -> Match<'_> {
        let mut no_data = false;
        for e in self.ring.iter().rev().filter(|e| e.handle == handle) {
            match (e.number, number) {
                (Some(a), Some(b)) if a == b => return Match::Exact(e),
                (Some(_), Some(_)) => {}
                _ => no_data = true,
            }
        }
        if no_data { Match::NoData } else { Match::None }
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// S5: marks releasing events (destroy queued / release requested / queued for destroy) whose
    /// exact vehicle is no longer in the pool as confirmed. `present` = `(handle, number)` of every
    /// pool vehicle this census. Only the latest event per identity counts.
    pub fn confirm_absent(&mut self, present: &std::collections::HashSet<(Entity, u32)>, now_ms: f64) -> ConfirmStats {
        let mut st = ConfirmStats::default();
        let mut seen: std::collections::HashSet<(Entity, u32)> = std::collections::HashSet::new();
        for e in self.ring.iter_mut().rev() {
            let Some(n) = e.number else { continue };
            if !seen.insert((e.handle, n)) {
                continue;
            }
            let releasing = matches!(
                e.outcome,
                RetireOutcome::DestroyQueued | RetireOutcome::ReleaseRequested | RetireOutcome::QueuedDestroy
            );
            if !releasing {
                continue;
            }
            if e.confirmed_ms.is_some() {
                st.confirmed_total += 1;
                continue;
            }
            if present.contains(&(e.handle, n)) {
                st.pending += 1;
                st.pending_age_max_ms = st.pending_age_max_ms.max(now_ms - e.at_ms);
            } else {
                e.confirmed_ms = Some(now_ms);
                st.confirmed_now += 1;
                st.confirmed_total += 1;
                st.latency_max_ms = st.latency_max_ms.max(now_ms - e.at_ms);
            }
        }
        st
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

/// Result of a ledger lookup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Match<'a> {
    Exact(&'a RetireEvent),
    /// Same handle seen, but an entity number was missing on one side.
    NoData,
    None,
}

/// Result of [`RetireLedger::confirm_absent`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ConfirmStats {
    pub confirmed_now: u32,
    pub confirmed_total: u32,
    /// Releasing outcome recorded but the vehicle is still in the pool.
    pub pending: u32,
    pub pending_age_max_ms: f64,
    pub latency_max_ms: f64,
}

/// Disjoint attribution group of one live type-7 vehicle (first match wins, in this order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Owner {
    /// Currently materialized mirror (`Here`).
    Mirror = 0,
    /// In our dormant cache.
    Dormant = 1,
    /// In our paced destroy queue.
    EvictQueue = 2,
    /// Shared vehicle / protected / the local player's.
    Shared = 3,
    /// Hands-off or promoted in place.
    HandsOff = 4,
    /// Owner-published street vehicle (adopted or scanned).
    OwnerPublished = 5,
    /// The title already flags it as being destroyed.
    Deleting = 6,
    /// Not tracked now, but our ledger saw this exact vehicle retired (see the outcome breakdown).
    Retired = 7,
    /// Same handle in the ledger but identity incomplete (no entity number): no data.
    NoData = 8,
    /// Not tracked and never seen by the ledger: another consumer or a lost ask.
    Unknown = 9,
}

pub const OWNERS: usize = 10;

impl Owner {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Mirror => "mirror",
            Self::Dormant => "dormant",
            Self::EvictQueue => "evict_q",
            Self::Shared => "shared",
            Self::HandsOff => "hands_off",
            Self::OwnerPublished => "owner_pub",
            Self::Deleting => "deleting",
            Self::Retired => "retired",
            Self::NoData => "no_data",
            Self::Unknown => "unknown",
        }
    }
    const ALL: [Self; OWNERS] = [
        Self::Mirror,
        Self::Dormant,
        Self::EvictQueue,
        Self::Shared,
        Self::HandsOff,
        Self::OwnerPublished,
        Self::Deleting,
        Self::Retired,
        Self::NoData,
        Self::Unknown,
    ];
}

/// What the FFI side knows about one live vehicle at census time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Membership {
    pub mirror: bool,
    pub dormant: bool,
    pub evict_queue: bool,
    pub shared: bool,
    pub hands_off: bool,
    pub owner_published: bool,
    pub deleting: bool,
}

/// Picks the single group for a type-7 vehicle.
pub fn attribute(m: Membership, retired: Match<'_>) -> Owner {
    if m.mirror {
        Owner::Mirror
    } else if m.dormant {
        Owner::Dormant
    } else if m.evict_queue {
        Owner::EvictQueue
    } else if m.shared {
        Owner::Shared
    } else if m.hands_off {
        Owner::HandsOff
    } else if m.owner_published {
        Owner::OwnerPublished
    } else if m.deleting {
        Owner::Deleting
    } else {
        match retired {
            Match::Exact(_) => Owner::Retired,
            Match::NoData => Owner::NoData,
            Match::None => Owner::Unknown,
        }
    }
}

/// One census pass.
#[derive(Debug, Clone, Default)]
pub struct Census {
    pub at_ms: f64,
    pub vehicles: u32,
    /// Per population type `0..=MAX_POP_TYPE`.
    pub by_pop: [u32; MAX_POP_TYPE + 1],
    pub pop_other: u32,
    pub deleting: u32,
    /// Type-7 split into disjoint groups.
    pub owners: [u32; OWNERS],
    /// Type-7 vehicles we retired, by the outcome of their last ledger event.
    pub retired_by_outcome: [u32; OUTCOMES],
    pub retired_age_max_ms: f64,
    /// `(handle low word, entity number)` of a few unknown type-7 vehicles.
    pub unknown_samples: Vec<(u64, Option<u32>)>,
    /// The title's script-vehicle ceiling counter read in the same tick. Whether it equals
    /// the type-7 count is a hypothesis this census tests (see `coverage_gap`), not a fact.
    pub counter: Option<u32>,
}

impl Census {
    pub fn begin(at_ms: f64, counter: Option<u32>) -> Self {
        Self {
            at_ms,
            counter,
            ..Self::default()
        }
    }

    /// Adds one live vehicle.
    pub fn add(
        &mut self,
        pop: u32,
        handle: Entity,
        number: Option<u32>,
        m: Membership,
        ledger: &RetireLedger,
    ) {
        self.vehicles += 1;
        match usize::try_from(pop).ok().filter(|&p| p <= MAX_POP_TYPE) {
            Some(p) => self.by_pop[p] += 1,
            None => self.pop_other += 1,
        }
        if m.deleting {
            self.deleting += 1;
        }
        if pop != SCRIPT_POP_TYPE {
            return;
        }
        let ev = ledger.last_for(handle, number);
        let owner = attribute(m, ev);
        self.owners[owner as usize] += 1;
        match owner {
            Owner::Retired => {
                if let Match::Exact(ev) = ev {
                    self.retired_by_outcome[ev.outcome as usize] += 1;
                    self.retired_age_max_ms = self.retired_age_max_ms.max(self.at_ms - ev.at_ms);
                }
            }
            Owner::Unknown if self.unknown_samples.len() < UNKNOWN_SAMPLES => {
                self.unknown_samples.push((handle[0], number));
            }
            _ => {}
        }
    }

    pub fn type7(&self) -> u32 {
        self.by_pop[SCRIPT_POP_TYPE as usize]
    }

    /// Census type-7 count minus the title's counter (`None` when the counter was unreadable).
    /// A non-zero value means the two do not measure the same population: report, never "fix".
    pub fn coverage_gap(&self) -> Option<i64> {
        self.counter.map(|c| i64::from(self.type7()) - i64::from(c))
    }

    /// One log line (no addresses).
    pub fn line(&self, ledger: &RetireLedger) -> String {
        let mut s = format!(
            "sync_s0 census t={:.1} vehs={} counter={} type7={} gap={} deleting={} pop=[",
            self.at_ms / 1000.0,
            self.vehicles,
            self.counter
                .map_or_else(|| "-".to_owned(), |c| c.to_string()),
            self.type7(),
            self.coverage_gap()
                .map_or_else(|| "-".to_owned(), |g| g.to_string()),
            self.deleting,
        );
        for (i, n) in self.by_pop.iter().enumerate() {
            if *n > 0 {
                s.push_str(&format!("p{i}={n} "));
            }
        }
        if self.pop_other > 0 {
            s.push_str(&format!("other={} ", self.pop_other));
        }
        s.push_str("] type7_by_owner=[");
        for o in Owner::ALL {
            let n = self.owners[o as usize];
            if n > 0 {
                s.push_str(&format!("{}={n} ", o.tag()));
            }
        }
        s.push(']');
        if self.owners[Owner::Retired as usize] > 0 {
            s.push_str(" retired_last=[");
            for o in RetireOutcome::ALL {
                let n = self.retired_by_outcome[o as usize];
                if n > 0 {
                    s.push_str(&format!("{}={n} ", o.tag()));
                }
            }
            s.push_str(&format!(
                "] retired_age_max={:.1}s",
                self.retired_age_max_ms / 1000.0
            ));
        }
        if !self.unknown_samples.is_empty() {
            s.push_str(" unknown_ids=[");
            for (h, n) in &self.unknown_samples {
                match n {
                    Some(n) => s.push_str(&format!("{:#x}/{n} ", h & 0xffff_ffff)),
                    None => s.push_str(&format!("{:#x}/- ", h & 0xffff_ffff)),
                }
            }
            s.push(']');
        }
        s.push_str(&format!(
            " ledger={} overwritten={}",
            ledger.len(),
            ledger.overwritten
        ));
        s
    }
}

/// Cumulative chain counters as one log line.
pub fn chain_line(at_ms: f64, c: &ChainCounters) -> String {
    let mut s = format!("sync_s0 chain t={:.1} path=[", at_ms / 1000.0);
    for p in [
        RetirePath::Despawn,
        RetirePath::Rotation,
        RetirePath::Promoted,
        RetirePath::AdoptOwner,
        RetirePath::ReleaseSolo,
        RetirePath::Evict,
        RetirePath::Other,
    ] {
        let n = c.by_path[p as usize];
        if n > 0 {
            s.push_str(&format!("{}={n} ", p.tag()));
        }
    }
    s.push_str("] outcome=[");
    for o in RetireOutcome::ALL {
        let n = c.by_outcome[o as usize];
        if n > 0 {
            s.push_str(&format!("{}={n} ", o.tag()));
        }
    }
    s.push(']');
    s
}

/// Census pacing.
#[derive(Debug, Default)]
pub struct CensusClock {
    last_ms: Option<f64>,
}

impl CensusClock {
    pub fn due(&mut self, now_ms: f64) -> bool {
        match self.last_ms {
            Some(t) if now_ms - t < CENSUS_EVERY_MS && now_ms >= t => false,
            _ => {
                self.last_ms = Some(now_ms);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u64) -> Entity {
        [n, 0]
    }

    fn ev(handle: Entity, number: Option<u32>, outcome: RetireOutcome, at_ms: f64) -> RetireEvent {
        RetireEvent {
            handle,
            number,
            net_id: 1,
            generation: 1,
            confirmed_ms: None,
            path: RetirePath::Despawn,
            outcome,
            at_ms,
        }
    }

    #[test]
    fn ledger_is_bounded_and_counts_overwrites() {
        let mut l = RetireLedger::default();
        for i in 0..(LEDGER_CAP as u64 + 10) {
            l.record(ev(h(i), Some(1), RetireOutcome::Parked, 0.0));
        }
        assert_eq!(l.len(), LEDGER_CAP);
        assert_eq!(l.overwritten, 10);
        assert_eq!(
            l.counters.by_outcome[RetireOutcome::Parked as usize],
            LEDGER_CAP as u64 + 10
        );
        assert_eq!(l.last_for(h(0), Some(1)), Match::None, "oldest overwritten");
    }

    #[test]
    fn identity_needs_full_handle_and_number() {
        let mut l = RetireLedger::default();
        l.record(ev([0x42, 7], Some(100), RetireOutcome::DestroyQueued, 0.0));
        assert!(matches!(l.last_for([0x42, 7], Some(100)), Match::Exact(_)));
        assert_eq!(
            l.last_for([0x42, 8], Some(100)),
            Match::None,
            "second word differs"
        );
        assert_eq!(
            l.last_for([0x42, 7], Some(101)),
            Match::None,
            "recycled handle, other vehicle"
        );
    }

    #[test]
    fn missing_number_is_no_data_never_a_match() {
        let mut l = RetireLedger::default();
        l.record(ev(h(5), None, RetireOutcome::Parked, 0.0));
        assert_eq!(l.last_for(h(5), Some(3)), Match::NoData);
        l.record(ev(h(6), Some(3), RetireOutcome::Parked, 0.0));
        assert_eq!(l.last_for(h(6), None), Match::NoData);
        assert_eq!(l.last_for(h(9), None), Match::None);
    }

    #[test]
    fn reuse_then_missing_number_prefers_exact_older_match() {
        let mut l = RetireLedger::default();
        l.record(ev(h(1), Some(10), RetireOutcome::DestroyQueued, 1.0));
        l.record(ev(h(1), None, RetireOutcome::Parked, 2.0));
        l.record(ev(h(1), Some(11), RetireOutcome::KeptInPlace, 3.0));
        match l.last_for(h(1), Some(10)) {
            Match::Exact(e) => assert_eq!(e.outcome, RetireOutcome::DestroyQueued),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            l.last_for(h(1), Some(12)),
            Match::NoData,
            "only the number-less event could be it"
        );
    }

    #[test]
    fn latest_exact_event_wins() {
        let mut l = RetireLedger::default();
        l.record(ev(h(7), Some(9), RetireOutcome::Parked, 1.0));
        l.record(ev(h(7), Some(9), RetireOutcome::DropClaimDup, 2.0));
        match l.last_for(h(7), Some(9)) {
            Match::Exact(e) => assert_eq!(e.outcome, RetireOutcome::DropClaimDup),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn attribution_is_disjoint_and_ordered() {
        let all = Membership {
            mirror: true,
            dormant: true,
            evict_queue: true,
            shared: true,
            hands_off: true,
            owner_published: true,
            deleting: true,
        };
        assert_eq!(attribute(all, Match::None), Owner::Mirror);
        let m = Membership {
            deleting: true,
            ..Membership::default()
        };
        assert_eq!(attribute(m, Match::None), Owner::Deleting);
        let e = ev(h(1), Some(1), RetireOutcome::Parked, 0.0);
        assert_eq!(
            attribute(Membership::default(), Match::Exact(&e)),
            Owner::Retired
        );
        assert_eq!(
            attribute(Membership::default(), Match::NoData),
            Owner::NoData
        );
        assert_eq!(
            attribute(Membership::default(), Match::None),
            Owner::Unknown
        );
    }

    #[test]
    fn census_groups_only_type7_and_sums_match() {
        let mut l = RetireLedger::default();
        l.record(ev(h(10), Some(1), RetireOutcome::ReleaseRequested, 500.0));
        l.record(ev(h(20), None, RetireOutcome::Parked, 600.0));
        let mut c = Census::begin(2_000.0, Some(5));
        c.add(
            7,
            h(1),
            Some(1),
            Membership {
                mirror: true,
                ..Membership::default()
            },
            &l,
        );
        c.add(7, h(10), Some(1), Membership::default(), &l);
        c.add(7, h(11), Some(5), Membership::default(), &l);
        c.add(
            7,
            h(12),
            Some(6),
            Membership {
                deleting: true,
                ..Membership::default()
            },
            &l,
        );
        c.add(7, h(20), Some(9), Membership::default(), &l);
        c.add(8, h(13), Some(7), Membership::default(), &l);
        c.add(42, h(14), Some(8), Membership::default(), &l);
        assert_eq!(c.vehicles, 7);
        assert_eq!(c.type7(), 5);
        assert_eq!(c.by_pop[8], 1);
        assert_eq!(
            c.owners.iter().sum::<u32>(),
            c.type7(),
            "every type-7 vehicle in exactly one group"
        );
        assert_eq!(c.owners[Owner::Retired as usize], 1);
        assert_eq!(c.owners[Owner::NoData as usize], 1);
        assert_eq!(
            c.retired_by_outcome[RetireOutcome::ReleaseRequested as usize],
            1
        );
        assert_eq!(c.owners[Owner::Unknown as usize], 1);
        assert_eq!(c.owners[Owner::Deleting as usize], 1);
        assert_eq!(c.pop_other, 1);
        assert_eq!(c.coverage_gap(), Some(0));
        assert!((c.retired_age_max_ms - 1_500.0).abs() < 1e-6);
        let line = c.line(&l);
        assert!(
            line.contains("type7=5") && line.contains("p8=1") && line.contains("no_data=1"),
            "{line}"
        );
        assert!(
            line.contains("retired=1") && line.contains("release_req=1"),
            "{line}"
        );
        assert!(line.contains("unknown_ids=[0xb/5 ]"), "{line}");
    }

    #[test]
    fn gap_reports_mismatch_without_correcting() {
        let c = Census::begin(0.0, Some(79));
        assert_eq!(c.coverage_gap(), Some(-79));
        assert_eq!(Census::begin(0.0, None).coverage_gap(), None);
    }

    #[test]
    fn clock_paces_at_one_hz() {
        let mut k = CensusClock::default();
        assert!(k.due(0.0));
        assert!(!k.due(500.0));
        assert!(k.due(1_000.0));
        assert!(k.due(100.0), "clock reset (time went backwards) re-arms");
    }

    #[test]
    fn chain_line_lists_nonzero_only() {
        let mut l = RetireLedger::default();
        l.record(RetireEvent {
            handle: h(1),
            number: Some(1),
            net_id: 1,
            generation: 1,
            confirmed_ms: None,
            path: RetirePath::Rotation,
            outcome: RetireOutcome::QueuedDestroy,
            at_ms: 0.0,
        });
        let s = chain_line(3_000.0, &l.counters);
        assert_eq!(
            s,
            "sync_s0 chain t=3.0 path=[rotation=1 ] outcome=[queued=1 ]"
        );
    }

    #[test]
    fn confirm_absent_counts_gone_vehicles_once_and_reports_pending() {
        let mut l = RetireLedger::default();
        l.record(ev(h(1), Some(10), RetireOutcome::DestroyQueued, 1_000.0));
        l.record(ev(h(2), Some(20), RetireOutcome::ReleaseRequested, 1_500.0));
        l.record(ev(h(3), Some(30), RetireOutcome::Parked, 1_500.0));
        l.record(ev(h(4), None, RetireOutcome::DestroyQueued, 1_500.0));
        let present: std::collections::HashSet<(Entity, u32)> = [(h(2), 20), (h(3), 30)].into_iter().collect();
        let st = l.confirm_absent(&present, 3_000.0);
        assert_eq!((st.confirmed_now, st.confirmed_total, st.pending), (1, 1, 1));
        assert!((st.latency_max_ms - 2_000.0).abs() < 1e-9);
        assert!((st.pending_age_max_ms - 1_500.0).abs() < 1e-9);
        let again = l.confirm_absent(&present, 4_000.0);
        assert_eq!((again.confirmed_now, again.confirmed_total), (0, 1), "confirmed once");
        // A recycled handle with a new number in the pool does not hide the old vehicle's removal.
        l.record(ev(h(5), Some(50), RetireOutcome::DestroyQueued, 4_000.0));
        let recycled: std::collections::HashSet<(Entity, u32)> = [(h(2), 20), (h(3), 30), (h(5), 51)].into_iter().collect();
        assert_eq!(l.confirm_absent(&recycled, 5_000.0).confirmed_now, 1);
    }
}
