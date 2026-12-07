//! The people around the host shown to the guests (a light mirror), as pure
//! logic.
//!
//! **Host** ([`HostMirror`]): every [`MIRROR_EVERY_MS`] while partners are
//! in the session, the people of the world's person pool within
//! [`HOST_RANGE_M`] of the host that matter to a fight: in combat, made by a
//! mission script, or disliking or hating the host ([`wanted`]). Never the
//! players, their stand-ins, the other protagonist, nor anyone not human or
//! in a vehicle; the dead only for [`DEAD_KEEP_MS`] (the guests see them
//! fall). The nearest [`MAX_COMBAT_NPCS`] go out, each under a number of its
//! own ([`IdBook`]) that stays the same while the person lives. With street
//! traffic shared, the list is filled up to [`MAX_MIRROR_NPCS`] with at most
//! [`MAX_AMBIENT_MIRRORS`] of the nearest living passers-by within
//! [`AMBIENT_RANGE_M`] (`npc_flag::AMBIENT`), always after the people in a
//! fight; a guest makes at most one of them per [`AMBIENT_EVERY_MS`]. People
//! already shared keep their places while they stay in range (passers-by
//! [`STICKY_EXTRA_M`] farther): the host walking a few metres never swaps
//! the list, so the guests never make and remove people for nothing.
//!
//! A guest makes one person at a time ([`plan_mirrors`] waits while one is
//! loading), never a model that failed here this session ([`ModelStrikes`]:
//! not valid, no number, never loaded, not made, or made with nothing to
//! draw), and thins its own people only once some mirrors are actually there
//! ([`ped_density_for`]): a mirror that fails never leaves an empty street. A guest's hit
//! on a mirrored person comes back as `(number, damage)` and is dealt to the
//! real one ([`damaged_health`]), from the shooter's stand-in.
//!
//! **Guest** ([`GuestMirror`]): within [`GUEST_START_M`] of the host (and
//! until [`GUEST_STOP_M`]), the host's list is kept as local people (one
//! made per tick at most, [`plan_mirrors`]), moved where the host's are
//! ([`mirror_move`]), firing zero-damage shots while they shoot, and killed
//! when the host's die. The game's own people around are thinned out
//! meanwhile. A mirror is never really hurt here: the local player's hits are
//! read off it ([`HitTrap`]), its health put back, and the damage sent to the
//! host ([`HitQueue`]), whose world decides.
//!
//! The title's story globals are never read or written.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation.

use coop_ipc::{MAX_COMBAT_NPCS, MAX_MIRROR_NPCS, MirrorNpcSnapshot, NpcHitSnapshot, npc_flag};

use crate::native::Entity;
use crate::walk::{Vec3, far};

/// The host looks at the people around this often (ms).
pub const MIRROR_EVERY_MS: f64 = 150.0;
/// ...within this distance of the host (m).
pub const HOST_RANGE_M: f32 = 120.0;
/// Passers-by are shared within this distance of the host (m) ...
pub const AMBIENT_RANGE_M: f32 = 120.0;
/// ... at most this many of them (filling up to [`MAX_MIRROR_NPCS`]) ...
pub const MAX_AMBIENT_MIRRORS: usize = MAX_MIRROR_NPCS;
/// ... and a guest makes at most one of them this often (ms).
pub const AMBIENT_EVERY_MS: f64 = 250.0;
/// A person already shared stays shared this much farther than a new one (m).
pub const STICKY_EXTRA_M: f32 = 12.0;
/// Models a guest gives up on in one session (at most).
pub const MAX_BAD_MODELS: usize = 64;

/// How much of its own people a guest keeps with `live` mirrors actually
/// there: all (`None`, untouched) with none yet; a quarter with one to three;
/// none from four on (the mirrors are the street).
pub fn ped_density_for(live: usize) -> Option<f32> {
    match live {
        0 => None,
        1..=3 => Some(0.25),
        _ => Some(0.0),
    }
}

/// Models that failed here: given up on for the session once they failed
/// `limit` times (each failure counted once). Capped at [`MAX_BAD_MODELS`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelStrikes {
    strikes: Vec<(u64, u8)>,
    bad: Vec<u64>,
}

impl ModelStrikes {
    /// Model `model` failed: whether it is given up on now (only the first time).
    pub fn strike(&mut self, model: u64, limit: u8) -> bool {
        if self.is_bad(model) {
            return false;
        }
        let n = match self.strikes.iter_mut().find(|s| s.0 == model) {
            Some(s) => {
                s.1 = s.1.saturating_add(1);
                s.1
            }
            None => {
                self.strikes.push((model, 1));
                1
            }
        };
        if n < limit.max(1) {
            return false;
        }
        self.strikes.retain(|s| s.0 != model);
        if self.bad.len() >= MAX_BAD_MODELS {
            self.bad.remove(0);
        }
        self.bad.push(model);
        true
    }

    pub fn is_bad(&self, model: u64) -> bool {
        self.bad.contains(&model)
    }

    pub fn bad(&self) -> &[u64] {
        &self.bad
    }
}
/// The dead are still shared this long after they died (ms).
pub const DEAD_KEEP_MS: f64 = 3000.0;
/// `GET_RELATIONSHIP_BETWEEN_PEDS`: dislike and hate (255 is "none").
pub const DISLIKE: u32 = 4;
pub const HATE: u32 = 5;
/// A number is kept for a person not seen for this long (ms).
pub const ID_KEEP_MS: f64 = 10_000.0;
/// A guest mirrors the host's people within this distance of the host (m)...
pub const GUEST_START_M: f32 = 135.0;
/// ...and drops them all beyond this one.
pub const GUEST_STOP_M: f32 = 155.0;
/// A mirror farther than this from where it should be is put there (m).
pub const WARP_M: f32 = 8.0;
/// A mirror nearer than this stands (m).
pub const STAND_M: f32 = 1.2;
/// A shooting mirror fires a zero-damage shot this often (ms).
pub const SHOT_EVERY_MS: f64 = 450.0;
/// The guest's hits are sent at most this often (ms), at most this many at a time.
pub const HIT_FLUSH_MS: f64 = 60.0;
pub const HITS_PER_FLUSH: usize = 4;
/// A mirror the host still has alive, dead here, is made again after this long (ms).
pub const DEAD_HERE_MS: f64 = 2000.0;

/// One person of the host's world as the pool walk read it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Seen {
    /// Pool slot and generation: who this is while it lives.
    pub key: (u16, u16),
    pub entity: Entity,
    pub model: u64,
    pub at: Vec3,
    pub heading: f32,
    pub weapon: u32,
    pub health_pct: u8,
    pub dead: bool,
    pub in_vehicle: bool,
    /// Mirrored `WorldVehicles` id if seated inside a mirrored traffic vehicle (`0` = on foot).
    pub vehicle_net_id: u32,
    /// Seat inside `vehicle_net_id` (`-1` driver, `0..=15` passenger).
    pub seat_index: i8,
    pub in_combat: bool,
    pub fleeing: bool,
    pub mission: bool,
    /// `GET_RELATIONSHIP_BETWEEN_PEDS(person, host)`.
    pub relationship: u32,
    pub shooting: bool,
    pub aiming: bool,
}

/// Whether the relationship is dislike or hate.
pub fn hostile_relationship(r: u32) -> bool {
    (DISLIKE..=HATE).contains(&r)
}

/// Whether a person matters to a fight, chase or mission.
pub fn wanted(s: &Seen) -> bool {
    s.in_combat || s.mission || s.fleeing || hostile_relationship(s.relationship)
}

/// The flags sent for a person.
pub fn flags_of(s: &Seen) -> u8 {
    let mut f = 0;
    if s.in_combat || hostile_relationship(s.relationship) {
        f |= npc_flag::HOSTILE;
    }
    if s.dead {
        f |= npc_flag::DEAD;
    }
    if s.shooting && !s.dead {
        f |= npc_flag::SHOOTING;
    }
    if s.aiming && !s.dead {
        f |= npc_flag::AIMING;
    }
    if s.fleeing && !s.dead {
        f |= npc_flag::FLEEING;
    }
    f
}

/// Numbers for people, kept while they live and a while after they were last
/// seen; never 0, never two people at once.
#[derive(Debug, Clone, Default)]
pub struct IdBook {
    next: u16,
    /// (person, number, last seen).
    known: Vec<((u16, u16), u16, f64)>,
}

impl IdBook {
    /// The number of `key`, seen at `now` (a new one if it has none).
    pub fn id(&mut self, key: (u16, u16), now: f64) -> u16 {
        if let Some(k) = self.known.iter_mut().find(|k| k.0 == key) {
            k.2 = now;
            return k.1;
        }
        self.known.retain(|k| now - k.2 <= ID_KEEP_MS);
        loop {
            self.next = self.next.wrapping_add(1);
            let id = self.next;
            if id != 0 && !self.known.iter().any(|k| k.1 == id) {
                self.known.push((key, id, now));
                return id;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.known.len()
    }

    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }
}

/// The host's side.
#[derive(Debug, Clone, Default)]
pub struct HostMirror {
    book: IdBook,
    /// When each person was first seen dead.
    dead_since: Vec<((u16, u16), f64)>,
    /// The people of the last list: (number, entity), and who they are.
    published: Vec<(u16, Entity)>,
    published_keys: Vec<(u16, u16)>,
    seq: u32,
    looked_ms: Option<f64>,
}

impl HostMirror {
    /// Whether it is time to look at the people around again.
    pub fn due(&self, now: f64) -> bool {
        self.looked_ms.is_none_or(|t| now - t >= MIRROR_EVERY_MS)
    }

    /// The counter of lists (the shared file's `mirror_npcs_seq`).
    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// The entity behind a number of the last list.
    pub fn entity_of(&self, id: u16) -> Option<Entity> {
        self.published.iter().find(|p| p.0 == id).map(|p| p.1)
    }

    pub fn published(&self) -> usize {
        self.published.len()
    }

    /// The new list from what the pool walk `seen` around the host at `me`;
    /// `ambient`: fill it up with vehicle occupants and passers-by (street traffic shared).
    ///
    /// Priority order:
    /// 1. Combat / aiming / hostile / mission / fleeing (up to [`MAX_COMBAT_NPCS`]).
    /// 2. Drivers and passengers seated inside mirrored `WorldVehicles`.
    /// 3. Nearest calm pedestrians up to [`MAX_MIRROR_NPCS`].
    pub fn select(&mut self, me: Vec3, seen: &[Seen], ambient: bool, now: f64) -> Vec<MirrorNpcSnapshot> {
        self.looked_ms = Some(now);
        self.dead_since.retain(|(key, _)| seen.iter().any(|s| s.key == *key && s.dead));
        // (already shared, distance, who): the ones already shared first.
        let mut keep: Vec<(bool, f32, &Seen)> = Vec::new();
        let mut occupants: Vec<(bool, f32, &Seen)> = Vec::new();
        let mut passers: Vec<(bool, f32, &Seen)> = Vec::new();
        for s in seen {
            if s.in_vehicle && s.vehicle_net_id == 0 {
                continue;
            }
            let d = far(s.at, me);
            let sticky = self.published_keys.contains(&s.key);
            let host_reach = if sticky { HOST_RANGE_M + STICKY_EXTRA_M } else { HOST_RANGE_M };
            if !d.is_finite() || d > host_reach {
                continue;
            }
            if wanted(s) {
                if s.dead {
                    let since = match self.dead_since.iter().find(|(k, _)| *k == s.key) {
                        Some((_, t)) => *t,
                        None => {
                            self.dead_since.push((s.key, now));
                            now
                        }
                    };
                    if now - since > DEAD_KEEP_MS {
                        continue;
                    }
                }
                keep.push((sticky, d, s));
                continue;
            }
            if !ambient || s.dead {
                continue;
            }
            if s.vehicle_net_id != 0 {
                occupants.push((sticky, d, s));
            } else {
                let reach = if sticky { AMBIENT_RANGE_M + STICKY_EXTRA_M } else { AMBIENT_RANGE_M };
                if d <= reach {
                    passers.push((sticky, d, s));
                }
            }
        }
        let order = |a: &(bool, f32, &Seen), b: &(bool, f32, &Seen)| b.0.cmp(&a.0).then(a.1.total_cmp(&b.1));
        keep.sort_by(order);
        keep.truncate(MAX_COMBAT_NPCS);
        let fights = keep.len();
        occupants.sort_by(order);
        passers.sort_by(order);
        let ambient_room = (MAX_MIRROR_NPCS - fights).min(MAX_AMBIENT_MIRRORS);
        let take_occ = ambient_room.min(occupants.len());
        keep.extend(occupants.into_iter().take(take_occ));
        keep.extend(passers.into_iter().take(ambient_room - take_occ));
        let mut out = Vec::with_capacity(keep.len());
        self.published.clear();
        self.published_keys.clear();
        for (k, (_, _, s)) in keep.into_iter().enumerate() {
            let id = self.book.id(s.key, now);
            self.published.push((id, s.entity));
            self.published_keys.push(s.key);
            out.push(MirrorNpcSnapshot {
                model: s.model,
                position: s.at,
                heading: s.heading,
                weapon: s.weapon,
                id,
                health_pct: s.health_pct.min(100),
                flags: if k < fights { flags_of(s) } else { flags_of(s) | npc_flag::AMBIENT },
                vehicle_net_id: s.vehicle_net_id,
                seat_index: s.seat_index,
                _pad0: [0; 3],
            });
        }
        self.seq = self.seq.wrapping_add(1);
        out
    }

    /// Nobody to share with any more: an empty list once (`true`) if the last
    /// was not empty, so the guests drop their mirrors at once.
    pub fn clear(&mut self, now: f64) -> bool {
        self.looked_ms = Some(now);
        if self.published.is_empty() {
            return false;
        }
        self.published.clear();
        self.published_keys.clear();
        self.seq = self.seq.wrapping_add(1);
        true
    }
}

/// The health a person is left with after `damage` (never below 0).
pub fn damaged_health(current: i32, damage: u16) -> i32 {
    current.saturating_sub(i32::from(damage)).max(0)
}

/// Whether a guest mirrors now: within [`GUEST_START_M`] of the host to
/// start, until beyond [`GUEST_STOP_M`]; never without the host's people.
pub fn guest_active(was: bool, enabled: bool, host: Option<Vec3>, me: Option<Vec3>, any: bool) -> bool {
    let (Some(h), Some(m)) = (host, me) else { return false };
    if !enabled || !any {
        return false;
    }
    let d = far(h, m);
    if was { d <= GUEST_STOP_M } else { d <= GUEST_START_M }
}

/// What to do with the guest's mirrors this tick: the numbers to remove (no
/// longer listed, or another model under that number), and the index in
/// `wanted` of the one person to make now: none while one is still loading
/// (`busy`), none when surviving mirrors already hit `max_live`, none dead,
/// none of a model given up on (`bad`), a vehicle occupant only once its
/// mirrored vehicle is present in `ready_vehicles`, and an ambient person only
/// when `ambient_ready` (one per [`AMBIENT_EVERY_MS`]).
pub fn plan_mirrors(
    existing: &[(u16, u64)],
    busy: bool,
    wanted: &[MirrorNpcSnapshot],
    ambient_ready: bool,
    bad: &[u64],
    max_live: usize,
    ready_vehicles: &[u16],
) -> (Vec<u16>, Option<usize>) {
    let remove: Vec<u16> = existing
        .iter()
        .filter(|(id, model)| !wanted.iter().any(|w| w.id == *id && w.model == *model))
        .map(|(id, _)| *id)
        .collect();
    let surviving = existing.len().saturating_sub(remove.len());
    if busy || surviving >= max_live {
        return (remove, None);
    }
    let make = wanted.iter().position(|w| {
        let vehicle_ready = w.vehicle_net_id == 0
            || u16::try_from(w.vehicle_net_id).is_ok_and(|vid| ready_vehicles.contains(&vid));
        !bad.contains(&w.model)
            && w.id != 0
            && w.model != 0
            && w.flags & npc_flag::DEAD == 0
            && vehicle_ready
            && (ambient_ready || w.flags & npc_flag::AMBIENT == 0)
            && !existing.iter().any(|(id, model)| *id == w.id && *model == w.model)
    });
    (remove, make)
}

/// How a mirror follows the host's person.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MirrorMove {
    /// Put it there at once.
    Warp,
    /// Walk (or run, `fast`) there.
    Go { fast: bool },
    /// Stand, facing the person's heading.
    Stand,
}

/// The move of a mirror at `here` for the host's person `npc`.
pub fn mirror_move(here: Vec3, npc: &MirrorNpcSnapshot) -> MirrorMove {
    let d = far(here, npc.position);
    if d > WARP_M {
        MirrorMove::Warp
    } else if d > STAND_M {
        MirrorMove::Go { fast: d > 3.0 }
    } else {
        MirrorMove::Stand
    }
}

/// A mirror's health, watched for the local player's hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitTrap {
    /// The health it is kept at.
    pub baseline: i32,
}

impl HitTrap {
    pub fn new(baseline: i32) -> HitTrap {
        HitTrap { baseline: baseline.max(1) }
    }

    /// What the local player took off it this tick (`Some` with the damage to
    /// send, the mirror's health then to be put back to the baseline); a
    /// one-shot kill counts as all of it.
    pub fn observe(&self, health: i32, by_me: bool, dead: bool) -> Option<u16> {
        if !by_me {
            return None;
        }
        let lost = if dead { self.baseline } else { self.baseline - health };
        (lost > 0).then(|| lost.min(i32::from(u16::MAX)) as u16)
    }
}

/// The local player's hits, gathered per person and sent a few at a time.
#[derive(Debug, Clone, Default)]
pub struct HitQueue {
    pending: Vec<NpcHitSnapshot>,
    flushed_ms: Option<f64>,
    seq: u32,
}

impl HitQueue {
    /// A hit on `npc_id`: added to what is already owed to that person.
    pub fn add(&mut self, npc_id: u16, damage: u16, weapon: u32) {
        if npc_id == 0 || damage == 0 {
            return;
        }
        match self.pending.iter_mut().find(|h| h.npc_id == npc_id) {
            Some(h) => {
                h.damage = h.damage.saturating_add(damage);
                h.weapon = weapon;
            }
            None => self.pending.push(NpcHitSnapshot { npc_id, damage, weapon }),
        }
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// The hits to write now (each gets the next number of the counter): at
    /// most [`HITS_PER_FLUSH`], at most every [`HIT_FLUSH_MS`].
    pub fn flush(&mut self, now: f64) -> Vec<(u32, NpcHitSnapshot)> {
        if self.pending.is_empty() || self.flushed_ms.is_some_and(|t| now - t < HIT_FLUSH_MS) {
            return Vec::new();
        }
        self.flushed_ms = Some(now);
        let n = self.pending.len().min(HITS_PER_FLUSH);
        self.pending
            .drain(..n)
            .map(|h| {
                self.seq = self.seq.wrapping_add(1);
                (self.seq, h)
            })
            .collect()
    }

    /// The counter (the shared file's `npc_hit_seq`).
    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// Nothing more is sent for what was gathered (the session ends).
    pub fn drop_pending(&mut self) {
        self.pending.clear();
    }
}

/// The guest's side, as far as it is not the title's people themselves.
#[derive(Debug, Clone, Default)]
pub struct GuestMirror {
    pub active: bool,
    /// The newest list taken (the bridge's counter), and its people.
    pub seq: Option<u32>,
    pub npcs: Vec<MirrorNpcSnapshot>,
}

impl GuestMirror {
    /// Takes the bridge's list when its counter moved: whether it did.
    pub fn take(&mut self, seq: u32, npcs: &[MirrorNpcSnapshot]) -> bool {
        if self.seq == Some(seq) {
            return false;
        }
        self.seq = Some(seq);
        self.npcs = npcs.iter().filter(|n| n.id != 0).take(MAX_MIRROR_NPCS).copied().collect();
        true
    }

    /// The host's person with number `id`.
    pub fn npc(&self, id: u16) -> Option<&MirrorNpcSnapshot> {
        self.npcs.iter().find(|n| n.id == id)
    }

    pub fn reset(&mut self) {
        *self = GuestMirror::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(slot: u16, at: Vec3) -> Seen {
        Seen {
            key: (slot, 1),
            entity: [u64::from(slot) + 100, 0],
            model: 0xaaa0 + u64::from(slot),
            at,
            heading: 0.5,
            weapon: 0x1b06_d571,
            health_pct: 90,
            dead: false,
            in_vehicle: false,
            vehicle_net_id: 0,
            seat_index: -1,
            in_combat: true,
            fleeing: false,
            mission: false,
            relationship: 255,
            shooting: false,
            aiming: true,
        }
    }

    #[test]
    fn only_the_people_of_a_fight_count_and_255_is_no_relationship() {
        let calm = Seen { in_combat: false, mission: false, relationship: 255, aiming: false, ..person(1, [0.0; 3]) };
        assert!(!wanted(&calm), "a passer-by (no relationship) is not mirrored");
        assert!(!wanted(&Seen { relationship: 3, ..calm }), "neutral");
        assert!(wanted(&Seen { relationship: DISLIKE, ..calm }));
        assert!(wanted(&Seen { relationship: HATE, ..calm }));
        assert!(wanted(&Seen { mission: true, ..calm }));
        assert!(wanted(&Seen { in_combat: true, ..calm }));
        assert!(wanted(&Seen { fleeing: true, ..calm }));
        assert_eq!(flags_of(&Seen { mission: true, ..calm }), 0, "a mission person is not hostile by itself");
        assert_eq!(flags_of(&Seen { fleeing: true, ..calm }), npc_flag::FLEEING);
        assert_eq!(flags_of(&person(1, [0.0; 3])), npc_flag::HOSTILE | npc_flag::AIMING);
        let shooting_dead = Seen { dead: true, shooting: true, aiming: true, fleeing: true, ..person(1, [0.0; 3]) };
        assert_eq!(flags_of(&shooting_dead), npc_flag::HOSTILE | npc_flag::DEAD, "the dead neither shoot, aim nor flee");
    }

    #[test]
    fn the_host_shares_the_nearest_combat_npcs_within_range_under_stable_numbers() {
        let mut m = HostMirror::default();
        assert!(m.due(0.0));
        let mut seen: Vec<Seen> = (1..=30).map(|k| person(k, [f32::from(k) * 3.0, 0.0, 0.0])).collect();
        seen.push(person(40, [HOST_RANGE_M + 1.0, 0.0, 0.0]));
        seen.push(Seen { in_vehicle: true, vehicle_net_id: 0, ..person(41, [1.0, 0.0, 0.0]) });
        seen.push(Seen { in_combat: false, ..person(42, [1.0, 0.0, 0.0]) });
        let list = m.select([0.0; 3], &seen, false, 0.0);
        assert_eq!(list.len(), MAX_COMBAT_NPCS, "at most MAX_COMBAT_NPCS people in a fight");
        assert!(list.windows(2).all(|w| w[0].position[0] <= w[1].position[0]), "nearest first");
        assert_eq!(list[0].model, 0xaaa1);
        assert!(list.iter().all(|n| n.id != 0));
        assert_eq!(m.seq(), 1);
        assert!(!m.due(100.0) && m.due(MIRROR_EVERY_MS));
        // The same people keep their numbers whatever the order they are walked in.
        let first: Vec<(u64, u16)> = list.iter().map(|n| (n.model, n.id)).collect();
        seen.reverse();
        let again = m.select([0.0; 3], &seen, false, 150.0);
        let second: Vec<(u64, u16)> = again.iter().map(|n| (n.model, n.id)).collect();
        assert_eq!(first, second);
        assert_eq!(m.entity_of(list[0].id), Some([101, 0]));
        assert_eq!(m.entity_of(0xffff), None);
        assert_eq!(m.published(), MAX_COMBAT_NPCS);
        // A new life in the same slot is someone else: another number.
        let reborn = Seen { key: (1, 2), ..person(1, [3.0, 0.0, 0.0]) };
        let list = m.select([0.0; 3], &[reborn], false, 300.0);
        assert_ne!(list[0].id, first[0].1);
    }

    #[test]
    fn the_dead_are_shared_for_three_seconds() {
        let mut m = HostMirror::default();
        let dead = Seen { dead: true, health_pct: 0, ..person(1, [1.0, 0.0, 0.0]) };
        let list = m.select([0.0; 3], &[dead], false, 0.0);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].flags & npc_flag::DEAD, npc_flag::DEAD);
        assert_eq!(m.select([0.0; 3], &[dead], false, DEAD_KEEP_MS).len(), 1);
        assert!(m.select([0.0; 3], &[dead], false, DEAD_KEEP_MS + 1.0).is_empty());
        // Up again (or the slot reused alive) and dead once more: three more seconds.
        m.select([0.0; 3], &[person(1, [1.0, 0.0, 0.0])], false, 5000.0);
        assert_eq!(m.select([0.0; 3], &[dead], false, 6000.0).len(), 1);
    }

    #[test]
    fn an_empty_list_is_sent_once_when_nobody_is_left() {
        let mut m = HostMirror::default();
        assert!(!m.clear(0.0), "nothing was shared");
        m.select([0.0; 3], &[person(1, [1.0; 3])], false, 0.0);
        let seq = m.seq();
        assert!(m.clear(10.0));
        assert_eq!(m.seq(), seq + 1);
        assert!(!m.clear(20.0));
        assert_eq!(m.entity_of(1), None);
    }

    #[test]
    fn numbers_are_never_zero_nor_doubled_and_are_forgotten_after_a_while() {
        let mut b = IdBook::default();
        let a = b.id((1, 1), 0.0);
        assert_ne!(a, 0);
        assert_eq!(b.id((1, 1), 100.0), a);
        let c = b.id((2, 1), 100.0);
        assert_ne!(c, a);
        // Wrapping past u16::MAX skips 0 and numbers in use.
        b.next = u16::MAX - 1;
        let d = b.id((3, 1), 200.0);
        let e = b.id((4, 1), 200.0);
        assert_eq!(d, u16::MAX);
        assert!(e != 0 && e != a && e != c);
        // Not seen for a while: forgotten when the next new one comes.
        let _ = b.id((5, 1), 200.0 + ID_KEEP_MS + 1.0);
        assert_eq!(b.len(), 1);
        assert!(!b.is_empty());
    }

    #[test]
    fn hits_take_health_down_to_zero_only() {
        assert_eq!(damaged_health(100, 30), 70);
        assert_eq!(damaged_health(20, 30), 0);
        assert_eq!(damaged_health(0, 0), 0);
        assert_eq!(damaged_health(i32::MIN + 5, u16::MAX), 0);
    }

    #[test]
    fn a_guest_mirrors_near_the_host_with_some_slack() {
        let h = Some([0.0; 3]);
        assert!(guest_active(false, true, h, Some([GUEST_START_M, 0.0, 0.0]), true));
        assert!(!guest_active(false, true, h, Some([GUEST_START_M + 1.0, 0.0, 0.0]), true));
        assert!(guest_active(true, true, h, Some([GUEST_STOP_M, 0.0, 0.0]), true), "already mirroring: until 140 m");
        assert!(!guest_active(true, true, h, Some([GUEST_STOP_M + 1.0, 0.0, 0.0]), true));
        assert!(!guest_active(true, false, h, Some([1.0; 3]), true), "turned off");
        assert!(!guest_active(true, true, h, Some([1.0; 3]), false), "nobody to mirror");
        assert!(!guest_active(true, true, None, Some([1.0; 3]), true), "no host");
    }

    fn npc(id: u16, model: u64, flags: u8) -> MirrorNpcSnapshot {
        MirrorNpcSnapshot {
            model,
            position: [0.0; 3],
            heading: 0.0,
            weapon: 0,
            id,
            health_pct: 100,
            flags,
            vehicle_net_id: 0,
            seat_index: -1,
            _pad0: [0; 3],
        }
    }

    #[test]
    fn mirrors_are_made_one_a_tick_and_removed_when_gone() {
        let wanted = [npc(1, 10, 0), npc(2, 20, npc_flag::DEAD), npc(3, 30, npc_flag::HOSTILE)];
        assert_eq!(plan_mirrors(&[], false, &wanted, true, &[], MAX_MIRROR_NPCS, &[]), (vec![], Some(0)));
        assert_eq!(plan_mirrors(&[(1, 10)], false, &wanted, true, &[], MAX_MIRROR_NPCS, &[]), (vec![], Some(2)), "never made dead");
        assert_eq!(plan_mirrors(&[(1, 10), (3, 30)], false, &wanted, true, &[], MAX_MIRROR_NPCS, &[]), (vec![], None));
        // Dynamic pool-pressure cap blocks new spawns once surviving >= max_live.
        assert_eq!(plan_mirrors(&[(1, 10)], false, &wanted, true, &[], 1, &[]), (vec![], None));
        // Gone from the list, or another model under the same number.
        assert_eq!(plan_mirrors(&[(1, 10), (3, 31), (9, 90)], false, &wanted, true, &[], MAX_MIRROR_NPCS, &[]), (vec![3, 9], Some(2)));
        assert_eq!(plan_mirrors(&[(1, 10)], false, &[], true, &[], MAX_MIRROR_NPCS, &[]), (vec![1], None));
    }

    #[test]
    fn vehicle_occupant_spawns_wait_until_mirrored_vehicle_is_live() {
        let driver = MirrorNpcSnapshot { vehicle_net_id: 7, seat_index: -1, ..npc(1, 10, npc_flag::AMBIENT) };
        let walker = npc(2, 20, npc_flag::AMBIENT);
        // Vehicle #7 not yet live: driver is deferred, walker can spawn.
        assert_eq!(plan_mirrors(&[], false, &[driver, walker], true, &[], MAX_MIRROR_NPCS, &[]), (vec![], Some(1)));
        // Once vehicle #7 is live: driver spawns immediately.
        assert_eq!(plan_mirrors(&[(2, 20)], false, &[driver, walker], true, &[], MAX_MIRROR_NPCS, &[7]), (vec![], Some(0)));
    }

    #[test]
    fn a_mirror_walks_runs_stands_or_is_put_in_place() {
        let at = |x: f32| MirrorNpcSnapshot { position: [x, 0.0, 0.0], ..npc(1, 1, 0) };
        assert_eq!(mirror_move([0.0; 3], &at(0.5)), MirrorMove::Stand);
        assert_eq!(mirror_move([0.0; 3], &at(2.0)), MirrorMove::Go { fast: false });
        assert_eq!(mirror_move([0.0; 3], &at(5.0)), MirrorMove::Go { fast: true });
        assert_eq!(mirror_move([0.0; 3], &at(WARP_M + 0.1)), MirrorMove::Warp);
    }

    #[test]
    fn the_local_players_hits_are_read_off_a_mirror() {
        let t = HitTrap::new(200);
        assert_eq!(t.observe(150, true, false), Some(50));
        assert_eq!(t.observe(150, false, false), None, "not the local player's");
        assert_eq!(t.observe(200, true, false), None, "nothing taken");
        assert_eq!(t.observe(0, true, true), Some(200), "a one-shot kill is all of it");
        assert_eq!(HitTrap::new(0).baseline, 1);
        assert_eq!(HitTrap::new(1_000_000).observe(0, true, true), Some(u16::MAX));
    }

    #[test]
    fn hits_are_gathered_per_person_and_sent_a_few_at_a_time() {
        let mut o = HitQueue::default();
        assert!(o.flush(0.0).is_empty());
        o.add(1, 10, 7);
        o.add(1, 15, 8);
        o.add(0, 10, 7);
        o.add(2, 0, 7);
        assert_eq!(o.pending(), 1, "the same person's hits add up; nobody and nothing are no hit");
        for id in 2..=6 {
            o.add(id, 5, 7);
        }
        let first = o.flush(100.0);
        assert_eq!(first.len(), HITS_PER_FLUSH);
        assert_eq!(first[0], (1, NpcHitSnapshot { npc_id: 1, damage: 25, weapon: 8 }));
        assert_eq!(first.iter().map(|h| h.0).collect::<Vec<_>>(), vec![1, 2, 3, 4], "numbered by the counter");
        assert!(o.flush(100.0 + HIT_FLUSH_MS - 1.0).is_empty(), "not again so soon");
        let rest = o.flush(100.0 + HIT_FLUSH_MS);
        assert_eq!(rest.len(), 2);
        assert_eq!(o.seq(), 6);
        o.add(9, u16::MAX, 1);
        o.add(9, 5, 1);
        o.drop_pending();
        assert_eq!(o.pending(), 0);
    }

    #[test]
    fn the_guest_takes_each_new_list_once() {
        let mut g = GuestMirror::default();
        assert!(g.take(1, &[npc(1, 10, 0), npc(0, 20, 0)]));
        assert_eq!(g.npcs.len(), 1, "number 0 is nobody");
        assert!(!g.take(1, &[]), "the same list");
        assert_eq!(g.npc(1).map(|n| n.model), Some(10));
        assert!(g.take(2, &[]));
        assert!(g.npcs.is_empty());
        g.reset();
        assert_eq!(g.seq, None);
    }

    fn passer_by(slot: u16, at: Vec3) -> Seen {
        Seen { in_combat: false, weapon: 0, aiming: false, ..person(slot, at) }
    }

    #[test]
    fn priority_is_combat_then_vehicle_occupants_then_passers_by_up_to_48() {
        let mut m = HostMirror::default();
        let mut seen: Vec<Seen> = (1..=3).map(|k| person(k, [f32::from(k) * 10.0, 0.0, 0.0])).collect();
        // Vehicle occupant inside mirrored vehicle #7 farther away than pedestrians.
        let driver = Seen { in_vehicle: true, vehicle_net_id: 7, seat_index: -1, ..passer_by(5, [60.0, 0.0, 0.0]) };
        seen.push(driver);
        // Passers-by nearer than the fighters, one beyond 120 m, one dead, one in an unmirrored car.
        seen.extend((10..=30).map(|k| passer_by(k, [1.0 + f32::from(k) * 0.1, 0.0, 0.0])));
        seen.push(passer_by(40, [AMBIENT_RANGE_M + 1.0, 0.0, 0.0]));
        seen.push(Seen { dead: true, ..passer_by(41, [2.0, 0.0, 0.0]) });
        seen.push(Seen { in_vehicle: true, vehicle_net_id: 0, ..passer_by(42, [2.0, 0.0, 0.0]) });
        // Traffic off: the fight only.
        assert_eq!(m.select([0.0; 3], &seen, false, 0.0).len(), 3);
        // Traffic on: fight first, then vehicle occupants, then passers-by.
        let list = m.select([0.0; 3], &seen, true, 150.0);
        assert_eq!(list.len(), 3 + 1 + 21);
        assert!(list[..3].iter().all(|n| n.flags & npc_flag::AMBIENT == 0), "the fight comes first");
        assert_eq!((list[3].model, list[3].vehicle_net_id, list[3].seat_index), (0xaaa0 + 5, 7, -1), "vehicle occupants rank ahead of calm pedestrians");
        assert!(list[3..].iter().all(|n| n.flags & npc_flag::AMBIENT != 0 && n.flags & npc_flag::DEAD == 0));
        assert!(!list.iter().any(|n| n.model == 0xaaa0 + 40), "beyond 120 m");
        assert!(!list.iter().any(|n| n.model == 0xaaa0 + 41 || n.model == 0xaaa0 + 42), "never dead or in an unmirrored vehicle");
        // A crowded fight (30 fighters) + 40 passers-by caps at 24 combat + 24 ambient = 48 total.
        let mut crowd: Vec<Seen> = (1..=30).map(|k| person(k, [f32::from(k), 0.0, 0.0])).collect();
        crowd.extend((50..=90).map(|k| passer_by(k, [1.0, 0.0, 0.0])));
        let list = m.select([0.0; 3], &crowd, true, 300.0);
        assert_eq!(list.len(), MAX_MIRROR_NPCS);
        assert_eq!(list.iter().filter(|n| n.flags & npc_flag::AMBIENT == 0).count(), MAX_COMBAT_NPCS);
    }

    #[test]
    fn a_guest_makes_at_most_one_passer_by_per_ambient_interval() {
        let fight = MirrorNpcSnapshot { id: 1, model: 10, ..MirrorNpcSnapshot::default() };
        let walker = MirrorNpcSnapshot { id: 2, model: 20, flags: npc_flag::AMBIENT, ..MirrorNpcSnapshot::default() };
        // Not ready: a passer-by waits, a fighter does not.
        assert_eq!(plan_mirrors(&[], false, &[walker, fight], false, &[], MAX_MIRROR_NPCS, &[]), (vec![], Some(1)));
        assert_eq!(plan_mirrors(&[], false, &[walker], false, &[], MAX_MIRROR_NPCS, &[]), (vec![], None));
        assert_eq!(plan_mirrors(&[], false, &[walker], true, &[], MAX_MIRROR_NPCS, &[]), (vec![], Some(0)));
        const { assert!(AMBIENT_EVERY_MS == 250.0) };
    }

    #[test]
    fn a_guest_keeps_its_own_people_until_mirrors_are_actually_there() {
        assert_eq!(ped_density_for(0), None, "nothing mirrored yet (or it failed): the street untouched");
        assert_eq!(ped_density_for(1), Some(0.25));
        assert_eq!(ped_density_for(2), Some(0.25));
        assert_eq!(ped_density_for(3), Some(0.25));
        assert_eq!(ped_density_for(4), Some(0.0));
        assert_eq!(ped_density_for(48), Some(0.0));
    }

    #[test]
    fn a_guest_makes_one_person_at_a_time_and_never_a_model_given_up_on() {
        let a = MirrorNpcSnapshot { id: 1, model: 10, ..MirrorNpcSnapshot::default() };
        let b = MirrorNpcSnapshot { id: 2, model: 20, ..MirrorNpcSnapshot::default() };
        // One loading: nothing more made (removals still happen).
        assert_eq!(plan_mirrors(&[(1, 10), (9, 90)], true, &[a, b], true, &[], MAX_MIRROR_NPCS, &[]), (vec![9], None));
        assert_eq!(plan_mirrors(&[(1, 10)], false, &[a, b], true, &[], MAX_MIRROR_NPCS, &[]), (vec![], Some(1)));
        // A model given up on is skipped; the next one is made.
        assert_eq!(plan_mirrors(&[], false, &[a, b], true, &[10], MAX_MIRROR_NPCS, &[]), (vec![], Some(1)));
        assert_eq!(plan_mirrors(&[], false, &[a], true, &[10], MAX_MIRROR_NPCS, &[]), (vec![], None));
        // Given up on: at the limit, once, and remembered for the session.
        let mut k = ModelStrikes::default();
        assert!(k.strike(10, 1), "one failure is enough for a person model");
        assert!(!k.strike(10, 1), "once");
        assert!(k.is_bad(10) && !k.is_bad(20));
        assert!(!k.strike(30, 2), "a vehicle model: two failures");
        assert!(k.strike(30, 2));
        assert_eq!(k.bad(), &[10, 30]);
        // Never growing without end.
        let mut k = ModelStrikes::default();
        for m in 0..200u64 {
            k.strike(m + 1, 1);
        }
        assert_eq!(k.bad().len(), MAX_BAD_MODELS);
        assert!(k.is_bad(200) && !k.is_bad(1));
    }

    #[test]
    fn the_host_keeps_the_people_it_shares_while_it_walks() {
        let mut m = HostMirror::default();
        // 60 passers-by in a ring 60..90 m away: 48 are shared.
        let ring: Vec<Seen> = (1..=60u16)
            .map(|k| {
                let a = f32::from(k) * 0.104;
                passer_by(k, [(60.0 + f32::from(k) * 0.5) * a.cos(), (60.0 + f32::from(k) * 0.5) * a.sin(), 0.0])
            })
            .collect();
        let first: Vec<u64> = m.select([0.0; 3], &ring, true, 0.0).iter().map(|n| n.model).collect();
        assert_eq!(first.len(), MAX_MIRROR_NPCS);
        // The host walks 2 m, then 6 m: the nearest would change, the list does not.
        for (step, at) in [[2.0, 0.0, 0.0], [-6.0, 3.0, 0.0]].into_iter().enumerate() {
            let again: Vec<u64> = m.select(at, &ring, true, 150.0 * (step + 1) as f64).iter().map(|n| n.model).collect();
            let mut a = first.clone();
            let mut b = again.clone();
            a.sort_unstable();
            b.sort_unstable();
            assert_eq!(a, b, "step {step}: no churn");
        }
        // One walks beyond 120 + 12 m: dropped, the nearest newcomer takes the place.
        let mut moved = ring.clone();
        let gone = moved.iter_mut().find(|s| first.contains(&s.model)).unwrap();
        gone.at = [AMBIENT_RANGE_M + STICKY_EXTRA_M + 5.0, 0.0, 0.0];
        let gone_model = gone.model;
        let list = m.select([0.0; 3], &moved, true, 600.0);
        assert!(!list.iter().any(|n| n.model == gone_model));
        assert_eq!(list.len(), MAX_MIRROR_NPCS);
        // A person in a fight already shared is kept before a nearer newcomer.
        let mut m = HostMirror::default();
        let fights: Vec<Seen> = (1..=MAX_COMBAT_NPCS as u16).map(|k| person(k, [10.0 + f32::from(k), 0.0, 0.0])).collect();
        m.select([0.0; 3], &fights, false, 0.0);
        let mut more = fights.clone();
        more.push(person(99, [1.0, 0.0, 0.0]));
        let list = m.select([0.0; 3], &more, false, 150.0);
        assert!(!list.iter().any(|n| n.model == 0xaaa0 + 99), "the shared fighters stay");
        // Cleared: nothing is sticky any more.
        m.clear(300.0);
        let list = m.select([0.0; 3], &more, false, 450.0);
        assert!(list.iter().any(|n| n.model == 0xaaa0 + 99), "after a clear, the nearest");
    }
}
