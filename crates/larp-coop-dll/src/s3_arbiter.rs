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

/// Last order family per ped handle (filled where orders are issued, only while observing).
static ORDER_LOG: Mutex<Option<HashMap<Entity, (Order, f64)>>> = Mutex::new(None);
const ORDERS_CAP: usize = 4096;

/// Records that our code gave `ped` an order of family `o` (no-op unless observation is on).
pub fn note_order(ped: Entity, o: Order, now_ms: f64) {
    if !crate::s3_occupants::is_on() {
        return;
    }
    if let Ok(mut g) = ORDER_LOG.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= ORDERS_CAP && !m.contains_key(&ped) {
            m.clear();
        }
        m.insert(ped, (o, now_ms));
    }
}

/// Latest recorded order for `ped`.
pub fn last_order(ped: Entity) -> Option<(Order, f64)> {
    ORDER_LOG.lock().ok().and_then(|g| g.as_ref().and_then(|m| m.get(&ped).copied()))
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
}

pub const INTENTS: usize = 6;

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
}

pub fn intent(f: IntentFacts) -> Intent {
    if f.dead {
        Intent::Dead
    } else if !f.human {
        Intent::Animal
    } else if f.wants_vehicle {
        if f.parent_here { Intent::Seat } else { Intent::HoldForParent }
    } else if f.speed_mps > 0.4 {
        Intent::Move
    } else {
        Intent::Idle
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Life {
    appeared_ms: f64,
    first_order_ms: Option<f64>,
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

    /// One ped this snapshot. `key` = (net id, generation); `last_order` = the latest order
    /// family our code gave it and when (`None` = never).
    pub fn observe(&mut self, key: (u16, u16), f: IntentFacts, seated: bool, last_order: Option<(Order, f64)>, now: f64) {
        let life = self.lives.entry(key).or_insert(Life {
            appeared_ms: now,
            first_order_ms: None,
            seat_wanted_ms: None,
            seated_ms: None,
            last_intent: None,
        });
        if life.first_order_ms.is_none()
            && let Some((_, at)) = last_order
        {
            let at = at.max(life.appeared_ms);
            life.first_order_ms = Some(at);
            push_bounded(&mut self.to_first_order, at - life.appeared_ms);
        }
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
            "sync_s3 life t={:.1} first_order_ms(med={} p95={} n={}) seat_ms(med={} p95={} n={}) no_order>{:.0}s={} waiting_seat={} transitions={} agree={} disagree=[",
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
            self.agree,
        );
        let intents = [Intent::Dead, Intent::Seat, Intent::HoldForParent, Intent::Move, Intent::Idle, Intent::Animal];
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
        IntentFacts { human: true, dead: false, wants_vehicle: wants, parent_here: here, speed_mps: speed }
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
    fn distinguishes_no_order_from_waiting_seat() {
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((1, 1), facts(false, false, 0.0), false, None, 0.0);
        t.observe((2, 1), facts(true, true, 0.0), false, Some((Order::StandStill, 0.0)), 0.0);
        t.end(&[(1, 1), (2, 1)]);
        t.begin();
        t.observe((1, 1), facts(false, false, 0.0), false, None, 3_000.0);
        t.observe((2, 1), facts(true, true, 0.0), false, Some((Order::StandStill, 500.0)), 3_000.0);
        t.end(&[(1, 1), (2, 1)]);
        assert_eq!(t.no_order, 1, "ped 1 never got an order");
        assert_eq!(t.waiting_seat, 1, "ped 2 has an order and waits for its seat");
        assert_eq!(t.to_first_order, vec![0.0]);
        t.begin();
        t.observe((2, 1), facts(true, true, 0.0), true, Some((Order::Seat, 3_500.0)), 4_000.0);
        t.end(&[(2, 1)]);
        assert_eq!(t.to_seat, vec![4_000.0]);
        assert!(t.line(4_000.0).contains("seat_ms(med=4000"));
    }

    #[test]
    fn hold_for_parent_is_always_a_disagreement_today() {
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((3, 1), facts(true, false, 0.0), false, Some((Order::StandStill, 0.0)), 0.0);
        t.observe((4, 1), facts(true, false, 0.0), false, None, 0.0);
        assert_eq!(t.disagree[Intent::HoldForParent as usize][Order::StandStill as usize], 1);
        assert_eq!(t.disagree[Intent::HoldForParent as usize][ORDERS], 1);
        let line = t.line(0.0);
        assert!(line.contains("hold_parent/stand=1") && line.contains("hold_parent/none=1"), "{line}");
    }

    #[test]
    fn generation_change_is_a_new_life_and_transitions_count() {
        let mut t = LifeTracker::default();
        t.begin();
        t.observe((5, 1), facts(false, false, 2.0), false, Some((Order::Locomotion, 0.0)), 0.0);
        t.observe((5, 1), facts(true, true, 0.0), false, Some((Order::Locomotion, 0.0)), 1_000.0);
        assert_eq!(t.transitions, 1);
        t.end(&[(5, 2)]);
        t.begin();
        t.observe((5, 2), facts(false, false, 0.0), false, None, 2_000.0);
        assert_eq!(t.no_order, 0, "the new life has just appeared");
    }
}
