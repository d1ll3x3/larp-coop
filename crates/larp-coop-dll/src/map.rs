//! The remote players on the map, as pure logic.
//!
//! A blip made by a script command belongs to the script that ran when it
//! was made (known to that script only, gone when it ends). So one script is
//! chosen as the keeper, the one the DLL rides on most over
//! [`KEEPER_CHOICE_MS`]; blips are made, moved and removed only while riding
//! on it; one not ridden on for [`KEEPER_GONE_MS`] has ended (with its
//! blips) and another is chosen. Blip styles are named by [`name_hash`];
//! which ones the build has is found by trying [`BLIP_STYLES`] in order.
//!
//! Shared map waypoints: each remote player's waypoint is a blip of its own
//! at that place, in a style of [`WAYPOINT_BLIP_STYLES`] other than the one
//! the players' blips use, made, moved and removed on the keeper as
//! [`plan_waypoint_blips`] says. The local player's own waypoint is never
//! touched: only blips this DLL made are.
//!
//! Adapted from earlier GPL-3.0-or-later co-op implementations
//! (`name_hash`, `BLIP_STYLES`, `OnMap`, `show_on_map`; shared waypoints).

use coop_ipc::PlayerSnapshot;

use crate::walk::Vec3;

pub const KEEPER_CHOICE_MS: f64 = 3_000.0;
pub const KEEPER_GONE_MS: f64 = 20_000.0;
/// Blips are moved this often (ms).
pub const BLIPS_EVERY_MS: f64 = 250.0;
/// Styles found wanting are tried again after this long (ms).
pub const STYLES_AGAIN_MS: f64 = 60_000.0;

/// The name hash the title knows its named things by (of the name in small letters).
pub const fn name_hash(name: &str) -> u32 {
    let bytes = name.as_bytes();
    let mut hash = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        hash = hash.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
        i += 1;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash.wrapping_add(hash << 15)
}

/// Blip styles tried for the other players, the liked ones first; the last
/// is one the title's own code makes blips of.
pub const BLIP_STYLES: [(&str, u32); 14] = {
    const NAMES: [&str; 14] = [
        "BLIP_STYLE_FRIENDLY",
        "BLIP_STYLE_FRIEND",
        "BLIP_STYLE_OTHER_PLAYER",
        "BLIP_STYLE_MP_PLAYER",
        "BLIP_STYLE_PLAYER",
        "BLIP_STYLE_COMPANION",
        "BLIP_STYLE_ALLY",
        "BLIP_STYLE_NEUTRAL",
        "BLIP_STYLE_OBJECTIVE",
        "BLIP_STYLE_ENEMY",
        "BLIP_STYLE_DEBUG_GREEN",
        "BLIP_STYLE_DEBUG_BLUE",
        "BLIP_STYLE_DEBUG_YELLOW",
        "BLIP_STYLE_DEBUG_PINK",
    ];
    let mut out = [("", 0u32); 14];
    let mut i = 0;
    while i < NAMES.len() {
        out[i] = (NAMES[i], name_hash(NAMES[i]));
        i += 1;
    }
    out
};
/// Blip styles tried for the remote players' waypoints, the waypoint-like
/// ones first; one the players' blips already use is skipped, so a partner's
/// waypoint never looks like the partner.
pub const WAYPOINT_BLIP_STYLES: [(&str, u32); 5] = {
    const NAMES: [&str; 5] = [
        "BLIP_STYLE_WAYPOINT",
        "BLIP_STYLE_GANG_WAYPOINT",
        "BLIP_STYLE_OBJECTIVE",
        "BLIP_STYLE_DEBUG_YELLOW",
        "BLIP_STYLE_DEBUG_PINK",
    ];
    let mut out = [("", 0u32); 5];
    let mut i = 0;
    while i < NAMES.len() {
        out[i] = (NAMES[i], name_hash(NAMES[i]));
        i += 1;
    }
    out
};

/// The waypoint styles worth trying, in order, given the players' style.
pub fn waypoint_styles(player_style: Option<u32>) -> impl Iterator<Item = (&'static str, u32)> {
    WAYPOINT_BLIP_STYLES.into_iter().filter(move |(_, hash)| Some(*hash) != player_style)
}

/// A waypoint blip moved less than this (m, on the map) stays where it is.
pub const WAYPOINT_MOVE_M: f32 = 1.0;

/// One change to the remote players' waypoint blips.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WaypointBlip {
    /// A blip for `player`'s waypoint at `at`.
    Add { player: u8, at: Vec3 },
    /// The blip at `index` of the current ones goes to `at`.
    Move { index: usize, at: Vec3 },
    /// The blip at `index` goes (its player cleared it, or left).
    Remove { index: usize },
}

/// From the blips there are (`have`: player and place, in order) to one per
/// remote player with a waypoint (`want`). Removals come last, highest index
/// first, so the indices of the others stay right while they are applied.
pub fn plan_waypoint_blips(have: &[(u8, Vec3)], want: &[(u8, Vec3)]) -> Vec<WaypointBlip> {
    let mut out = Vec::new();
    for (index, (player, at)) in have.iter().enumerate() {
        if let Some((_, to)) = want.iter().find(|(p, _)| p == player)
            && (to[0] - at[0]).hypot(to[1] - at[1]) > WAYPOINT_MOVE_M
        {
            out.push(WaypointBlip::Move { index, at: *to });
        }
    }
    for (player, at) in want {
        if !have.iter().any(|(p, _)| p == player) && !out.iter().any(|s| matches!(s, WaypointBlip::Add { player: p, .. } if p == player)) {
            out.push(WaypointBlip::Add { player: *player, at: *at });
        }
    }
    for (index, (player, _)) in have.iter().enumerate().rev() {
        if !want.iter().any(|(p, _)| p == player) {
            out.push(WaypointBlip::Remove { index });
        }
    }
    out
}

// Two styles the title's own code names, as the reference recorded them.
const _: () = assert!(name_hash("BLIP_STYLE_DEBUG_PINK") == 0x9a7f_b0bf && name_hash("BLIP_STYLE_NORTH") == 0xa41c_8e01);

/// Where a remote player's blip goes: their vehicle's place when in one.
pub fn blip_at(state: &PlayerSnapshot) -> Vec3 {
    if state.flags & crate::vehicle::IN_VEHICLE != 0 { state.vehicle.position } else { state.position }
}

/// The choice of the script that keeps the blips.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Keeper {
    keeper: Option<u32>,
    keeper_ms: f64,
    ridden: Vec<(u32, u32)>,
    choosing_since: Option<f64>,
}

/// What [`Keeper::ride`] says about the script ridden on now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnKeeper {
    /// Not the keeper (or still choosing): leave the blips alone.
    No,
    /// The keeper. `fresh`: just chosen, the blips an earlier keeper held are gone.
    Yes { fresh: bool },
}

impl Keeper {
    pub fn keeper(&self) -> Option<u32> {
        self.keeper
    }

    pub fn ride(&mut self, script: u32, now: f64) -> OnKeeper {
        match self.keeper {
            None => {
                let since = *self.choosing_since.get_or_insert_with(|| {
                    self.ridden.clear();
                    now
                });
                match self.ridden.iter_mut().find(|(s, _)| *s == script) {
                    Some((_, times)) => *times += 1,
                    None => self.ridden.push((script, 1)),
                }
                if now - since < KEEPER_CHOICE_MS {
                    return OnKeeper::No;
                }
                self.keeper = self.ridden.iter().max_by_key(|(_, times)| *times).map(|(s, _)| *s);
                self.keeper_ms = now;
                self.choosing_since = None;
                if self.keeper == Some(script) { OnKeeper::Yes { fresh: true } } else { OnKeeper::No }
            }
            Some(k) if k != script => {
                if now - self.keeper_ms > KEEPER_GONE_MS {
                    self.keeper = None;
                }
                OnKeeper::No
            }
            Some(_) => {
                self.keeper_ms = now;
                OnKeeper::Yes { fresh: false }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_hash_as_the_title_hashes_them() {
        assert_eq!(name_hash("BLIP_STYLE_DEBUG_PINK"), 0x9a7f_b0bf);
        assert_eq!(name_hash("blip_style_debug_pink"), 0x9a7f_b0bf, "case does not matter");
        assert_eq!(name_hash("BLIP_STYLE_NORTH"), 0xa41c_8e01);
        assert_eq!(BLIP_STYLES[13], ("BLIP_STYLE_DEBUG_PINK", 0x9a7f_b0bf));
        let mut seen: Vec<u32> = BLIP_STYLES.iter().map(|s| s.1).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), BLIP_STYLES.len(), "no two styles share a hash");
    }

    #[test]
    fn the_most_ridden_script_becomes_the_keeper() {
        let mut k = Keeper::default();
        // Over 3 s, script 7 is ridden on most.
        let mut t = 0.0;
        while t < KEEPER_CHOICE_MS {
            for s in [7, 7, 9] {
                assert_eq!(k.ride(s, t), OnKeeper::No, "still choosing");
            }
            t += 100.0;
        }
        assert_eq!(k.ride(9, t), OnKeeper::No, "chosen, but this is not it");
        assert_eq!(k.keeper(), Some(7));
        assert_eq!(k.ride(7, t + 10.0), OnKeeper::Yes { fresh: false });
        assert_eq!(k.ride(9, t + 20.0), OnKeeper::No);
        // 7 ends: after 20 s without it another is chosen.
        assert_eq!(k.ride(9, t + 10.0 + KEEPER_GONE_MS + 1.0), OnKeeper::No);
        assert_eq!(k.keeper(), None);
        let start = t + 10.0 + KEEPER_GONE_MS + 2.0;
        k.ride(9, start);
        assert_eq!(k.ride(9, start + KEEPER_CHOICE_MS), OnKeeper::Yes { fresh: true });
        assert_eq!(k.keeper(), Some(9));
    }

    #[test]
    fn waypoint_styles_differ_from_the_players_style() {
        assert_eq!(WAYPOINT_BLIP_STYLES[0].0, "BLIP_STYLE_WAYPOINT");
        assert_eq!(WAYPOINT_BLIP_STYLES[4], ("BLIP_STYLE_DEBUG_PINK", 0x9a7f_b0bf));
        assert!(WAYPOINT_BLIP_STYLES.iter().all(|(n, h)| name_hash(n) == *h));
        let mut seen: Vec<u32> = WAYPOINT_BLIP_STYLES.iter().map(|s| s.1).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), WAYPOINT_BLIP_STYLES.len());
        // Players shown as objectives: their waypoints never are.
        let objective = name_hash("BLIP_STYLE_OBJECTIVE");
        let tried: Vec<&str> = waypoint_styles(Some(objective)).map(|s| s.0).collect();
        assert_eq!(tried, ["BLIP_STYLE_WAYPOINT", "BLIP_STYLE_GANG_WAYPOINT", "BLIP_STYLE_DEBUG_YELLOW", "BLIP_STYLE_DEBUG_PINK"]);
        assert_eq!(waypoint_styles(None).count(), 5);
        assert_eq!(waypoint_styles(Some(BLIP_STYLES[0].1)).count(), 5, "the liked player style is no waypoint style");
    }

    #[test]
    fn waypoint_blips_are_added_moved_and_removed_as_players_set_and_clear_them() {
        use WaypointBlip::*;
        // Nothing there, two waypoints: two blips.
        assert_eq!(
            plan_waypoint_blips(&[], &[(1, [10.0, 0.0, 0.0]), (3, [0.0, 5.0, 0.0])]),
            [Add { player: 1, at: [10.0, 0.0, 0.0] }, Add { player: 3, at: [0.0, 5.0, 0.0] }]
        );
        // Unchanged (or moved under a metre, or only in height): nothing to do.
        let have = [(1, [10.0, 0.0, 0.0]), (3, [0.0, 5.0, 0.0])];
        assert!(plan_waypoint_blips(&have, &[(1, [10.5, 0.5, 40.0]), (3, [0.0, 5.0, 0.0])]).is_empty());
        // Player 1 moved theirs, player 3 cleared theirs, player 4 set one.
        assert_eq!(
            plan_waypoint_blips(&have, &[(1, [50.0, 0.0, 0.0]), (4, [1.0, 1.0, 0.0])]),
            [Move { index: 0, at: [50.0, 0.0, 0.0] }, Add { player: 4, at: [1.0, 1.0, 0.0] }, Remove { index: 1 }]
        );
        // Everyone gone (left, bridge disconnected, blips turned off): all removed, highest index first.
        assert_eq!(plan_waypoint_blips(&have, &[]), [Remove { index: 1 }, Remove { index: 0 }]);
        // A player listed twice gets one blip.
        assert_eq!(plan_waypoint_blips(&[], &[(2, [0.0; 3]), (2, [9.0; 3])]), [Add { player: 2, at: [0.0; 3] }]);
    }

    #[test]
    fn a_blip_follows_the_vehicle_when_in_one() {
        let mut s = PlayerSnapshot { position: [1.0, 2.0, 3.0], ..PlayerSnapshot::default() };
        assert_eq!(blip_at(&s), [1.0, 2.0, 3.0]);
        s.flags = crate::vehicle::IN_VEHICLE;
        s.vehicle.position = [9.0, 9.0, 9.0];
        assert_eq!(blip_at(&s), [9.0, 9.0, 9.0]);
    }
}
