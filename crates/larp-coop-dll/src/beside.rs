//! A joining player is put beside the host once, at the start of the
//! session, without ever falling through a world not loaded yet: frozen at
//! the new place, held at least [`HELD_AT_LEAST_MS`] until the collision
//! around them is loaded and the ground under the spot is found (at most
//! [`HELD_AT_MOST_MS`]), then put on that ground and let go. Nothing is done
//! if they are already within [`NEAR_ALREADY_M`], in a vehicle, or dead;
//! waiting for the host is given up after [`GIVEN_UP_MS`].
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation
//! (`Beside`, `go_beside_the_host`, `ground_under`).

use crate::walk::Vec3;

pub const BESIDE_M: f32 = 5.0;
pub const NEAR_ALREADY_M: f32 = 30.0;
/// Maximum vertical separation (m) that still counts as "already beside" the
/// host: two players at the same XY on different floors (e.g. 2.8 m apart)
/// still need to be moved to the host's floor.
pub const NEAR_ALREADY_Z_M: f32 = 2.0;
pub const HELD_AT_LEAST_MS: f64 = 1_500.0;
pub const HELD_AT_MOST_MS: f64 = 12_000.0;
pub const GIVEN_UP_MS: f64 = 90_000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Beside {
    NotYet { since_ms: Option<f64> },
    Held { to: Vec3, since_ms: f64 },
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
    /// Freeze the player and put them at `to`, facing `heading`.
    FreezeAndPlace { to: Vec3, heading: f32, apart_m: f32 },
    /// Put them on the ground at `ground` (if found) at `to`, then unfreeze.
    Release { to: Vec3, ground: Option<f32> },
}

/// The local player as Beside needs them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Me {
    pub at: Vec3,
    /// In a vehicle or dead: not moved.
    pub busy: bool,
}

/// The spot beside the host: to their right, a little above.
pub fn beside_point(host: Vec3, heading: f32) -> Vec3 {
    [host[0] + BESIDE_M * heading.cos(), host[1] + BESIDE_M * heading.sin(), host[2] + 1.0]
}

impl Beside {
    /// Starts over (a new session).
    pub fn reset(&mut self) {
        *self = Beside::default();
    }

    /// One step. `enabled`: BESIDE_HOST on a joined game; `host`: where the
    /// host is and faces; `ground`: asked only when it may be time to let go
    /// (the collision around the player is loaded and the ground under the
    /// spot is found).
    pub fn step(&mut self, now: f64, enabled: bool, me: Option<Me>, host: Option<(Vec3, f32)>, ground: impl FnOnce(Vec3) -> Option<f32>) -> BesideAction {
        match *self {
            Beside::Done => BesideAction::Nothing,
            Beside::NotYet { since_ms } => {
                if !enabled {
                    *self = Beside::Done;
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
                let to = beside_point(there, heading);
                *self = Beside::Held { to, since_ms: now };
                BesideAction::FreezeAndPlace { to, heading, apart_m: apart }
            }
            Beside::Held { to, since_ms } => {
                let held = now - since_ms;
                if held < HELD_AT_LEAST_MS {
                    return BesideAction::Nothing;
                }
                let ground = ground(to);
                if ground.is_none() && held < HELD_AT_MOST_MS {
                    return BesideAction::Nothing;
                }
                *self = Beside::Done;
                BesideAction::Release { to, ground }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: (Vec3, f32) = ([1000.0, 0.0, 20.0], 0.0);

    fn far_me() -> Option<Me> {
        Some(Me { at: [0.0, 0.0, 10.0], busy: false })
    }

    #[test]
    fn a_far_player_is_moved_beside_the_host_and_held_until_the_ground_is_there() {
        let mut b = Beside::default();
        assert_eq!(b.step(0.0, true, far_me(), Some(HOST), |_| None), BesideAction::Nothing, "first look: start the clock");
        let a = b.step(100.0, true, far_me(), Some(HOST), |_| panic!("not asked yet"));
        let to = [1005.0, 0.0, 21.0];
        assert_eq!(a, BesideAction::FreezeAndPlace { to, heading: 0.0, apart_m: 1000.0 });
        // Held at least 1.5 s, whatever the ground says.
        assert_eq!(b.step(1000.0, true, far_me(), Some(HOST), |_| Some(19.0)), BesideAction::Nothing);
        // After that, while the ground is not loaded, still held...
        assert_eq!(b.step(2000.0, true, far_me(), Some(HOST), |_| None), BesideAction::Nothing);
        // ... and let go on the ground once it is.
        let a = b.step(3000.0, true, far_me(), Some(HOST), |at| {
            assert_eq!(at, to);
            Some(19.5)
        });
        assert_eq!(a, BesideAction::Release { to, ground: Some(19.5) });
        assert_eq!(b, Beside::Done);
        assert_eq!(b.step(4000.0, true, far_me(), Some(HOST), |_| None), BesideAction::Nothing, "once per session");
        b.reset();
        assert_eq!(b, Beside::NotYet { since_ms: None });
    }

    #[test]
    fn a_ground_never_found_lets_go_after_12_s() {
        let mut b = Beside::default();
        b.step(0.0, true, far_me(), Some(HOST), |_| None);
        b.step(1.0, true, far_me(), Some(HOST), |_| None);
        assert_eq!(b.step(HELD_AT_MOST_MS - 1.0, true, far_me(), Some(HOST), |_| None), BesideAction::Nothing);
        assert!(matches!(b.step(HELD_AT_MOST_MS + 2.0, true, far_me(), Some(HOST), |_| None), BesideAction::Release { ground: None, .. }));
    }

    #[test]
    fn nothing_is_done_near_already_busy_disabled_or_after_giving_up() {
        let mut b = Beside::default();
        let near = Some(Me { at: [990.0, 0.0, 22.0], busy: false });
        b.step(0.0, true, near, Some(HOST), |_| None);
        assert_eq!(b.step(1.0, true, near, Some(HOST), |_| None), BesideAction::Nothing);
        assert_eq!(b, Beside::Done);
        let mut b = Beside::default();
        let busy = Some(Me { busy: true, ..far_me().unwrap() });
        b.step(0.0, true, busy, Some(HOST), |_| None);
        assert_eq!(b.step(1.0, true, busy, Some(HOST), |_| None), BesideAction::Nothing);
        assert!(matches!(b, Beside::NotYet { .. }), "waits until on foot");
        assert_eq!(b.step(GIVEN_UP_MS + 1.0, true, busy, Some(HOST), |_| None), BesideAction::Nothing);
        assert_eq!(b, Beside::Done, "given up");
        let mut b = Beside::default();
        assert_eq!(b.step(0.0, false, far_me(), Some(HOST), |_| None), BesideAction::Nothing);
        assert_eq!(b, Beside::Done, "turned off");
        let mut b = Beside::default();
        b.step(0.0, true, far_me(), None, |_| None);
        assert_eq!(b.step(1.0, true, far_me(), None, |_| None), BesideAction::Nothing, "host not known yet");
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
        let below = Some(Me { at: [-2360.6, -5513.8, 3.2], busy: false });
        let mut b = Beside::default();
        assert_eq!(b.step(0.0, true, below, Some(host), |_| None), BesideAction::Nothing);
        let action = b.step(100.0, true, below, Some(host), |_| None);
        assert!(matches!(action, BesideAction::FreezeAndPlace { .. }), "2.8 m vertical gap must trigger beside: {action:?}");
    }
}
