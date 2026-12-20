//! Sync v3 / S3: strictly observational accounting of mirrored peds and vehicle occupants.
//!
//! Snapshot (once per second, with the S0 census): every materialized mirror ped is put in
//! exactly one [`PedState`]. Occupants that should be seated but are not get a wait age, so a
//! log shows how long a person stood unseated (a candidate moment for wrong poses).
//! Cumulative seat-attempt outcomes come from [`SeatOutcome`] counters (atomics, only touched
//! when observation is on). Nothing here calls the title.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Unseated occupants waiting longer than this (ms) are counted as stuck.
pub const STUCK_WAIT_MS: f64 = 5_000.0;

/// Disjoint state of one materialized mirror ped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PedState {
    /// The owner shows it on foot and it is not seated here.
    OnFoot = 0,
    /// The owner shows it in a vehicle and it is confirmed seated here.
    SeatedOk = 1,
    /// The owner shows it in a vehicle that does not exist here (not materialized / not shared).
    ParentAbsent = 2,
    /// The parent vehicle exists here but the seat is not confirmed.
    Unseated = 3,
    /// Seated here while the owner shows it on foot (exit pending).
    SeatedStale = 4,
    /// Dead on the owner's side.
    Dead = 5,
    /// Animal (never seated).
    Animal = 6,
}

pub const STATES: usize = 7;

impl PedState {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::OnFoot => "on_foot",
            Self::SeatedOk => "seated",
            Self::ParentAbsent => "parent_absent",
            Self::Unseated => "unseated",
            Self::SeatedStale => "seated_stale",
            Self::Dead => "dead",
            Self::Animal => "animal",
        }
    }
    const ALL: [Self; STATES] =
        [Self::OnFoot, Self::SeatedOk, Self::ParentAbsent, Self::Unseated, Self::SeatedStale, Self::Dead, Self::Animal];
}

/// Inputs for one ped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PedFacts {
    pub human: bool,
    pub dead: bool,
    /// The owner's slot names a vehicle.
    pub wants_vehicle: bool,
    /// That vehicle exists here (mirror materialized or shared).
    pub parent_here: bool,
    /// Our seat bookkeeping says seated.
    pub seated: bool,
}

pub fn classify(f: PedFacts) -> PedState {
    if !f.human {
        PedState::Animal
    } else if f.dead {
        PedState::Dead
    } else if f.wants_vehicle {
        if !f.parent_here {
            PedState::ParentAbsent
        } else if f.seated {
            PedState::SeatedOk
        } else {
            PedState::Unseated
        }
    } else if f.seated {
        PedState::SeatedStale
    } else {
        PedState::OnFoot
    }
}

/// Result of one seat attempt (`try_seat_mirror`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SeatOutcome {
    AlreadySeated = 0,
    /// The seat holds another ped.
    Busy = 1,
    /// Retry not due yet (or the seat query returned nothing).
    NotDue = 2,
    /// Put-into-seat issued and confirmed.
    Placed = 3,
    /// Put-into-seat issued, not confirmed.
    PlaceFailed = 4,
}

pub const OUTCOMES: usize = 5;

impl SeatOutcome {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::AlreadySeated => "already",
            Self::Busy => "busy",
            Self::NotDue => "not_due",
            Self::Placed => "placed",
            Self::PlaceFailed => "place_failed",
        }
    }
    const ALL: [Self; OUTCOMES] = [Self::AlreadySeated, Self::Busy, Self::NotDue, Self::Placed, Self::PlaceFailed];
}

static ON: AtomicBool = AtomicBool::new(false);

/// Serializes unit tests that flip the global observation switch.
#[cfg(test)]
pub static TEST_SWITCH: std::sync::Mutex<()> = std::sync::Mutex::new(());
static SEAT: [AtomicU64; OUTCOMES] = [const { AtomicU64::new(0) }; OUTCOMES];
/// Stand-still orders given to an occupant whose seat was not confirmed.
static STAND_STILL_UNSEATED: AtomicU64 = AtomicU64::new(0);

pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn note_seat(o: SeatOutcome) {
    if ON.load(Ordering::Relaxed) {
        SEAT[o as usize].fetch_add(1, Ordering::Relaxed);
    }
}

pub fn note_stand_still_unseated() {
    if ON.load(Ordering::Relaxed) {
        STAND_STILL_UNSEATED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Snapshot tally with per-ped wait tracking across snapshots.
#[derive(Debug, Default)]
pub struct OccupantTally {
    pub states: [u32; STATES],
    pub waiting_max_ms: f64,
    pub stuck: u32,
    wait_since: HashMap<u16, f64>,
    seen: Vec<u16>,
}

impl OccupantTally {
    pub fn begin(&mut self) {
        self.states = [0; STATES];
        self.waiting_max_ms = 0.0;
        self.stuck = 0;
        self.seen.clear();
    }

    pub fn add(&mut self, net_id: u16, f: PedFacts, now_ms: f64) {
        let s = classify(f);
        self.states[s as usize] += 1;
        if matches!(s, PedState::Unseated | PedState::ParentAbsent) {
            let since = *self.wait_since.entry(net_id).or_insert(now_ms);
            let age = (now_ms - since).max(0.0);
            self.waiting_max_ms = self.waiting_max_ms.max(age);
            if age >= STUCK_WAIT_MS {
                self.stuck += 1;
            }
            self.seen.push(net_id);
        }
    }

    /// Forgets waits of peds that were not waiting in this snapshot.
    pub fn end(&mut self) {
        let seen = &self.seen;
        self.wait_since.retain(|id, _| seen.contains(id));
    }

    pub fn line(&self, at_ms: f64) -> String {
        let mut s = format!("sync_s3 peds t={:.1} states=[", at_ms / 1000.0);
        for st in PedState::ALL {
            let n = self.states[st as usize];
            if n > 0 {
                s.push_str(&format!("{}={n} ", st.tag()));
            }
        }
        s.push_str(&format!("] wait_max={:.1}s stuck>{:.0}s={} seat=[", self.waiting_max_ms / 1000.0, STUCK_WAIT_MS / 1000.0, self.stuck));
        for o in SeatOutcome::ALL {
            let n = SEAT[o as usize].load(Ordering::Relaxed);
            if n > 0 {
                s.push_str(&format!("{}={n} ", o.tag()));
            }
        }
        s.push_str(&format!("] stand_still_unseated={}", STAND_STILL_UNSEATED.load(Ordering::Relaxed)));
        s
    }
}

/// Index of the owner's ped slots by net id, built from the **current** snapshot.
pub fn index_ped_slots(slots: &[coop_ipc::PopPedSlot]) -> HashMap<u16, usize> {
    slots.iter().enumerate().filter(|(_, s)| s.active != 0 && s.net_id != 0).map(|(i, s)| (s.net_id, i)).collect()
}

/// The slot of a mirror ped in the current snapshot, only if its generation still matches
/// (a zero generation on either side cannot be checked and is accepted).
pub fn current_slot<'a>(
    slots: &'a [coop_ipc::PopPedSlot],
    index: &HashMap<u16, usize>,
    net_id: u16,
    entity_gen: u16,
) -> Option<&'a coop_ipc::PopPedSlot> {
    index
        .get(&net_id)
        .and_then(|&i| slots.get(i))
        .filter(|s| s.net_id == net_id && (entity_gen == 0 || s.entity_gen == 0 || s.entity_gen == entity_gen))
}

/// Non-shared parent vehicles expected by the given materialized mirror peds `(net id, generation)`.
pub fn expected_parents(slots: &[coop_ipc::PopPedSlot], peds: &[(u16, u16)]) -> Vec<u32> {
    let index = index_ped_slots(slots);
    let mut out: Vec<u32> = peds
        .iter()
        .filter_map(|&(nid, generation)| current_slot(slots, &index, nid, generation))
        .filter(|s| s.veh_net_id != 0 && s.flags & coop_proto::pop_pflag::PARENT_SHARED_VEH == 0)
        .map(|s| s.veh_net_id)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(human: bool, dead: bool, wants: bool, here: bool, seated: bool) -> PedFacts {
        PedFacts { human, dead, wants_vehicle: wants, parent_here: here, seated }
    }

    #[test]
    fn classification_is_disjoint() {
        assert_eq!(classify(f(false, false, true, true, true)), PedState::Animal);
        assert_eq!(classify(f(true, true, true, true, true)), PedState::Dead);
        assert_eq!(classify(f(true, false, true, false, false)), PedState::ParentAbsent);
        assert_eq!(classify(f(true, false, true, true, true)), PedState::SeatedOk);
        assert_eq!(classify(f(true, false, true, true, false)), PedState::Unseated);
        assert_eq!(classify(f(true, false, false, false, true)), PedState::SeatedStale);
        assert_eq!(classify(f(true, false, false, false, false)), PedState::OnFoot);
    }

    #[test]
    fn wait_age_accumulates_and_resets() {
        let mut t = OccupantTally::default();
        t.begin();
        t.add(1, f(true, false, true, true, false), 1_000.0);
        t.end();
        t.begin();
        t.add(1, f(true, false, true, true, false), 7_000.0);
        t.end();
        assert_eq!(t.stuck, 1);
        assert!((t.waiting_max_ms - 6_000.0).abs() < 1e-6);
        t.begin();
        t.add(1, f(true, false, true, true, true), 8_000.0); // seated: wait forgotten
        t.end();
        t.begin();
        t.add(1, f(true, false, true, true, false), 9_000.0);
        t.end();
        assert_eq!(t.waiting_max_ms, 0.0, "a new wait starts from zero");
        assert_eq!(t.states.iter().sum::<u32>(), 1);
        assert!(t.line(9_000.0).contains("unseated=1"));
    }

    fn slot(net_id: u16, generation: u16, veh: u32) -> coop_ipc::PopPedSlot {
        coop_ipc::PopPedSlot { active: 1, net_id, entity_gen: generation, veh_net_id: veh, ..coop_ipc::PopPedSlot::default() }
    }

    #[test]
    fn current_snapshot_lookup_survives_reordering_and_checks_generation() {
        let a = [slot(10, 1, 500), slot(11, 1, 0), slot(12, 3, 501)];
        let b = [slot(12, 3, 501), slot(10, 1, 500), slot(11, 1, 0)]; // reordered
        let ia = index_ped_slots(&a);
        let ib = index_ped_slots(&b);
        assert_eq!(current_slot(&a, &ia, 12, 3).map(|s| s.veh_net_id), Some(501));
        assert_eq!(current_slot(&b, &ib, 12, 3).map(|s| s.veh_net_id), Some(501), "found after reorder");
        assert!(current_slot(&b, &ia, 12, 3).is_none_or(|s| s.net_id == 12), "a stale index never yields another ped");
        assert!(current_slot(&b, &ib, 12, 4).is_none(), "generation mismatch = reused id, not this ped");
        assert_eq!(expected_parents(&b, &[(10, 1), (12, 3), (11, 1)]), vec![500, 501]);
        assert_eq!(expected_parents(&b, &[(12, 9)]), Vec::<u32>::new());
    }

    #[test]
    fn counters_only_move_when_on() {
        let _g = TEST_SWITCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        set_on(false);
        let before = SEAT[SeatOutcome::Busy as usize].load(Ordering::Relaxed);
        note_seat(SeatOutcome::Busy);
        assert_eq!(SEAT[SeatOutcome::Busy as usize].load(Ordering::Relaxed), before);
        set_on(true);
        note_seat(SeatOutcome::Busy);
        assert_eq!(SEAT[SeatOutcome::Busy as usize].load(Ordering::Relaxed), before + 1);
        set_on(false);
    }
}
