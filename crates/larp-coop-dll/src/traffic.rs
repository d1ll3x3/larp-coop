//! The street traffic around the host shown to the guests (budgeted), and
//! the guests' empty streets, as pure logic.
//!
//! **Host** ([`HostTraffic`]): every [`TRAFFIC_EVERY_MS`] (5 Hz) while
//! partners are in the session and the switch is on, the road vehicles (on
//! wheels: never a boat or an aircraft, which cannot be asked for safely
//! wherever a guest stands) of the world's vehicle pool within
//! [`TRAFFIC_RANGE_M`] of the host, never a player's own (the local player's,
//! a stand-in's, or one a player sits in):
//! the nearest [`MAX_TRAFFIC`], moving ones first ([`MOVING_BONUS_M`]), each
//! under a number of its own that stays the same while it lives.
//!
//! **Guest** ([`TrafficPlanner`]): within 120 m of the host (until 140 m),
//! its own traffic is thinned only once mirrored vehicles are actually there
//! (the three vehicle density multipliers, [`vehicle_density_for`]; its
//! people are the people mirror's) and the host's traffic is kept as local
//! vehicles: one asked for at a time and at most one per [`SPAWN_EVERY_MS`],
//! never a model that failed twice this session, glided
//! where the host's are by the vehicle steering of its kind, removed when
//! the host no longer lists them. A traffic vehicle the local player gets
//! into is let go of at once ([`TrafficPlanner::release`]): it is the
//! player's own vehicle from then on (never asked for again while the host
//! still lists it). Mirrored traffic carries no driver person (the budget):
//! the host's driver drives it, its copy here follows.
//!
//! People in the street are shared by the people mirror: after up to 12 in a
//! fight or a mission, the nearest passers-by within 45 m fill it up to 16
//! (`crate::mirror`), made at most one per 200 ms on a guest.

use coop_ipc::{MAX_TRAFFIC, TrafficSnapshot, traffic_flag};

use crate::native::Entity;
use crate::vehicle::VehicleKind;
use crate::walk::{Vec3, far};

/// The host looks at the traffic around this often (ms).
pub const TRAFFIC_EVERY_MS: f64 = 200.0;
/// ... within this distance of the host (m).
pub const TRAFFIC_RANGE_M: f32 = 120.0;
/// A vehicle already shared stays in scope this much farther (m) to prevent boundary thrashing.
pub const TRAFFIC_STICKY_EXTRA_M: f32 = 15.0;
/// A moving vehicle ranks as if this much nearer (m): the street, not the car park.
pub const MOVING_BONUS_M: f32 = 10.0;
/// Moving: faster than this (m/s).
pub const MOVING_MS: f32 = 1.0;
/// A number is kept for a vehicle not seen for this long (ms).
pub const ID_KEEP_MS: f64 = 10_000.0;
/// A guest asks for at most one traffic vehicle this often (ms).
pub const SPAWN_EVERY_MS: f64 = 300.0;
/// A traffic model that failed this many times is given up on for the session.
pub const BAD_AFTER_FAILURES: u8 = 2;

/// How much of its own traffic a guest keeps with `live` mirrored vehicles
/// actually there: all (`None`, untouched) with none yet; a quarter with one
/// to three; none from four on.
pub fn vehicle_density_for(live: usize) -> Option<f32> {
    match live {
        0 => None,
        1..=3 => Some(0.25),
        _ => Some(0.0),
    }
}
/// A guest empties its streets within this distance of the host (m) ...
pub const SUPPRESS_START_M: f32 = 135.0;
/// ... until it is farther than this.
pub const SUPPRESS_STOP_M: f32 = 155.0;

/// One vehicle of the host's world as the pool walk read it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeenVehicle {
    /// Pool slot and model: who this is while it lives.
    pub key: (u16, u64),
    pub entity: Entity,
    pub kind: VehicleKind,
    pub at: Vec3,
    pub rotation: Vec3,
    pub velocity: Vec3,
    /// Somebody drives it.
    pub occupied: bool,
    pub siren: bool,
    /// A player's own: the local player's, a stand-in's, or one a player sits in.
    pub players: bool,
}

/// Stable numbers for vehicles (never 0), kept [`ID_KEEP_MS`] after last seen.
#[derive(Debug, Clone, Default, PartialEq)]
struct Book {
    ids: Vec<((u16, u64), u16, f64)>,
    next: u16,
}

impl Book {
    fn id(&mut self, key: (u16, u64), now: f64) -> u16 {
        self.ids.retain(|(_, _, seen)| now - seen <= ID_KEEP_MS);
        if let Some(e) = self.ids.iter_mut().find(|e| e.0 == key) {
            e.2 = now;
            return e.1;
        }
        loop {
            self.next = self.next.wrapping_add(1);
            if self.next != 0 && !self.ids.iter().any(|e| e.1 == self.next) {
                break;
            }
        }
        self.ids.push((key, self.next, now));
        self.next
    }
}

/// The host's side.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostTraffic {
    book: Book,
    published: usize,
    published_keys: Vec<(u16, u64)>,
    published_entities: Vec<(u16, Entity)>,
    seq: u32,
    looked_ms: Option<f64>,
}

impl HostTraffic {
    pub fn due(&self, now: f64) -> bool {
        self.looked_ms.is_none_or(|t| now - t >= TRAFFIC_EVERY_MS)
    }

    /// The counter of lists (the shared file's `traffic_seq`).
    pub fn seq(&self) -> u32 {
        self.seq
    }

    pub fn published(&self) -> usize {
        self.published
    }

    /// The stable mirrored traffic id for a host vehicle entity, if it is
    /// currently in the published focus bubble.
    pub fn id_of_entity(&self, entity: Entity) -> Option<u16> {
        self.published_entities.iter().find(|(_, e)| *e == entity).map(|(id, _)| *id)
    }

    /// The new list from what the pool walk `seen` around the host at `me`.
    pub fn select(&mut self, me: Vec3, seen: &[SeenVehicle], now: f64) -> Vec<TrafficSnapshot> {
        self.looked_ms = Some(now);
        let mut keep: Vec<(bool, f32, &SeenVehicle)> = seen
            .iter()
            .filter(|v| !v.players && v.key.1 != 0)
            .filter_map(|v| {
                let d = far(v.at, me);
                let sticky = self.published_keys.contains(&v.key);
                let reach = if sticky { TRAFFIC_RANGE_M + TRAFFIC_STICKY_EXTRA_M } else { TRAFFIC_RANGE_M };
                if !d.is_finite() || d > reach {
                    return None;
                }
                let moving = v.velocity[0].hypot(v.velocity[1]) > MOVING_MS;
                Some((sticky, if moving { d - MOVING_BONUS_M } else { d }, v))
            })
            .collect();
        keep.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.total_cmp(&b.1)));
        keep.truncate(MAX_TRAFFIC);
        self.published_keys.clear();
        self.published_entities.clear();
        let out: Vec<TrafficSnapshot> = keep
            .into_iter()
            .map(|(_, _, v)| {
                let id = self.book.id(v.key, now);
                self.published_keys.push(v.key);
                self.published_entities.push((id, v.entity));
                TrafficSnapshot {
                    model: v.key.1,
                    position: v.at,
                    rotation: v.rotation,
                    velocity: v.velocity,
                    id,
                    kind: v.kind.as_u8(),
                    flags: if v.occupied { traffic_flag::OCCUPIED } else { 0 } | if v.siren { traffic_flag::SIREN } else { 0 },
                }
            })
            .collect();
        self.published = out.len();
        self.seq = self.seq.wrapping_add(1);
        out
    }

    /// Nobody to share with any more: an empty list once (`true`) if the last
    /// was not empty, so the guests drop their mirrors at once.
    pub fn clear(&mut self, now: f64) -> bool {
        self.looked_ms = Some(now);
        if self.published == 0 {
            return false;
        }
        self.published = 0;
        self.published_keys.clear();
        self.published_entities.clear();
        self.seq = self.seq.wrapping_add(1);
        true
    }
}

/// Whether a guest empties its streets and mirrors the host's traffic now:
/// within [`SUPPRESS_START_M`] of the host to start, until beyond
/// [`SUPPRESS_STOP_M`]; never with the switch off or without the host.
pub fn suppress(was: bool, enabled: bool, host: Option<Vec3>, me: Option<Vec3>) -> bool {
    let (Some(h), Some(m), true) = (host, me, enabled) else { return false };
    far(h, m) <= if was { SUPPRESS_STOP_M } else { SUPPRESS_START_M }
}

/// The guest's side: what to make and what to remove.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrafficPlanner {
    spawned_ms: Option<f64>,
    /// Numbers let go of to the local player (never made again while listed).
    released: Vec<u16>,
}

/// This tick's work on the guest's traffic mirrors.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrafficPlan {
    /// Mirrors to remove (no longer listed, or another model under that number).
    pub remove: Vec<u16>,
    /// The index in the list of the one vehicle to ask for now.
    pub spawn: Option<usize>,
}

impl TrafficPlanner {
    /// `existing`: the mirrors here (number, model); `busy`: one is still
    /// being asked for (one at a time); `wanted`: the host's list; `bad`:
    /// models given up on (never asked for); `max_live`: dynamic pool-pressure cap.
    pub fn plan(&mut self, existing: &[(u16, u64)], busy: bool, wanted: &[TrafficSnapshot], bad: &[u64], max_live: usize, now: f64) -> TrafficPlan {
        self.released.retain(|id| wanted.iter().any(|w| w.id == *id));
        let remove: Vec<u16> = existing.iter().filter(|(id, model)| !wanted.iter().any(|w| w.id == *id && w.model == *model)).map(|(id, _)| *id).collect();
        let surviving = existing.len().saturating_sub(remove.len());
        let ready = !busy && surviving < max_live && self.spawned_ms.is_none_or(|t| now - t >= SPAWN_EVERY_MS);
        let spawn = if ready {
            wanted.iter().position(|w| {
                w.id != 0
                    && w.model != 0
                    && !bad.contains(&w.model)
                    && !self.released.contains(&w.id)
                    && !existing.iter().any(|(id, model)| *id == w.id && *model == w.model)
            })
        } else {
            None
        };
        if spawn.is_some() {
            self.spawned_ms = Some(now);
        }
        TrafficPlan { remove, spawn }
    }

    /// The local player got into mirror `id`: it is theirs now.
    pub fn release(&mut self, id: u16) {
        if !self.released.contains(&id) {
            self.released.push(id);
        }
    }

    pub fn is_released(&self, id: u16) -> bool {
        self.released.contains(&id)
    }

    pub fn reset(&mut self) {
        *self = TrafficPlanner::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(slot: u16, at: Vec3, speed: f32) -> SeenVehicle {
        SeenVehicle {
            key: (slot, 0x1000 + u64::from(slot)),
            entity: [u64::from(slot), 1],
            kind: VehicleKind::Ground,
            at,
            rotation: [0.0, 0.0, 1.0],
            velocity: [speed, 0.0, 0.0],
            occupied: speed > 0.0,
            siren: false,
            players: false,
        }
    }

    fn listed(id: u16, model: u64) -> TrafficSnapshot {
        TrafficSnapshot { id, model, ..TrafficSnapshot::default() }
    }

    #[test]
    fn the_host_shares_the_24_nearest_moving_first_with_stickiness_and_entity_lookup() {
        let mut h = HostTraffic::default();
        let mut all: Vec<SeenVehicle> = (1..=30).map(|k| seen(k, [f32::from(k) * 3.0, 0.0, 0.0], 0.0)).collect();
        // A player's own vehicle right beside the host, and one beyond 120 m: never.
        all.push(SeenVehicle { players: true, ..seen(40, [1.0, 0.0, 0.0], 5.0) });
        all.push(seen(41, [125.0, 0.0, 0.0], 15.0));
        // A moving car at 80 m ranks ahead of parked cars at 72..78 m.
        all.push(seen(42, [80.0, 0.0, 0.0], 12.0));
        let list = h.select([0.0; 3], &all, 0.0);
        assert_eq!(list.len(), MAX_TRAFFIC);
        let models: Vec<u64> = list.iter().map(|t| t.model).collect();
        assert!(!models.contains(&0x1028) && !models.contains(&0x1029), "never a player's, never beyond 120 m");
        assert!(models.contains(&0x102a), "the moving car");
        assert_eq!(list.iter().find(|t| t.model == 0x102a).map(|t| t.flags), Some(traffic_flag::OCCUPIED));
        assert_eq!((h.seq(), h.published()), (1, MAX_TRAFFIC));
        assert_eq!(h.id_of_entity([1, 1]), Some(list[0].id));
        assert_eq!(h.id_of_entity([999, 1]), None);
        // Numbers are stable while seen, never 0, distinct.
        let again = h.select([0.0; 3], &all, 200.0);
        for t in &list {
            assert!(t.id != 0);
            assert_eq!(again.iter().find(|a| a.model == t.model).map(|a| a.id), Some(t.id));
        }
        let mut ids: Vec<u16> = list.iter().map(|t| t.id).collect();
        ids.dedup();
        assert_eq!(ids.len(), MAX_TRAFFIC);
        // Stickiness: an already-shared vehicle stays in scope up to 120 + 15 m.
        let mut moved = vec![seen(1, [TRAFFIC_RANGE_M + TRAFFIC_STICKY_EXTRA_M - 1.0, 0.0, 0.0], 0.0)];
        assert_eq!(h.select([0.0; 3], &moved, 300.0).len(), 1);
        moved[0].at[0] = TRAFFIC_RANGE_M + TRAFFIC_STICKY_EXTRA_M + 1.0;
        assert!(h.select([0.0; 3], &moved, 400.0).is_empty());
        // A vehicle gone for longer than ID_KEEP_MS comes back under a new number.
        let first = list[0];
        let back = h.select([0.0; 3], &all, 400.0 + ID_KEEP_MS + 1.0);
        assert_ne!(back.iter().find(|a| a.model == first.model).map(|a| a.id), Some(first.id));
        // Nobody to share with: one empty list, once.
        assert!(h.clear(20_000.0));
        assert_eq!(h.id_of_entity([1, 1]), None);
        assert!(!h.clear(20_100.0));
        assert!(h.due(20_100.0 + TRAFFIC_EVERY_MS));
        assert!(!h.due(20_100.0 + TRAFFIC_EVERY_MS - 1.0));
    }

    #[test]
    fn a_guest_asks_for_one_vehicle_at_a_time_and_respects_dynamic_cap() {
        let mut p = TrafficPlanner::default();
        let wanted = [listed(1, 10), listed(2, 20), listed(3, 30)];
        assert_eq!(p.plan(&[], false, &wanted, &[], MAX_TRAFFIC, 0.0).spawn, Some(0));
        // The next one waits for the first to arrive ...
        assert_eq!(p.plan(&[(1, 10)], true, &wanted, &[], MAX_TRAFFIC, 400.0).spawn, None, "one at a time");
        // ... and for SPAWN_EVERY_MS.
        let mut p = TrafficPlanner::default();
        p.plan(&[], false, &wanted, &[], MAX_TRAFFIC, 0.0);
        assert_eq!(p.plan(&[(1, 10)], false, &wanted, &[], MAX_TRAFFIC, SPAWN_EVERY_MS - 1.0).spawn, None);
        assert_eq!(p.plan(&[(1, 10)], false, &wanted, &[], MAX_TRAFFIC, SPAWN_EVERY_MS).spawn, Some(1));
        // Dynamic pool-pressure cap blocks new spawns once surviving >= max_live.
        assert_eq!(p.plan(&[(1, 10), (2, 20)], false, &wanted, &[], 2, 5_000.0).spawn, None);
        assert_eq!(p.plan(&[(1, 10), (2, 20)], false, &wanted, &[], 3, 5_000.0).spawn, Some(2));
        // Unlisted, or another model under a number: removed.
        let plan = p.plan(&[(1, 10), (2, 99), (7, 70)], false, &wanted, &[], MAX_TRAFFIC, 10_000.0);
        assert_eq!(plan.remove, vec![2, 7]);
        // Nothing listed (the switch off on the host, or a stale list): all removed, none made.
        let plan = p.plan(&[(1, 10), (3, 30)], false, &[], &[], MAX_TRAFFIC, 20_000.0);
        assert_eq!((plan.remove, plan.spawn), (vec![1, 3], None));
    }

    #[test]
    fn a_traffic_vehicle_the_local_player_gets_into_becomes_theirs() {
        let mut p = TrafficPlanner::default();
        let wanted = [listed(1, 10), listed(2, 20)];
        p.plan(&[], false, &wanted, &[], MAX_TRAFFIC, 0.0);
        // The local player got into number 1: let go, and never asked for again while listed.
        p.release(1);
        assert!(p.is_released(1));
        let plan = p.plan(&[(2, 20)], false, &wanted, &[], MAX_TRAFFIC, 1000.0);
        assert_eq!(plan.spawn, None, "no copy of the vehicle under the player");
        // Once the host no longer lists it, the number is forgotten.
        p.plan(&[(2, 20)], false, &[listed(2, 20)], &[], MAX_TRAFFIC, 2000.0);
        assert!(!p.is_released(1));
        p.reset();
        assert_eq!(p, TrafficPlanner::default());
    }

    #[test]
    fn a_guest_empties_its_streets_only_near_the_host_with_the_switch_on() {
        let h = Some([0.0; 3]);
        assert!(suppress(false, true, h, Some([120.0, 0.0, 0.0])));
        assert!(!suppress(false, true, h, Some([145.0, 0.0, 0.0])), "not yet at 145 m");
        assert!(suppress(true, true, h, Some([150.0, 0.0, 0.0])), "kept up to 155 m");
        assert!(!suppress(true, true, h, Some([156.0, 0.0, 0.0])));
        assert!(!suppress(true, false, h, Some([0.0; 3])), "switch off: the streets fill again");
        assert!(!suppress(true, true, None, Some([0.0; 3])), "no host: the streets fill again");
    }

    #[test]
    fn a_guest_keeps_its_own_traffic_until_mirrors_are_actually_there() {
        assert_eq!(vehicle_density_for(0), None, "nothing mirrored yet (or it failed): the road untouched");
        assert_eq!(vehicle_density_for(1), Some(0.25));
        assert_eq!(vehicle_density_for(2), Some(0.25));
        assert_eq!(vehicle_density_for(3), Some(0.25));
        assert_eq!(vehicle_density_for(4), Some(0.0));
    }

    #[test]
    fn all_world_vehicle_kinds_are_shared_in_the_focus_bubble() {
        let mut h = HostTraffic::default();
        let all = [
            SeenVehicle { kind: VehicleKind::Boat, ..seen(1, [1.0, 0.0, 0.0], 5.0) },
            SeenVehicle { kind: VehicleKind::Air, ..seen(2, [2.0, 0.0, 0.0], 5.0) },
            SeenVehicle { kind: VehicleKind::Bike, ..seen(3, [3.0, 0.0, 0.0], 5.0) },
            seen(4, [4.0, 0.0, 0.0], 5.0),
        ];
        let kinds: Vec<u8> = h.select([0.0; 3], &all, 0.0).iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![VehicleKind::Boat.as_u8(), VehicleKind::Air.as_u8(), VehicleKind::Bike.as_u8(), VehicleKind::Ground.as_u8()]
        );
    }

    #[test]
    fn a_traffic_model_given_up_on_is_never_asked_for_and_spawns_are_300_ms_apart() {
        let mut p = TrafficPlanner::default();
        let wanted = [listed(1, 10), listed(2, 20)];
        assert_eq!(p.plan(&[], false, &wanted, &[10], MAX_TRAFFIC, 0.0).spawn, Some(1), "model 10 given up on: the next");
        assert_eq!(p.plan(&[(2, 20)], false, &wanted, &[10], MAX_TRAFFIC, SPAWN_EVERY_MS).spawn, None, "nothing else to make");
        let mut p = TrafficPlanner::default();
        p.plan(&[], false, &wanted, &[], MAX_TRAFFIC, 0.0);
        assert_eq!(p.plan(&[(1, 10)], false, &wanted, &[], MAX_TRAFFIC, SPAWN_EVERY_MS - 1.0).spawn, None);
        assert_eq!(p.plan(&[(1, 10)], false, &wanted, &[], MAX_TRAFFIC, SPAWN_EVERY_MS).spawn, Some(1));
        const { assert!(SPAWN_EVERY_MS == 300.0 && BAD_AFTER_FAILURES == 2) };
    }
}
