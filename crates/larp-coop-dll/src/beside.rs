//! A joining player is put beside the host once, at the start of the
//! session, without ever falling through a world not loaded yet: frozen at
//! the new place, held at least [`HELD_AT_LEAST_MS`] until the collision
//! around them is loaded and the ground under the spot is found (at most
//! [`HELD_AT_MOST_MS`]), then put on that ground and let go. Nothing is done
//! if they are already within [`NEAR_ALREADY_M`], in a vehicle, or dead;
//! waiting for the host is given up after [`GIVEN_UP_MS`].
//!
//! The camera never jerks at the start: nothing is done before the player
//! is [`ready`] (the world settled, the gameplay camera showing, no
//! character switch under way nor about to start, and
//! [`POST_SWITCH_SETTLE_MS`] after one ended), so the automatic character
//! switch always comes first and its camera blend is never fought; the
//! player keeps the heading they have (the camera stays behind them) and is
//! let go [`RELEASE_LIFT_M`] above the ground found, not dropped a metre.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation
//! (`Beside`, `go_beside_the_host`, `ground_under`).

use crate::walk::Vec3;

pub const BESIDE_M: f32 = 5.0;
pub const BESIDE_CLEAR_M: f32 = 2.0;
pub const BESIDE_SPOTS: u8 = 12;
pub const NEAR_ALREADY_M: f32 = 30.0;
/// Maximum vertical separation (m) that still counts as "already beside" the
/// host: two players at the same XY on different floors (e.g. 2.8 m apart)
/// still need to be moved to the host's floor.
pub const NEAR_ALREADY_Z_M: f32 = 2.0;
pub const HELD_AT_LEAST_MS: f64 = 1_500.0;
pub const HELD_AT_MOST_MS: f64 = 12_000.0;
pub const GIVEN_UP_MS: f64 = 90_000.0;
/// After a character switch (or a switch back) ended, this long (ms) before
/// the player is moved: the switch's camera blend is over by then.
pub const POST_SWITCH_SETTLE_MS: f64 = 1_000.0;
/// A character switch that should start but does not (its model never
/// loads, the title refuses it) is waited for this long (ms) after the world
/// settled, then the player is moved anyway.
pub const SWITCH_WAIT_MS: f64 = 20_000.0;
/// Let go this high above the ground found (m): no drop, no camera bounce.
pub const RELEASE_LIFT_M: f32 = 0.05;

/// What the player must be before they are moved beside the host.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Readiness {
    /// The world around them settled (loaded and playable for a moment).
    pub world_settled: bool,
    /// Since when it settled (ms).
    pub settled_ms: f64,
    /// The gameplay camera is the one rendering (no loading screen, no cutscene camera).
    pub gameplay_cam: bool,
    /// The title's own character switch (and its camera) is under way.
    pub player_switching: bool,
    /// The automatic character switch is loading its model, or should start.
    pub role_switch_loading: bool,
    pub role_switch_wanted: bool,
    /// When the last character switch (or switch back) ended (ms).
    pub last_switch_ms: Option<f64>,
}

/// Whether the player may be moved beside the host now (see [`Readiness`]).
pub fn ready(r: &Readiness, now: f64) -> bool {
    r.world_settled
        && r.gameplay_cam
        && !r.player_switching
        && !r.role_switch_loading
        && !(r.role_switch_wanted && now - r.settled_ms < SWITCH_WAIT_MS)
        && r.last_switch_ms.is_none_or(|t| now - t >= POST_SWITCH_SETTLE_MS)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Beside {
    NotYet { since_ms: Option<f64> },
    /// `heading`: the player's own when they were taken (kept to the end).
    Held { to: Vec3, since_ms: f64, tried: u8, heading: f32 },
    Done,
}

impl Default for Beside {
    fn default() -> Beside {
        Beside::NotYet { since_ms: None }
    }
}

/// What to do now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BesideAction {
    Nothing,
    /// Freeze the player and put them at `to`, facing `heading` (their own).
    FreezeAndPlace { to: Vec3, heading: f32, apart_m: f32 },
    /// The held spot was occupied (e.g. a vehicle); move to the next free spot around the host.
    Relocate { to: Vec3, heading: f32, tried: u8 },
    /// Put them on the ground at `ground` (if found) at `to`, facing
    /// `heading` (their own), then unfreeze.
    Release { to: Vec3, ground: Option<f32>, heading: f32 },
}

/// Where a released player is put: [`RELEASE_LIFT_M`] above the ground
/// found, or (none found) where they were held.
pub fn release_at(to: Vec3, ground: Option<f32>) -> Vec3 {
    match ground {
        Some(z) => [to[0], to[1], z + RELEASE_LIFT_M],
        None => to,
    }
}

/// The local player as Beside needs them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Me {
    pub at: Vec3,
    /// Their heading now (kept: the camera stays where it is behind them).
    pub heading: f32,
    /// In a vehicle or dead: not moved.
    pub busy: bool,
}

/// The spot beside the host: `tried = 0` is 5 m to their right; 1..4 go
/// around them at 5 m; 4..8 at 8 m; 8..12 at 11 m.
pub fn beside_spot(host: Vec3, heading: f32, tried: u8) -> Vec3 {
    let ring = f32::from(tried / 4);
    let dist = BESIDE_M + 3.0 * ring;
    let angle = heading + f32::from(tried % 4) * std::f32::consts::FRAC_PI_2 + ring * std::f32::consts::FRAC_PI_4;
    [host[0] + dist * angle.cos(), host[1] + dist * angle.sin(), host[2] + 1.0]
}

/// The free spots tried around the host after a cutscene, in order: `behind_m`
/// behind them (a little above), then every [`beside_spot`].
pub fn candidate_spots(host: Vec3, heading: f32, behind_m: f32) -> Vec<Vec3> {
    // Forward is (-sin, cos) for a heading of 0 north, counter-clockwise.
    let behind = [host[0] + behind_m * heading.sin(), host[1] - behind_m * heading.cos(), host[2] + 1.0];
    std::iter::once(behind).chain((0..BESIDE_SPOTS).map(|k| beside_spot(host, heading, k))).collect()
}

/// The first spot beside the host: to their right, a little above.
pub fn beside_point(host: Vec3, heading: f32) -> Vec3 {
    beside_spot(host, heading, 0)
}

impl Beside {
    /// Starts over (a new session).
    pub fn reset(&mut self) {
        *self = Beside::default();
    }

    /// Where the player is held, while they are.
    pub fn held_at(&self) -> Option<Vec3> {
        match *self {
            Beside::Held { to, .. } => Some(to),
            _ => None,
        }
    }

    /// One step. `enabled`: false only when it is known never to be wanted
    /// (the host's own game, or BESIDE_HOST off): then it is done; `ready`:
    /// see [`ready`] (until then nothing is done, and nothing is given up);
    /// `host`: where the host is and faces; `occupied`: checked once held
    /// long enough so the player is not dropped inside a vehicle; `ground`:
    /// asked only when the spot is free and it may be time to let go.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        now: f64,
        enabled: bool,
        ready: bool,
        me: Option<Me>,
        host: Option<(Vec3, f32)>,
        occupied: impl FnOnce(Vec3) -> bool,
        ground: impl FnOnce(Vec3) -> Option<f32>,
    ) -> BesideAction {
        match *self {
            Beside::Done => BesideAction::Nothing,
            Beside::NotYet { since_ms } => {
                if !enabled {
                    *self = Beside::Done;
                    return BesideAction::Nothing;
                }
                if !ready {
                    // Not even the clock runs: a long load or switch never gives it up.
                    *self = Beside::NotYet { since_ms: None };
                    return BesideAction::Nothing;
                }
                let Some(since) = since_ms else {
                    *self = Beside::NotYet { since_ms: Some(now) };
                    return BesideAction::Nothing;
                };
                if now - since > GIVEN_UP_MS {
                    *self = Beside::Done;
                    return BesideAction::Nothing;
                }
                let (Some(me), Some((there, heading))) = (me, host) else {
                    return BesideAction::Nothing;
                };
                if me.busy {
                    return BesideAction::Nothing;
                }
                let apart = (me.at[0] - there[0]).hypot(me.at[1] - there[1]);
                let dz = (me.at[2] - there[2]).abs();
                if apart <= NEAR_ALREADY_M && dz <= NEAR_ALREADY_Z_M {
                    *self = Beside::Done;
                    return BesideAction::Nothing;
                }
                let to = beside_spot(there, heading, 0);
                *self = Beside::Held { to, since_ms: now, tried: 0, heading: me.heading };
                BesideAction::FreezeAndPlace { to, heading: me.heading, apart_m: apart }
            }
            Beside::Held { to, since_ms, tried, heading: mine } => {
                let held = now - since_ms;
                if held < HELD_AT_LEAST_MS {
                    return BesideAction::Nothing;
                }
                if tried < BESIDE_SPOTS
                    && occupied(to)
                    && let Some((there, heading)) = host
                {
                    let next_tried = tried + 1;
                    let next = beside_spot(there, heading, next_tried);
                    *self = Beside::Held { to: next, since_ms: now, tried: next_tried, heading: mine };
                    return BesideAction::Relocate { to: next, heading: mine, tried: next_tried };
                }
                let ground = ground(to);
                if ground.is_none() && held < HELD_AT_MOST_MS {
                    return BesideAction::Nothing;
                }
                *self = Beside::Done;
                BesideAction::Release { to, ground, heading: mine }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: (Vec3, f32) = ([1000.0, 0.0, 20.0], 0.0);

    fn far_me() -> Option<Me> {
        Some(Me { at: [0.0, 0.0, 10.0], heading: 1.25, busy: false })
    }

    #[test]
    fn a_far_player_is_moved_beside_the_host_and_held_until_the_ground_is_there() {
        let mut b = Beside::default();
        assert_eq!(b.step(0.0, true, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing, "first look: start the clock");
        let a = b.step(100.0, true, true, far_me(), Some(HOST), |_| false, |_| panic!("not asked yet"));
        let to = [1005.0, 0.0, 21.0];
        assert_eq!(a, BesideAction::FreezeAndPlace { to, heading: 1.25, apart_m: 1000.0 }, "their own heading, not the host's");
        // Held at least 1.5 s, whatever the ground says.
        assert_eq!(b.step(1000.0, true, true, far_me(), Some(HOST), |_| false, |_| Some(19.0)), BesideAction::Nothing);
        // After that, while the ground is not loaded, still held...
        assert_eq!(b.step(2000.0, true, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        // ... and let go on the ground once it is.
        let a = b.step(
            3000.0,
            true,
            true,
            far_me(),
            Some(HOST),
            |_| false,
            |at| {
                assert_eq!(at, to);
                Some(19.5)
            },
        );
        assert_eq!(a, BesideAction::Release { to, ground: Some(19.5), heading: 1.25 });
        assert_eq!(b, Beside::Done);
        assert_eq!(b.step(4000.0, true, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing, "once per session");
        b.reset();
        assert_eq!(b, Beside::NotYet { since_ms: None });
    }

    #[test]
    fn an_occupied_spot_relocates_around_the_host() {
        let mut b = Beside::default();
        b.step(0.0, true, true, far_me(), Some(HOST), |_| false, |_| None);
        b.step(100.0, true, true, far_me(), Some(HOST), |_| false, |_| None);
        let a = b.step(2000.0, true, true, far_me(), Some(HOST), |_| true, |_| Some(20.0));
        assert_eq!(a, BesideAction::Relocate { to: beside_spot(HOST.0, HOST.1, 1), heading: 1.25, tried: 1 });
        let a = b.step(4000.0, true, true, far_me(), Some(HOST), |_| false, |_| Some(20.0));
        assert_eq!(a, BesideAction::Release { to: beside_spot(HOST.0, HOST.1, 1), ground: Some(20.0), heading: 1.25 });
    }

    #[test]
    fn a_ground_never_found_lets_go_after_12_s() {
        let mut b = Beside::default();
        b.step(0.0, true, true, far_me(), Some(HOST), |_| false, |_| None);
        b.step(1.0, true, true, far_me(), Some(HOST), |_| false, |_| None);
        assert_eq!(b.step(HELD_AT_MOST_MS - 1.0, true, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        assert!(matches!(b.step(HELD_AT_MOST_MS + 2.0, true, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Release { ground: None, .. }));
    }

    #[test]
    fn nothing_is_done_near_already_busy_disabled_or_after_giving_up() {
        let mut b = Beside::default();
        let near = Some(Me { at: [990.0, 0.0, 22.0], heading: 0.0, busy: false });
        b.step(0.0, true, true, near, Some(HOST), |_| false, |_| None);
        assert_eq!(b.step(1.0, true, true, near, Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        assert_eq!(b, Beside::Done);
        let mut b = Beside::default();
        let busy = Some(Me { busy: true, ..far_me().unwrap() });
        b.step(0.0, true, true, busy, Some(HOST), |_| false, |_| None);
        assert_eq!(b.step(1.0, true, true, busy, Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        assert!(matches!(b, Beside::NotYet { .. }), "waits until on foot");
        assert_eq!(b.step(GIVEN_UP_MS + 1.0, true, true, busy, Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        assert_eq!(b, Beside::Done, "given up");
        let mut b = Beside::default();
        assert_eq!(b.step(0.0, false, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        assert_eq!(b, Beside::Done, "turned off");
        let mut b = Beside::default();
        b.step(0.0, true, true, far_me(), None, |_| false, |_| None);
        assert_eq!(b.step(1.0, true, true, far_me(), None, |_| false, |_| None), BesideAction::Nothing, "host not known yet");
        assert!(matches!(b, Beside::NotYet { .. }));
    }

    #[test]
    fn the_spot_is_to_the_hosts_right() {
        let p = beside_point([0.0, 0.0, 0.0], std::f32::consts::FRAC_PI_2);
        assert!(p[0].abs() < 1e-5 && (p[1] - 5.0).abs() < 1e-5 && p[2] == 1.0, "{p:?}");
    }

    #[test]
    fn a_player_on_another_floor_is_still_moved_beside_the_host() {
        // Real 2-window run case: XY ~5 m apart, Z 2.8 m apart (different floor).
        let host = ([-2357.1, -5517.8, 6.0], 0.0);
        let below = Some(Me { at: [-2360.6, -5513.8, 3.2], heading: 0.0, busy: false });
        let mut b = Beside::default();
        assert_eq!(b.step(0.0, true, true, below, Some(host), |_| false, |_| None), BesideAction::Nothing);
        let action = b.step(100.0, true, true, below, Some(host), |_| false, |_| None);
        assert!(matches!(action, BesideAction::FreezeAndPlace { .. }), "2.8 m vertical gap must trigger beside: {action:?}");
    }
    #[test]
    fn the_spots_after_a_cutscene_start_behind_the_host() {
        let spots = candidate_spots([10.0, 20.0, 5.0], 0.0, 2.5);
        assert_eq!(spots.len(), 1 + usize::from(BESIDE_SPOTS));
        // Facing north: behind is south.
        assert!((spots[0][0] - 10.0).abs() < 1e-5 && (spots[0][1] - 17.5).abs() < 1e-5 && spots[0][2] == 6.0, "{:?}", spots[0]);
        assert_eq!(spots[1], beside_spot([10.0, 20.0, 5.0], 0.0, 0));
        // Facing west (a quarter turn counter-clockwise): behind is east.
        let spots = candidate_spots([0.0; 3], std::f32::consts::FRAC_PI_2, 2.5);
        assert!((spots[0][0] - 2.5).abs() < 1e-5 && spots[0][1].abs() < 1e-5, "{:?}", spots[0]);
    }

    fn settled(now: f64) -> Readiness {
        Readiness { world_settled: true, settled_ms: now, gameplay_cam: true, ..Readiness::default() }
    }

    #[test]
    fn nothing_moves_before_the_world_the_camera_and_the_character_switch_are_done() {
        let r = settled(0.0);
        assert!(ready(&r, 0.0));
        assert!(!ready(&Readiness { world_settled: false, ..r }, 0.0), "world not settled");
        assert!(!ready(&Readiness { gameplay_cam: false, ..r }, 0.0), "loading screen or cutscene camera");
        assert!(!ready(&Readiness { player_switching: true, ..r }, 0.0), "the title's switch camera");
        assert!(!ready(&Readiness { role_switch_loading: true, ..r }, 0.0), "the automatic switch is loading");
        // A switch that should start is waited for (it comes first) ...
        let wanted = Readiness { role_switch_wanted: true, ..r };
        assert!(!ready(&wanted, SWITCH_WAIT_MS - 1.0));
        // ... but never forever (a switch the title refuses).
        assert!(ready(&wanted, SWITCH_WAIT_MS));
        // After a switch: its camera settles first.
        let switched = Readiness { last_switch_ms: Some(5_000.0), ..r };
        assert!(!ready(&switched, 5_000.0 + POST_SWITCH_SETTLE_MS - 1.0));
        assert!(ready(&switched, 5_000.0 + POST_SWITCH_SETTLE_MS));
    }

    #[test]
    fn the_switch_comes_first_then_beside_runs_once_ready() {
        let mut b = Beside::default();
        // Not ready for two minutes (a long load, then the switch): never given up, never done.
        for t in (0..120).map(|s| f64::from(s) * 1000.0) {
            assert_eq!(b.step(t, true, false, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing);
            assert_eq!(b, Beside::NotYet { since_ms: None });
        }
        // Ready: the clock starts, then the player is taken, keeping their own heading.
        assert_eq!(b.step(130_000.0, true, true, far_me(), Some(HOST), |_| false, |_| None), BesideAction::Nothing);
        assert!(matches!(
            b.step(130_100.0, true, true, far_me(), Some(HOST), |_| false, |_| None),
            BesideAction::FreezeAndPlace { heading, .. } if heading == 1.25
        ));
        assert_eq!(b.held_at(), Some(beside_spot(HOST.0, HOST.1, 0)));
        // Once held, readiness no longer matters: it always finishes (and unfreezes).
        let a = b.step(132_000.0, true, false, far_me(), Some(HOST), |_| false, |_| Some(20.0));
        assert!(matches!(a, BesideAction::Release { .. }), "{a:?}");
        assert_eq!(b.held_at(), None);
        // The host's own game (or the switch off): done at once, ready or not.
        let mut b = Beside::default();
        b.step(0.0, false, false, far_me(), Some(HOST), |_| false, |_| None);
        assert_eq!(b, Beside::Done);
    }

    #[test]
    fn the_player_is_let_go_just_above_the_ground_not_dropped() {
        assert_eq!(release_at([1.0, 2.0, 30.0], Some(20.0)), [1.0, 2.0, 20.0 + RELEASE_LIFT_M]);
        const { assert!(RELEASE_LIFT_M <= 0.05 + f32::EPSILON, "no 1 m drop and camera bounce") };
        assert_eq!(release_at([1.0, 2.0, 30.0], None), [1.0, 2.0, 30.0], "no ground found: where they were held");
    }
}
