//! The two protagonists: never two of the same one on screen.
//!
//! The title keeps the protagonist the player is not playing in the world as
//! a companion NPC (`GET_SECONDARY_PLAYER_PED`). When a remote player plays
//! that protagonist, their stand-in and the NPC would be the same person
//! twice. [`SecondaryDedup`] parks the NPC for as long as that lasts: its
//! place is saved once, it is frozen and put under the map (z = [`PARK_Z`],
//! as the game itself parks a protagonist out of play), and it is put back
//! (unfrozen, at its saved place, or beside the player if that is now far
//! away) the moment the reason ends: the stand-in leaves, stand-ins are
//! turned off, the bridge goes, the game makes another NPC the secondary,
//! or the player switches to the parked character. If the game moves the
//! parked NPC back into play itself (a mission, a cutscene), it is let go
//! and left alone, longer each time ([`RECLAIM_BACKOFF_MS`]: 20 s, 60 s,
//! 180 s): the game always wins.
//!
//! Only an NPC the player could actually see is parked ([`eligible_to_park`]):
//! within [`DEDUP_NEAR_M`] of the player, on the map, not in the game's own
//! holding area. The first live run (2026-12-06) showed why: the title keeps
//! the protagonist out of play at `[4000, 4000, 2500]` / `[4000, 4000, 20]`,
//! km away from the player; parking it there made the game's script put it
//! back 250 ms later, every 20 s for the whole session.
//!
//! The two protagonists are called *primary* (role 1) and *secondary* (role
//! 2) here and known by their model keys in build 1.0.2.1 ([`MODEL_PRIMARY`],
//! [`MODEL_SECONDARY`], read live in that run).
//!
//! Nothing here switches the player's character: that is the game's own
//! (its character wheel); a switch shows up as a new local model and the
//! stand-ins and the parking follow it ([`RoleWatch`] logs both models).

use crate::native::Entity;
use crate::walk::{Vec3, far, secondary_in_play};

/// Where a parked NPC is put (below any ground of the map).
pub const PARK_Z: f32 = -250.0;
/// A saved place farther than this from the player is not used on restore:
/// the NPC is put beside the player instead.
pub const RESTORE_NEAR_M: f32 = 300.0;
/// How far beside the player a restored NPC is put (m).
pub const RESTORE_BESIDE_M: f32 = 2.5;
/// After the game reclaims a parked NPC, no parking for this long (ms):
/// the first time, the second, and from the third on.
pub const RECLAIM_BACKOFF_MS: [f64; 3] = [20_000.0, 60_000.0, 180_000.0];
/// Only an NPC within this distance of the player is parked (m).
pub const DEDUP_NEAR_M: f32 = 250.0;
/// Above this height an NPC is not where a player could be (m).
pub const PLAY_MAX_Z: f32 = 1500.0;
pub const PLAY_MIN_Z: f32 = -100.0;
/// Where the game itself holds a protagonist out of play (x, y), and how
/// near to it counts as "there" (m).
pub const HOLDING_AREA: [f32; 2] = [4000.0, 4000.0];
pub const HOLDING_AREA_M: f32 = 100.0;

/// The model keys of the two protagonists in build 1.0.2.1 (seen live:
/// the local player as the primary, `GET_SECONDARY_PLAYER_PED` as the secondary).
pub const MODEL_PRIMARY: u64 = 0xfbf1_dae4_1545_b75d;
pub const MODEL_SECONDARY: u64 = 0x6b13_b6b4_3f95_9856;

/// The known model of a role (0 for `Any` or an unknown byte).
pub fn known_model_for_role(role: u8) -> u64 {
    match role {
        ROLE_PRIMARY => MODEL_PRIMARY,
        ROLE_SECONDARY => MODEL_SECONDARY,
        _ => 0,
    }
}

/// The role a model is known to be.
pub fn known_role_for_model(model: u64) -> Option<u8> {
    match model {
        MODEL_PRIMARY => Some(ROLE_PRIMARY),
        MODEL_SECONDARY => Some(ROLE_SECONDARY),
        _ => None,
    }
}

pub fn role_name(role: u8) -> &'static str {
    match role {
        ROLE_PRIMARY => "primary",
        ROLE_SECONDARY => "secondary",
        ROLE_ANY => "any",
        _ => "?",
    }
}

/// `primary protagonist (0x...)`, `secondary protagonist (0x...)` or `unknown character 0x...`, for the log.
pub fn character_name(model: u64) -> String {
    match known_role_for_model(model) {
        Some(r) => format!("{} protagonist ({model:#x})", role_name(r)),
        None => format!("unknown character {model:#x}"),
    }
}

/// The player was assigned one protagonist but plays the other (by model).
pub fn role_mismatch(local_role: u8, local_model: u64) -> bool {
    local_role != ROLE_ANY && known_role_for_model(local_model).is_some_and(|r| r != local_role)
}

/// Whether an NPC at `at` may be parked with the player at `me`: the player
/// is known, the NPC is within [`DEDUP_NEAR_M`], at a playable height, and
/// not in the game's own holding area.
pub fn eligible_to_park(at: Vec3, me: Option<Vec3>) -> bool {
    let Some(me) = me else { return false };
    let in_holding = (at[0] - HOLDING_AREA[0]).hypot(at[1] - HOLDING_AREA[1]) < HOLDING_AREA_M;
    at.iter().all(|c| c.is_finite())
        && secondary_in_play(at[2])
        && (PLAY_MIN_Z..=PLAY_MAX_Z).contains(&at[2])
        && !in_holding
        && far(at, me) <= DEDUP_NEAR_M
}

/// What [`SecondaryDedup`] needs of the title.
pub trait PedWorld {
    /// `GET_SECONDARY_PLAYER_PED()`.
    fn secondary(&mut self) -> Option<Entity>;
    fn exists(&mut self, id: Entity) -> bool;
    fn dead(&mut self, id: Entity) -> bool;
    fn coords(&mut self, id: Entity) -> Option<Vec3>;
    fn freeze(&mut self, id: Entity, frozen: bool);
    fn place(&mut self, id: Entity, at: Vec3);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Parked {
    pub id: Entity,
    pub saved: Vec3,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DedupEvent {
    Nothing,
    Parked { id: Entity, saved: Vec3 },
    Restored { id: Entity, to: Vec3 },
    /// The parked NPC no longer exists (the game removed it).
    Vanished { id: Entity },
    /// The game moved it back into play: let go, not parked again for a while.
    Reclaimed { id: Entity },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SecondaryDedup {
    parked: Option<Parked>,
    cooldown_until: f64,
    /// How many times in a row the game took the NPC back (backoff step).
    reclaims: usize,
}

/// Where a parked NPC goes back to.
pub fn restore_to(saved: Vec3, me: Option<Vec3>) -> Vec3 {
    match me {
        Some(p) if far(saved, p) > RESTORE_NEAR_M => [p[0] + RESTORE_BESIDE_M, p[1], p[2]],
        _ => saved,
    }
}

impl SecondaryDedup {
    pub fn parked(&self) -> Option<Parked> {
        self.parked
    }

    pub fn is_parked(&self) -> bool {
        self.parked.is_some()
    }

    /// The pause after the game's latest reclaim (0 if none).
    pub fn backoff_ms(&self) -> f64 {
        match self.reclaims {
            0 => 0.0,
            n => RECLAIM_BACKOFF_MS[(n - 1).min(RECLAIM_BACKOFF_MS.len() - 1)],
        }
    }

    fn restore(&mut self, w: &mut impl PedWorld, me_pos: Option<Vec3>) -> DedupEvent {
        let Some(p) = self.parked.take() else { return DedupEvent::Nothing };
        if !w.exists(p.id) {
            return DedupEvent::Vanished { id: p.id };
        }
        let to = restore_to(p.saved, me_pos);
        w.place(p.id, to);
        w.freeze(p.id, false);
        DedupEvent::Restored { id: p.id, to }
    }

    /// Puts everything back now (the DLL's session ends).
    pub fn release(&mut self, w: &mut impl PedWorld, me_pos: Option<Vec3>) -> DedupEvent {
        self.restore(w, me_pos)
    }

    /// One step. `want`: a remote player plays the other protagonist now
    /// (and dedup is on); `me`: the local player.
    pub fn step(&mut self, w: &mut impl PedWorld, want: bool, me: Entity, me_pos: Option<Vec3>, now: f64) -> DedupEvent {
        if let Some(p) = self.parked {
            if !w.exists(p.id) {
                self.parked = None;
                return DedupEvent::Vanished { id: p.id };
            }
            // The player switched into the parked character, the reason
            // ended, or the game has another secondary now: put it back.
            if p.id == me || !want || w.secondary().is_some_and(|s| s != p.id) {
                return self.restore(w, me_pos);
            }
            // The game moved it back into play itself: it wins.
            if w.coords(p.id).is_some_and(|c| c[2] > PARK_Z + 50.0) {
                self.parked = None;
                w.freeze(p.id, false);
                self.reclaims += 1;
                self.cooldown_until = now + self.backoff_ms();
                return DedupEvent::Reclaimed { id: p.id };
            }
            return DedupEvent::Nothing;
        }
        if !want {
            // The reason is gone (the remote player left, dedup was turned
            // off): the next time starts from the shortest pause again.
            self.reclaims = 0;
            self.cooldown_until = 0.0;
            return DedupEvent::Nothing;
        }
        if now < self.cooldown_until {
            return DedupEvent::Nothing;
        }
        let Some(other) = w.secondary().filter(|o| *o != me && *o != [0, 0]) else {
            return DedupEvent::Nothing;
        };
        if !w.exists(other) || w.dead(other) {
            return DedupEvent::Nothing;
        }
        // Far away, off the map or in the game's own holding area: nobody
        // sees two of them, and the game owns that place. Never touched.
        let Some(saved) = w.coords(other).filter(|c| eligible_to_park(*c, me_pos)) else {
            return DedupEvent::Nothing;
        };
        w.freeze(other, true);
        w.place(other, [saved[0], saved[1], PARK_Z]);
        self.parked = Some(Parked { id: other, saved });
        DedupEvent::Parked { id: other, saved }
    }
}

/// `Protagonist` bytes of the IPC.
pub const ROLE_ANY: u8 = 0;
pub const ROLE_PRIMARY: u8 = 1;
pub const ROLE_SECONDARY: u8 = 2;

pub fn complement(role: u8) -> u8 {
    match role {
        ROLE_PRIMARY => ROLE_SECONDARY,
        ROLE_SECONDARY => ROLE_PRIMARY,
        other => other,
    }
}

/// One remote player's stand-in, as dedup sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StandIn {
    pub role: u8,
    pub model: u64,
    /// The stand-in is in the world now.
    pub here: bool,
}

/// Whether the other protagonist's NPC must be parked: dedup is on and a
/// stand-in in the world plays the other protagonist (by role, or by being
/// made as the NPC's own model).
pub fn should_dedup(enabled: bool, local_role: u8, stand_ins: &[StandIn], secondary_model: Option<u64>) -> bool {
    enabled
        && stand_ins.iter().any(|s| {
            s.here
                && ((local_role != ROLE_ANY && s.role == complement(local_role) && s.role != ROLE_ANY)
                    || secondary_model.is_some_and(|m| m != 0 && m == s.model))
        })
}

/// Whether something about the protagonists is off: a remote player plays
/// the same protagonist as this one (same role, or same character model),
/// or this player plays the other protagonist than the one assigned.
pub fn role_warning(local_role: u8, local_model: u64, remotes: &[(u8, u64)]) -> bool {
    role_mismatch(local_role, local_model)
        || remotes.iter().any(|(role, model)| (local_role != ROLE_ANY && *role == local_role) || (local_model != 0 && *model == local_model))
}

/// What reading a person's outfit found (`win/rt.rs::outfit_probe`), for
/// a one-line diagnosis in the log. The reading follows
/// the person-making recipe of build 1.0.2.1: the MetaPed component record of
/// the entity's number, its layer count at +0x154, the first layer of the
/// stack at +0x158, the layer's kind (low nibble at +0x3e8; 3 is "no named
/// outfit": clothes built from layers) and its outfit name hash at +0x3e0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutfitProbe {
    /// A named outfit (its hash).
    Named(u32),
    /// Clothes put together from layers, no outfit name (kind 3).
    Layered,
    /// A named-outfit layer whose name hash is 0.
    NamedZero,
    NoLayers,
    /// The MetaPed component lookup gave nothing (not a MetaPed person?).
    NoComp,
    /// The outfit lookup function was not found in this build.
    NoSite,
    /// A pointer on the way could not be read (which one).
    Unreadable(&'static str),
}

impl OutfitProbe {
    /// The outfit hash the protocol carries (0: none / not known).
    pub fn outfit(self) -> u32 {
        match self {
            OutfitProbe::Named(o) => o,
            _ => 0,
        }
    }

    pub fn describe(self) -> String {
        match self {
            OutfitProbe::Named(o) => format!("named {o:#x}"),
            OutfitProbe::Layered => "layered (kind=3, no outfit name; stand-ins get PickOutfit's choice)".into(),
            OutfitProbe::NamedZero => "named layer with hash 0".into(),
            OutfitProbe::NoLayers => "no layers".into(),
            OutfitProbe::NoComp => "no MetaPed component".into(),
            OutfitProbe::NoSite => "outfit lookup not in this build".into(),
            OutfitProbe::Unreadable(what) => format!("unreadable {what}"),
        }
    }
}

/// The outfit probe from what was read along the way (`None`: not readable).
pub fn classify_outfit(comp: Option<usize>, layers: Option<u32>, first_layer: Option<usize>, kind: Option<u8>, name: Option<u32>) -> OutfitProbe {
    let Some(comp) = comp else { return OutfitProbe::NoComp };
    if comp < 0x1_0000 {
        return OutfitProbe::NoComp;
    }
    let Some(layers) = layers else { return OutfitProbe::Unreadable("layer count") };
    if layers == 0 {
        return OutfitProbe::NoLayers;
    }
    if first_layer.is_none_or(|l| l < 0x1_0000) {
        return OutfitProbe::Unreadable("first layer");
    }
    let Some(kind) = kind else { return OutfitProbe::Unreadable("layer kind") };
    if kind & 0x0f == 3 {
        return OutfitProbe::Layered;
    }
    match name {
        None => OutfitProbe::Unreadable("outfit name"),
        Some(0) => OutfitProbe::NamedZero,
        Some(n) => OutfitProbe::Named(n),
    }
}

/// Notices changes of the local and secondary characters (for the log).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RoleWatch {
    local: Option<(u64, u32)>,
    secondary: Option<Option<(u64, u32)>>,
}

impl RoleWatch {
    /// `Some(previous)` when the local character changed.
    pub fn local(&mut self, now: (u64, u32)) -> Option<Option<(u64, u32)>> {
        if now.0 == 0 || self.local == Some(now) {
            return None;
        }
        Some(self.local.replace(now))
    }

    /// `Some(previous)` when the secondary changed (appeared, left, another).
    pub fn secondary(&mut self, now: Option<(u64, u32)>) -> Option<Option<(u64, u32)>> {
        if self.secondary == Some(now) {
            return None;
        }
        Some(self.secondary.replace(now).flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Entity = [1, 0];
    const OTHER: Entity = [2, 0];

    #[derive(Default)]
    struct World {
        secondary: Option<Entity>,
        alive: Vec<Entity>,
        dead: Vec<Entity>,
        at: Vec<(Entity, Vec3)>,
        frozen: Vec<Entity>,
    }

    impl World {
        fn with_other_at(at: Vec3) -> World {
            World { secondary: Some(OTHER), alive: vec![ME, OTHER], at: vec![(OTHER, at), (ME, [0.0; 3])], ..World::default() }
        }
        fn pos(&self, id: Entity) -> Vec3 {
            self.at.iter().find(|(e, _)| *e == id).map(|(_, p)| *p).unwrap()
        }
    }

    impl PedWorld for World {
        fn secondary(&mut self) -> Option<Entity> {
            self.secondary
        }
        fn exists(&mut self, id: Entity) -> bool {
            self.alive.contains(&id)
        }
        fn dead(&mut self, id: Entity) -> bool {
            self.dead.contains(&id)
        }
        fn coords(&mut self, id: Entity) -> Option<Vec3> {
            self.at.iter().find(|(e, _)| *e == id).map(|(_, p)| *p)
        }
        fn freeze(&mut self, id: Entity, frozen: bool) {
            self.frozen.retain(|e| *e != id);
            if frozen {
                self.frozen.push(id);
            }
        }
        fn place(&mut self, id: Entity, at: Vec3) {
            self.at.retain(|(e, _)| *e != id);
            self.at.push((id, at));
        }
    }

    #[test]
    fn the_npc_is_parked_while_wanted_and_restored_exactly_after() {
        let mut w = World::with_other_at([100.0, 50.0, 30.0]);
        let mut d = SecondaryDedup::default();
        assert_eq!(d.step(&mut w, false, ME, Some([0.0; 3]), 0.0), DedupEvent::Nothing, "not wanted: untouched");
        assert_eq!(w.pos(OTHER), [100.0, 50.0, 30.0]);
        let e = d.step(&mut w, true, ME, Some([0.0; 3]), 10.0);
        assert_eq!(e, DedupEvent::Parked { id: OTHER, saved: [100.0, 50.0, 30.0] });
        assert_eq!(w.pos(OTHER), [100.0, 50.0, PARK_Z]);
        assert!(w.frozen.contains(&OTHER));
        assert!(d.is_parked());
        // Staying wanted: nothing more is done (saved once).
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), 20.0), DedupEvent::Nothing);
        // The stand-in goes: restored where she was, unfrozen.
        let e = d.step(&mut w, false, ME, Some([0.0; 3]), 30.0);
        assert_eq!(e, DedupEvent::Restored { id: OTHER, to: [100.0, 50.0, 30.0] });
        assert_eq!(w.pos(OTHER), [100.0, 50.0, 30.0]);
        assert!(w.frozen.is_empty());
        assert!(!d.is_parked());
    }

    #[test]
    fn a_far_saved_place_restores_beside_the_player() {
        let mut w = World::with_other_at([100.0, 0.0, 30.0]);
        let mut d = SecondaryDedup::default();
        d.step(&mut w, true, ME, Some([0.0; 3]), 0.0);
        let me = [2000.0, 0.0, 10.0];
        assert_eq!(d.release(&mut w, Some(me)), DedupEvent::Restored { id: OTHER, to: [2002.5, 0.0, 10.0] });
        assert_eq!(restore_to([1.0, 1.0, 1.0], None), [1.0, 1.0, 1.0]);
        assert_eq!(restore_to([1.0, 1.0, 1.0], Some([0.0; 3])), [1.0, 1.0, 1.0]);
    }

    #[test]
    fn switching_into_the_parked_character_puts_it_back_at_once() {
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        let mut d = SecondaryDedup::default();
        d.step(&mut w, true, ME, Some([0.0; 3]), 0.0);
        // The game's character wheel: the player is now the parked character.
        let e = d.step(&mut w, true, OTHER, Some([5.0, 5.0, PARK_Z]), 10.0);
        assert!(matches!(e, DedupEvent::Restored { id: OTHER, .. }), "{e:?}");
        assert!(w.frozen.is_empty(), "the player is never left frozen under the map");
        assert_eq!(w.pos(OTHER), [5.0, 5.0, 5.0]);
    }

    #[test]
    fn a_new_secondary_restores_the_old_one_first() {
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        let mut d = SecondaryDedup::default();
        d.step(&mut w, true, ME, Some([0.0; 3]), 0.0);
        w.secondary = Some([9, 0]);
        w.alive.push([9, 0]);
        w.at.push(([9, 0], [1.0, 1.0, 1.0]));
        assert!(matches!(d.step(&mut w, true, ME, Some([0.0; 3]), 10.0), DedupEvent::Restored { id: OTHER, .. }));
        assert!(matches!(d.step(&mut w, true, ME, Some([0.0; 3]), 20.0), DedupEvent::Parked { id: [9, 0], .. }));
    }

    #[test]
    fn the_game_wins_when_it_takes_the_npc_back_with_a_growing_pause() {
        let near = Some([0.0f32; 3]);
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        let mut d = SecondaryDedup::default();
        let mut t = 0.0;
        for (round, pause) in RECLAIM_BACKOFF_MS.iter().chain(std::iter::once(&RECLAIM_BACKOFF_MS[2])).enumerate() {
            assert!(matches!(d.step(&mut w, true, ME, near, t), DedupEvent::Parked { .. }), "round {round}");
            // A mission puts her back into play.
            w.place(OTHER, [7.0, 7.0, 7.0]);
            t += 250.0;
            assert_eq!(d.step(&mut w, true, ME, near, t), DedupEvent::Reclaimed { id: OTHER });
            assert!(w.frozen.is_empty());
            assert_eq!(w.pos(OTHER), [7.0, 7.0, 7.0], "left where the game put her");
            assert_eq!(d.backoff_ms(), *pause, "round {round}: 20 s, 60 s, then 180 s");
            assert_eq!(d.step(&mut w, true, ME, near, t + pause - 1.0), DedupEvent::Nothing, "still pausing");
            t += pause;
        }
        // The remote player leaves: the pause starts over from the shortest.
        assert_eq!(d.step(&mut w, false, ME, near, t), DedupEvent::Nothing);
        assert_eq!(d.backoff_ms(), 0.0);
        assert!(matches!(d.step(&mut w, true, ME, near, t + 1.0), DedupEvent::Parked { .. }));
        w.place(OTHER, [7.0, 7.0, 7.0]);
        d.step(&mut w, true, ME, near, t + 2.0);
        assert_eq!(d.backoff_ms(), RECLAIM_BACKOFF_MS[0]);
        // Removed by the game while parked.
        d.step(&mut w, true, ME, near, t + 1e9);
        w.alive.retain(|e| *e != OTHER);
        assert_eq!(d.step(&mut w, true, ME, near, t + 2e9), DedupEvent::Vanished { id: OTHER });
        assert!(!d.is_parked());
    }

    #[test]
    fn the_games_own_holding_area_is_never_touched_as_in_the_first_live_run() {
        // 2026-12-06, larp.exe under Proton: the player near the origin, the
        // other protagonist held by the game at [4000, 4000, 2500], then at [4000, 4000, 20].
        let me = Some([0.0, 0.0, 10.0]);
        for held in [[4000.0, 4000.0, 2500.0], [4000.0, 4000.0, 20.0]] {
            let mut w = World::with_other_at(held);
            let mut d = SecondaryDedup::default();
            for t in 0..200 {
                assert_eq!(d.step(&mut w, true, ME, me, f64::from(t) * 250.0), DedupEvent::Nothing, "{held:?}");
            }
            assert_eq!(w.pos(OTHER), held, "not moved");
            assert!(w.frozen.is_empty(), "not frozen");
            assert!(!d.is_parked());
        }
        // Even with the player standing right there, the holding area is the game's.
        let mut w = World::with_other_at([4000.0, 4000.0, 20.0]);
        assert_eq!(SecondaryDedup::default().step(&mut w, true, ME, Some([3990.0, 4000.0, 20.0]), 0.0), DedupEvent::Nothing);
    }

    #[test]
    fn only_an_npc_near_the_player_is_parked() {
        let me = Some([100.0, 100.0, 20.0]);
        assert!(eligible_to_park([150.0, 120.0, 22.0], me));
        assert!(eligible_to_park([100.0, 100.0 + DEDUP_NEAR_M - 1.0, 20.0], me));
        assert!(!eligible_to_park([100.0, 100.0 + DEDUP_NEAR_M + 1.0, 20.0], me), "too far");
        assert!(!eligible_to_park([150.0, 120.0, 22.0], None), "player unknown");
        assert!(!eligible_to_park([150.0, 120.0, 1600.0], Some([150.0, 120.0, 1500.0])), "above the playable height");
        assert!(!eligible_to_park([150.0, 120.0, -150.0], Some([150.0, 120.0, -100.0])), "below the map");
        assert!(!eligible_to_park([4010.0, 3990.0, 20.0], Some([4010.0, 3990.0, 20.0])), "holding area");
        assert!(!eligible_to_park([f32::NAN, 0.0, 0.0], me));
        // Near: parked, then put back exactly.
        let mut w = World::with_other_at([150.0, 120.0, 22.0]);
        let mut d = SecondaryDedup::default();
        assert!(matches!(d.step(&mut w, true, ME, me, 0.0), DedupEvent::Parked { .. }));
        assert_eq!(w.pos(OTHER), [150.0, 120.0, PARK_Z]);
        assert!(matches!(d.step(&mut w, false, ME, me, 250.0), DedupEvent::Restored { to: [150.0, 120.0, 22.0], .. }));
        assert!(w.frozen.is_empty());
    }

    #[test]
    fn outfit_readings_are_classified_for_the_log() {
        let comp = Some(0x7000_0000usize);
        let layer = Some(0x7100_0000usize);
        assert_eq!(classify_outfit(comp, Some(2), layer, Some(0x21), Some(0xabcd)), OutfitProbe::Named(0xabcd));
        assert_eq!(classify_outfit(comp, Some(2), layer, Some(0x13), Some(0xabcd)), OutfitProbe::Layered, "kind 3 in the low nibble");
        assert_eq!(classify_outfit(comp, Some(2), layer, Some(1), Some(0)), OutfitProbe::NamedZero);
        assert_eq!(classify_outfit(comp, Some(0), layer, Some(1), Some(5)), OutfitProbe::NoLayers);
        assert_eq!(classify_outfit(None, None, None, None, None), OutfitProbe::NoComp);
        assert_eq!(classify_outfit(Some(0x10), Some(1), layer, Some(1), Some(5)), OutfitProbe::NoComp);
        assert_eq!(classify_outfit(comp, None, None, None, None), OutfitProbe::Unreadable("layer count"));
        assert_eq!(classify_outfit(comp, Some(1), None, None, None), OutfitProbe::Unreadable("first layer"));
        assert_eq!(classify_outfit(comp, Some(1), layer, None, None), OutfitProbe::Unreadable("layer kind"));
        assert_eq!(OutfitProbe::Named(9).outfit(), 9);
        assert_eq!(OutfitProbe::Layered.outfit(), 0, "the live run's outfit 0x0 is one of these");
        assert!(OutfitProbe::Layered.describe().contains("kind=3"));
    }

    #[test]
    fn the_two_protagonists_are_known_by_their_models() {
        assert_eq!(known_model_for_role(ROLE_PRIMARY), 0xfbf1_dae4_1545_b75d);
        assert_eq!(known_model_for_role(ROLE_SECONDARY), 0x6b13_b6b4_3f95_9856);
        assert_eq!(known_model_for_role(ROLE_ANY), 0);
        assert_eq!(known_role_for_model(MODEL_PRIMARY), Some(ROLE_PRIMARY));
        assert_eq!(known_role_for_model(MODEL_SECONDARY), Some(ROLE_SECONDARY));
        assert_eq!(known_role_for_model(0x1234), None);
        assert_eq!(character_name(MODEL_SECONDARY), "secondary protagonist (0x6b13b6b43f959856)");
        assert_eq!(character_name(7), "unknown character 0x7");
        // Assigned the secondary but playing the primary (or the reverse) is a mismatch.
        assert!(role_mismatch(ROLE_SECONDARY, MODEL_PRIMARY));
        assert!(role_mismatch(ROLE_PRIMARY, MODEL_SECONDARY));
        assert!(!role_mismatch(ROLE_PRIMARY, MODEL_PRIMARY));
        assert!(!role_mismatch(ROLE_ANY, MODEL_PRIMARY));
        assert!(!role_mismatch(ROLE_SECONDARY, 0x1234), "an unknown model is not judged");
        assert!(role_warning(ROLE_SECONDARY, MODEL_PRIMARY, &[]), "the mismatch raises the warning");
        assert!(!role_warning(ROLE_PRIMARY, MODEL_PRIMARY, &[(ROLE_SECONDARY, MODEL_SECONDARY)]), "the live run's case: all as it should be");
    }

    #[test]
    fn nothing_is_parked_that_is_out_of_play_dead_or_the_player() {
        let mut d = SecondaryDedup::default();
        let mut w = World::with_other_at([5.0, 5.0, -180.0]);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), 0.0), DedupEvent::Nothing, "already parked by the game");
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        w.dead.push(OTHER);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), 0.0), DedupEvent::Nothing, "dead");
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        w.secondary = Some(ME);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), 0.0), DedupEvent::Nothing, "the player");
        w.secondary = None;
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), 0.0), DedupEvent::Nothing, "none");
        assert_eq!(d.release(&mut w, None), DedupEvent::Nothing);
    }

    #[test]
    fn dedup_is_wanted_only_for_a_stand_in_of_the_other_protagonist() {
        let secondary_here = StandIn { role: ROLE_SECONDARY, model: 0x11, here: true };
        assert!(should_dedup(true, ROLE_PRIMARY, &[secondary_here], None));
        assert!(!should_dedup(false, ROLE_PRIMARY, &[secondary_here], None), "turned off");
        assert!(!should_dedup(true, ROLE_PRIMARY, &[StandIn { here: false, ..secondary_here }], None), "not made yet");
        assert!(!should_dedup(true, ROLE_SECONDARY, &[secondary_here], None), "same role: not the NPC's");
        // A bot made as the NPC's own model counts whatever its role.
        let bot = StandIn { role: ROLE_ANY, model: 0x22, here: true };
        assert!(should_dedup(true, ROLE_ANY, &[bot], Some(0x22)));
        assert!(!should_dedup(true, ROLE_ANY, &[bot], Some(0x33)));
        assert!(!should_dedup(true, ROLE_ANY, &[bot], Some(0)));
        assert_eq!(complement(ROLE_PRIMARY), ROLE_SECONDARY);
        assert_eq!(complement(ROLE_ANY), ROLE_ANY);
    }

    #[test]
    fn same_role_or_model_is_warned_and_changes_are_noticed() {
        assert!(role_warning(ROLE_SECONDARY, 5, &[(ROLE_SECONDARY, 9)]));
        assert!(role_warning(ROLE_PRIMARY, 5, &[(ROLE_SECONDARY, 5)]));
        assert!(!role_warning(ROLE_PRIMARY, 5, &[(ROLE_SECONDARY, 9)]));
        assert!(!role_warning(ROLE_ANY, 0, &[(ROLE_ANY, 0)]));
        let mut w = RoleWatch::default();
        assert_eq!(w.local((0, 0)), None, "unknown model is not a change");
        assert_eq!(w.local((5, 1)), Some(None));
        assert_eq!(w.local((5, 1)), None);
        assert_eq!(w.local((6, 1)), Some(Some((5, 1))));
        assert_eq!(w.secondary(None), Some(None));
        assert_eq!(w.secondary(None), None);
        assert_eq!(w.secondary(Some((7, 2))), Some(None));
        assert_eq!(w.secondary(Some((7, 2))), None);
        assert_eq!(w.secondary(None), Some(Some((7, 2))));
    }
}
