//! Sync v3 / S3: observation-only intent/occupant arbiter and per-ped lifecycle timing.
//!
//! For every materialized mirror ped it records, without sending any order to the title:
//! - when it appeared, when the first order of ours reached it, and when its seat was confirmed;
//! - which single intent an arbiter would pick this second ([`Intent`]) and which order family
//!   our current code actually gave last ([`Order`]); disagreements are counted per pair.
//!
//! The aim is to tell a ped that never received an order (a candidate wrong pose) from one that
//! is waiting for its seat (an order was given, the seat is pending).

use std::collections::HashMap;
use std::sync::Mutex;

use crate::native::Entity;

/// Orders of one materialized life of a mirror ped, recorded when they are issued.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LifeOrders {
    pub appeared_ms: f64,
    pub first: Option<(Order, f64)>,
    pub last: Option<(Order, f64)>,
    pub count: u32,
    /// Same order family issued again within [`RESTART_MS`] of the previous one.
    pub restarts: u32,
}

/// Re-issuing the same order family this soon counts as a restart.
pub const RESTART_MS: f64 = 1_000.0;

/// Live lives per ped handle (only while observing). A life starts at materialization
/// ([`begin_life`]) and ends at release ([`end_life`]) or when the census no longer sees it.
static LIVES: Mutex<Option<HashMap<Entity, LifeOrders>>> = Mutex::new(None);
const LIVES_CAP: usize = 4096;

fn with_lives<R>(f: impl FnOnce(&mut HashMap<Entity, LifeOrders>) -> R) -> Option<R> {
    LIVES.lock().ok().map(|mut g| f(g.get_or_insert_with(HashMap::new)))
}

/// A mirror ped just materialized: a new life (replaces any older life of a reused handle).
pub fn begin_life(ped: Entity, now_ms: f64) {
    if !crate::s3_occupants::is_on() {
        return;
    }
    with_lives(|m| {
        if m.len() >= LIVES_CAP && !m.contains_key(&ped) {
            return;
        }
        m.insert(ped, LifeOrders { appeared_ms: now_ms, first: None, last: None, count: 0, restarts: 0 });
    });
}

/// The ped was released: its life ends.
pub fn end_life(ped: Entity) {
    with_lives(|m| m.remove(&ped));
}

/// Records an order to `ped`'s current life (ignored when it has no life being tracked).
pub fn note_order(ped: Entity, o: Order, now_ms: f64) {
    if !crate::s3_occupants::is_on() {
        return;
    }
    with_lives(|m| {
        if let Some(l) = m.get_mut(&ped) {
            if l.first.is_none() {
                l.first = Some((o, now_ms));
            }
            // Locomotion is a steering refresh re-issued about every 500 ms by design: it is
            // counted as an order, never as a restart of a one-shot order.
            if o != Order::Locomotion && l.last.is_some_and(|(prev, at)| prev == o && now_ms - at < RESTART_MS) {
                l.restarts = l.restarts.saturating_add(1);
            }
            l.last = Some((o, now_ms));
            l.count = l.count.saturating_add(1);
        }
    });
}

/// Current life of `ped`.
pub fn life(ped: Entity) -> Option<LifeOrders> {
    with_lives(|m| m.get(&ped).copied()).flatten()
}

/// Ends every life whose handle is not in `alive` (census-time cleanup).
pub fn retain_lives(alive: &[Entity]) {
    with_lives(|m| m.retain(|k, _| alive.contains(k)));
}

/// Without any order this long after appearing (ms), a ped counts as "no order".
pub const NO_ORDER_MS: f64 = 2_000.0;

/// Order family our code gave a ped (recorded where the order is issued).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Order {
    /// Stand-still (initial on-foot pose or while a seat is pending).
    StandStill = 0,
    /// Put into a seat.
    Seat = 1,
    /// The on-foot movement controller owns it.
    Locomotion = 2,
}

pub const ORDERS: usize = 3;

/// Intent the arbiter would choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Intent {
    /// Dead on the owner's side: no movement order.
    Dead = 0,
    /// Sit in a vehicle that exists here.
    Seat = 1,
    /// Its vehicle is absent here: hold (hidden) until it exists, never stand on the road.
    HoldForParent = 2,
    /// On foot and moving.
    Move = 3,
    /// On foot, still.
    Idle = 4,
    /// Animal: locomotion only.
    Animal = 5,
    /// Owner shows combat (or police in combat): the on-foot controller owns it.
    Combat = 6,
    /// Ragdoll / falling on the owner's side: physics owns it, no order should interrupt it.
    Fall = 7,
}

pub const INTENTS: usize = 8;

impl Order {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::StandStill => "stand",
            Self::Seat => "seat",
            Self::Locomotion => "loco",
        }
    }
}

impl Intent {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Dead => "dead",
            Self::Seat => "seat",
            Self::HoldForParent => "hold_parent",
            Self::Move => "move",
            Self::Idle => "idle",
            Self::Animal => "animal",
            Self::Combat => "combat",
            Self::Fall => "fall",
        }
    }

    /// Whether an observed order family is what this intent asks for.
    pub fn accepts(self, o: Option<Order>) -> bool {
        match self {
            Self::Dead => true,
            Self::Seat => matches!(o, Some(Order::Seat | Order::StandStill)),
            Self::HoldForParent => false,
            Self::Move | Self::Animal => matches!(o, Some(Order::Locomotion)),
            Self::Idle => matches!(o, Some(Order::Locomotion | Order::StandStill)),
            Self::Combat => matches!(o, Some(Order::Locomotion)),
            // Judged by `protected_violations` (an order while falling), not by the family.
            Self::Fall => true,
        }
    }
}

/// Inputs per ped for one decision.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IntentFacts {
    pub human: bool,
    pub dead: bool,
    pub wants_vehicle: bool,
    pub parent_here: bool,
    pub speed_mps: f32,
    pub combat: bool,
    pub ragdoll: bool,
}

pub fn intent(f: IntentFacts) -> Intent {
    if f.dead {
        Intent::Dead
    } else if f.ragdoll {
        Intent::Fall
    } else if !f.human {
        Intent::Animal
    } else if f.wants_vehicle {
        if f.parent_here { Intent::Seat } else { Intent::HoldForParent }
    } else if f.combat {
        Intent::Combat
    } else if f.speed_mps > 0.4 {
        Intent::Move
    } else {
        Intent::Idle
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Life {
    restarts_seen: u32,
    last_obs_ms: f64,
    appeared_ms: f64,
    first_order_recorded: bool,
    seat_wanted_ms: Option<f64>,
    seated_ms: Option<f64>,
    last_intent: Option<Intent>,
}

/// Lifecycle timing and intent/order comparison across 1 Hz snapshots.
#[derive(Debug, Default)]
pub struct LifeTracker {
    lives: HashMap<(u16, u16), Life>,
    /// Completed `appeared -> first order` times (ms), bounded.
    pub to_first_order: Vec<f64>,
    /// Completed `seat wanted -> seated` times (ms), bounded.
    pub to_seat: Vec<f64>,
    /// Intent transitions observed (cumulative).
    pub transitions: u64,
    /// Snapshot counts.
    pub no_order: u32,
    pub waiting_seat: u32,
    pub disagree: [[u32; ORDERS + 1]; INTENTS],
    pub agree: u32,
    /// Orders given less than 1 s before a snapshot where the owner shows the ped falling.
    pub protected_violations: u64,
    /// Same-family re-issues within `RESTART_MS` (cumulative over observed lives).
    pub restarts_total: u64,
    /// Observed ped time (ms) for rates.
    pub observed_ms: f64,
}

const KEEP: usize = 4096;

fn push_bounded(v: &mut Vec<f64>, x: f64) {
    if v.len() >= KEEP {
        v.remove(0);
    }
    v.push(x);
}

fn median(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    Some(s[s.len() / 2])
}

fn p95(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    Some(s[((s.len() - 1) as f64 * 0.95).round() as usize])
}

impl LifeTracker {
    pub fn begin(&mut self) {
        self.no_order = 0;
        self.waiting_seat = 0;
        self.disagree = [[0; ORDERS + 1]; INTENTS];
        self.agree = 0;
    }

    /// One ped this snapshot. `key` = (net id, generation); `orders` = its current life as
    /// recorded at emission time (`None` = no life tracked, e.g. adopted before observation).
    pub fn observe(&mut self, key: (u16, u16), f: IntentFacts, seated: bool, orders: Option<LifeOrders>, now: f64) {
        let appeared = orders.map_or(now, |o| o.appeared_ms);
        let life = self.lives.entry(key).or_insert(Life {
            restarts_seen: 0,
            last_obs_ms: now,
            appeared_ms: appeared,
            first_order_recorded: false,
            seat_wanted_ms: None,
            seated_ms: None,
            last_intent: None,
        });
        if let Some(o) = orders
            && o.appeared_ms > life.appeared_ms
        {
            // Same key, newer life (handle reused under the same id/generation): start over.
            *life = Life { restarts_seen: 0, last_obs_ms: now, appeared_ms: o.appeared_ms, first_order_recorded: false, seat_wanted_ms: None, seated_ms: None, last_intent: None };
        }
        if !life.first_order_recorded
            && let Some((_, at)) = orders.and_then(|o| o.first)
        {
            life.first_order_recorded = true;
            push_bounded(&mut self.to_first_order, (at - life.appeared_ms).max(0.0));
        }
        let last_order = orders.and_then(|o| o.last);
        if let Some(o) = orders {
            self.restarts_total += u64::from(o.restarts.saturating_sub(life.restarts_seen));
            life.restarts_seen = o.restarts;
        }
        self.observed_ms += (now - life.last_obs_ms).clamp(0.0, 5_000.0);
        life.last_obs_ms = now;
        let it = intent(f);
        if life.last_intent.is_some_and(|p| p != it) {
            self.transitions += 1;
        }
        life.last_intent = Some(it);
        if it == Intent::Seat {
            let since = *life.seat_wanted_ms.get_or_insert(now);
            if seated && life.seated_ms.is_none() {
                life.seated_ms = Some(now);
                push_bounded(&mut self.to_seat, now - since);
            } else if !seated {
                self.waiting_seat += 1;
            }
        } else {
            life.seat_wanted_ms = None;
            life.seated_ms = None;
        }
        if last_order.is_none() && now - life.appeared_ms >= NO_ORDER_MS && it != Intent::Dead {
            self.no_order += 1;
        }
        if it == Intent::Fall && last_order.is_some_and(|(_, at)| now - at < 1_000.0) {
            self.protected_violations += 1;
        }
        let order = last_order.map(|(o, _)| o);
        if it.accepts(order) {
            self.agree += 1;
        } else {
            self.disagree[it as usize][order.map_or(ORDERS, |o| o as usize)] += 1;
        }
    }

    /// Drops lives not observed in this snapshot (`alive` = keys seen).
    pub fn end(&mut self, alive: &[(u16, u16)]) {
        self.lives.retain(|k, _| alive.contains(k));
    }

    pub fn line(&self, at_ms: f64) -> String {
        let ms = |v: Option<f64>| v.map_or_else(|| "-".to_owned(), |x| format!("{:.0}", x));
        let mut s = format!(
            "sync_s3 life t={:.1} first_order_ms(med={} p95={} n={}) seat_ms(med={} p95={} n={}) no_order>{:.0}s={} waiting_seat={} transitions={} restarts/ped-min={:.1} fall_orders={} agree={} disagree=[",
            at_ms / 1000.0,
            ms(median(&self.to_first_order)),
            ms(p95(&self.to_first_order)),
            self.to_first_order.len(),
            ms(median(&self.to_seat)),
            ms(p95(&self.to_seat)),
            self.to_seat.len(),
            NO_ORDER_MS / 1000.0,
            self.no_order,
            self.waiting_seat,
            self.transitions,
            if self.observed_ms > 0.0 { self.restarts_total as f64 / (self.observed_ms / 60_000.0) } else { 0.0 },
            self.protected_violations,
            self.agree,
        );
        let intents = [Intent::Dead, Intent::Seat, Intent::HoldForParent, Intent::Move, Intent::Idle, Intent::Animal, Intent::Combat, Intent::Fall];
        let orders = [Some(Order::StandStill), Some(Order::Seat), Some(Order::Locomotion), None];
        for it in intents {
            for (oi, o) in orders.iter().enumerate() {
                let n = self.disagree[it as usize][oi];
                if n > 0 {
                    s.push_str(&format!("{}/{}={n} ", it.tag(), o.map_or("none", |o| o.tag())));
                }
            }
        }
        s.push(']');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(wants: bool, here: bool, speed: f32) -> IntentFacts {
        IntentFacts { human: true, dead: false, wants_vehicle: wants, parent_here: here, speed_mps: speed, combat: false, ragdoll: false }
    }

    fn lo(appeared: f64, first: Option<(Order, f64)>, last: Option<(Order, f64)>) -> Option<LifeOrders> {
        Some(LifeOrders { appeared_ms: appeared, first, last, count: u32::from(first.is_some()), restarts: 0 })
    }

    #[test]
    fn intent_picks_one_owner() {
        assert_eq!(intent(IntentFacts { dead: true, ..facts(true, true, 5.0) }), Intent::Dead);
        assert_eq!(intent(IntentFacts { human: false, ..facts(false, false, 3.0) }), Intent::Animal);
        assert_eq!(intent(facts(true, true, 0.0)), Intent::Seat);
        assert_eq!(intent(facts(true, false, 0.0)), Intent::HoldForParent);
        assert_eq!(intent(facts(false, false, 2.0)), Intent::Move);
        assert_eq!(intent(facts(false, false, 0.0)), Intent::Idle);
    }

    #[test]
    fn global_log_keeps_first_order_across_several_orders_and_resets_on_reuse() {
        let _g = crate::s3_occupants::TEST_SWITCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::s3_occupants::set_on(true);
        let ped = [0xdead_0001, 7];
        begin_life(ped, 1_000.0);
        note_order(ped, Order::StandStill, 1_050.0);
        note_order(ped, Order::Seat, 1_300.0);
        note_order(ped, Order::StandStill, 1_800.0);
        let l = life(ped).expect("life");
        assert_eq!(l.first, Some((Order::StandStill, 1_050.0)), "first order kept, not truncated");
        assert_eq!(l.last, Some((Order::StandStill, 1_800.0)));
        assert_eq!(l.count, 3);
        // Released, then the handle is reused by a new life: nothing carries over.
        end_life(ped);
        assert!(life(ped).is_none());
        note_order(ped, Order::Seat, 1_900.0);
        assert!(life(ped).is_none(), "orders without a life are ignored");
        begin_life(ped, 2_000.0);
        assert_eq!(life(ped).map(|l| (l.first, l.count)), Some((None, 0)));
        retain_lives(&[]);
        assert!(life(ped).is_none(), "census cleanup ends lives it no longer sees");
        crate::s3_occupants::set_on(false);
    }

    #[test]
    fn distinguishes_no_order_from_waiting_seat() {
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((1, 1), facts(false, false, 0.0), false, lo(0.0, None, None), 3_000.0);
        t.observe((2, 1), facts(true, true, 0.0), false, lo(0.0, Some((Order::StandStill, 40.0)), Some((Order::StandStill, 2_500.0))), 3_000.0);
        t.end(&[(1, 1), (2, 1)]);
        assert_eq!(t.no_order, 1, "ped 1 never got an order");
        assert_eq!(t.waiting_seat, 1, "ped 2 has an order and waits for its seat");
        assert_eq!(t.to_first_order, vec![40.0], "exact emission time, not the 1 Hz sample");
        t.begin();
        t.observe((2, 1), facts(true, true, 0.0), true, lo(0.0, Some((Order::StandStill, 40.0)), Some((Order::Seat, 3_500.0))), 4_000.0);
        t.end(&[(2, 1)]);
        assert_eq!(t.to_first_order.len(), 1, "first order counted once per life");
        assert_eq!(t.to_seat, vec![1_000.0]);
    }

    #[test]
    fn newer_life_under_same_key_starts_over() {
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((9, 1), facts(false, false, 0.0), false, lo(0.0, Some((Order::Locomotion, 100.0)), Some((Order::Locomotion, 100.0))), 1_000.0);
        t.observe((9, 1), facts(false, false, 0.0), false, lo(5_000.0, None, None), 8_000.0);
        assert_eq!(t.no_order, 1, "the new life has no order of its own");
        assert_eq!(t.to_first_order, vec![100.0]);
    }

    #[test]
    fn hold_for_parent_is_always_a_disagreement_today() {
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((3, 1), facts(true, false, 0.0), false, lo(0.0, Some((Order::StandStill, 0.0)), Some((Order::StandStill, 0.0))), 0.0);
        t.observe((4, 1), facts(true, false, 0.0), false, lo(0.0, None, None), 0.0);
        assert_eq!(t.disagree[Intent::HoldForParent as usize][Order::StandStill as usize], 1);
        assert_eq!(t.disagree[Intent::HoldForParent as usize][ORDERS], 1);
        let line = t.line(0.0);
        assert!(line.contains("hold_parent/stand=1") && line.contains("hold_parent/none=1"), "{line}");
    }

    #[test]
    fn generation_change_is_a_new_life_and_transitions_count() {
        let mut t = LifeTracker::default();
        t.begin();
        let o = lo(0.0, Some((Order::Locomotion, 0.0)), Some((Order::Locomotion, 0.0)));
        t.observe((5, 1), facts(false, false, 2.0), false, o, 0.0);
        t.observe((5, 1), facts(true, true, 0.0), false, o, 1_000.0);
        assert_eq!(t.transitions, 1);
        t.end(&[(5, 2)]);
        t.begin();
        t.observe((5, 2), facts(false, false, 0.0), false, lo(2_000.0, None, None), 2_000.0);
        assert_eq!(t.no_order, 0, "the new life has just appeared");
    }

    #[test]
    fn combat_and_fall_intents_and_protected_orders() {
        assert_eq!(intent(IntentFacts { combat: true, ..facts(false, false, 3.0) }), Intent::Combat);
        assert_eq!(intent(IntentFacts { ragdoll: true, combat: true, ..facts(true, true, 0.0) }), Intent::Fall);
        assert_eq!(intent(IntentFacts { human: false, ragdoll: true, ..facts(false, false, 0.0) }), Intent::Fall);
        let mut t = LifeTracker::default();
        t.begin();
        let falling = IntentFacts { ragdoll: true, ..facts(false, false, 0.0) };
        t.observe((1, 1), falling, false, lo(0.0, Some((Order::Locomotion, 100.0)), Some((Order::Locomotion, 2_500.0))), 3_000.0);
        t.observe((2, 1), falling, false, lo(0.0, Some((Order::Locomotion, 100.0)), Some((Order::Locomotion, 100.0))), 3_000.0);
        assert_eq!(t.protected_violations, 1, "only the order 0.5 s before the fall snapshot counts");
        assert!(t.line(3_000.0).contains("fall_orders=1"));
    }

    #[test]
    fn locomotion_refresh_is_not_a_restart() {
        // The captured combined run reported 688.5 restarts per ped-minute: locomotion was noted
        // every frame and every note within 1 s counted as a restart.
        let _g = crate::s3_occupants::TEST_SWITCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::s3_occupants::set_on(true);
        let ped = [0xbeef_4242, 3];
        begin_life(ped, 0.0);
        for k in 0..60 {
            note_order(ped, Order::Locomotion, f64::from(k) * 500.0);
        }
        let l = life(ped).expect("life");
        assert_eq!((l.count, l.restarts), (60, 0));
        end_life(ped);
    }

    #[test]
    fn restarts_count_same_family_reissues_within_a_second() {
        let _g = crate::s3_occupants::TEST_SWITCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::s3_occupants::set_on(true);
        let ped = [0xbeef_0002, 9];
        begin_life(ped, 0.0);
        for k in 0..6 {
            note_order(ped, Order::StandStill, f64::from(k) * 500.0); // every 500 ms: 5 restarts
        }
        note_order(ped, Order::Seat, 3_100.0);
        note_order(ped, Order::StandStill, 5_000.0); // 1.9 s later, other family before: no restart
        let l = life(ped).expect("life");
        assert_eq!(l.restarts, 5);
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((3, 1), facts(true, true, 0.0), false, Some(l), 5_000.0);
        t.observe((3, 1), facts(true, true, 0.0), false, Some(l), 6_000.0);
        assert_eq!(t.restarts_total, 5, "counted once, not per snapshot");
        end_life(ped);
        crate::s3_occupants::set_on(false);
    }
}
