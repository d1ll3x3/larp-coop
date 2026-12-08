//! Story missions and cutscenes, as pure logic.
//!
//! - [`StoryWatch`]: whether the local player is in a story mission (the
//!   title's own mission flag, `GET_MISSION_FLAG`) and in a cutscene (the
//!   gameplay camera not rendering, the cinematic camera on foot, the screen
//!   faded or fading out, or a loading screen), sent as the pose bits
//!   `IN_MISSION` and `IN_CUTSCENE`. A cutscene counts once it held
//!   [`CUTSCENE_ON_MS`] and ends once it is gone for [`CUTSCENE_OFF_MS`], so a
//!   one-frame camera change is no cutscene.
//! - Guards: while in a mission or a cutscene the story scripts own both
//!   protagonists. The local role switch starts nothing then, and one already
//!   made gives the game its own protagonist back as soon as no cutscene
//!   plays ([`role_switch_gate`]); the other protagonist's NPC is never
//!   parked then, and one already parked is put back ([`dedup_allowed`]).
//! - [`CutsceneHold`] (guests): while the host watches a cutscene, a guest
//!   within [`HOLD_RANGE_M`] waits held in place and unhurt. When it ends, a
//!   guest farther than [`RETURN_FAR_M`] is brought to a free spot
//!   [`BEHIND_M`] behind the host once the world around that spot has loaded
//!   (at most [`COLLISION_WAIT_MS`]), then let go.
//!
//! The title's story globals are never read or written: nothing here knows
//! which mission plays, only that one does.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation.

use crate::beside;
use crate::walk::{Vec3, far};

/// A cutscene condition counts once it held this long (ms)...
pub const CUTSCENE_ON_MS: f64 = 400.0;
/// ...and is over once it was gone this long (ms).
pub const CUTSCENE_OFF_MS: f64 = 750.0;
/// A guest this near the host (m) waits through the host's cutscene.
pub const HOLD_RANGE_M: f32 = 150.0;
/// After it, a guest farther than this (m) is brought to the host.
pub const RETURN_FAR_M: f32 = 20.0;
/// Where to: this far behind the host (m).
pub const BEHIND_M: f32 = 2.5;
/// The world around the new spot is waited for at most this long (ms).
pub const COLLISION_WAIT_MS: f64 = 10_000.0;
/// A hold never lasts longer than this (ms): let go whatever the host says.
pub const HOLD_AT_MOST_MS: f64 = 600_000.0;

/// Pose bits of `coop_proto::pose`, repeated: the DLL does not link the protocol crate.
pub mod pose {
    pub const IN_MISSION: u16 = 1 << 6;
    pub const IN_CUTSCENE: u16 = 1 << 7;
}

/// What the title says this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Signals {
    /// `GET_MISSION_FLAG()`.
    pub mission_flag: bool,
    /// `IS_GAMEPLAY_CAM_RENDERING()`.
    pub gameplay_cam: bool,
    /// `IS_CINEMATIC_CAM_RENDERING()`.
    pub cinematic_cam: bool,
    /// `IS_SCREEN_FADED_OUT()` / `IS_SCREEN_FADING_OUT()`.
    pub faded_out: bool,
    pub fading_out: bool,
    /// `GET_IS_LOADING_SCREEN_ACTIVE()`.
    pub loading: bool,
    /// The local player sits in a vehicle (the cinematic camera is a choice there).
    pub in_vehicle: bool,
}

impl Signals {
    /// Whether this tick looks like a cutscene (before debouncing).
    pub fn cutscene_now(&self) -> bool {
        !self.gameplay_cam || (self.cinematic_cam && !self.in_vehicle) || self.faded_out || self.fading_out || self.loading
    }
}

/// In a mission, in a cutscene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Story {
    pub in_mission: bool,
    pub in_cutscene: bool,
}

impl Story {
    /// Either: the story scripts own the protagonists now.
    pub fn busy(&self) -> bool {
        self.in_mission || self.in_cutscene
    }

    /// The pose bits sent.
    pub fn pose_bits(&self) -> u16 {
        (if self.in_mission { pose::IN_MISSION } else { 0 }) | (if self.in_cutscene { pose::IN_CUTSCENE } else { 0 })
    }

    /// A remote player's pose bits read back.
    pub fn of_pose(bits: u16) -> Story {
        Story { in_mission: bits & pose::IN_MISSION != 0, in_cutscene: bits & pose::IN_CUTSCENE != 0 }
    }
}

/// The local player's story state, debounced.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StoryWatch {
    story: Story,
    /// Since when the raw cutscene condition differs from the debounced one.
    flip_since: Option<f64>,
}

impl StoryWatch {
    pub fn story(&self) -> Story {
        self.story
    }

    /// One look at `signals` at `now`: the story state, and whether it changed.
    pub fn step(&mut self, signals: Signals, now: f64) -> (Story, bool) {
        let before = self.story;
        self.story.in_mission = signals.mission_flag;
        let raw = signals.cutscene_now();
        if raw == self.story.in_cutscene {
            self.flip_since = None;
        } else {
            let since = *self.flip_since.get_or_insert(now);
            let need = if raw { CUTSCENE_ON_MS } else { CUTSCENE_OFF_MS };
            if now - since >= need {
                self.story.in_cutscene = raw;
                self.flip_since = None;
            }
        }
        (self.story, self.story != before)
    }

    /// Not in the world (loading, menus): nothing is known; starts afresh.
    pub fn reset(&mut self) {
        *self = StoryWatch::default();
    }
}

/// What the local role switch may do this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleGate {
    /// Its usual step, enabled or not.
    Run { enabled: bool },
    /// Nothing at all this tick (a cutscene plays on a switched player: wait).
    Hold,
    /// Give the game its own protagonist back now.
    Restore,
}

/// The role switch's gate: `enabled` as the session asks, `active` whether a
/// switch is made now.
pub fn role_switch_gate(enabled: bool, story: Story, active: bool) -> RoleGate {
    if !story.busy() {
        return RoleGate::Run { enabled };
    }
    match (active, story.in_cutscene) {
        (true, true) => RoleGate::Hold,
        (true, false) => RoleGate::Restore,
        // Not switched: start nothing (a model being loaded is let go).
        (false, _) => RoleGate::Run { enabled: false },
    }
}

/// Whether the other protagonist's NPC may be parked: never while the story
/// scripts own it (a parked one is then put back).
pub fn dedup_allowed(want: bool, story: Story) -> bool {
    want && !story.busy()
}

/// Whether stand-in spawning and inventory/weapon mutations are safe this tick:
/// requires an active gameplay camera (or our Bot spectate camera, or an open
/// pause/map menu where the live world keeps ticking) and no loading screen,
/// screen fade, or character switch. Blocks mutations during Replay playback
/// and other non-gameplay camera modes.
pub fn allows_stand_in_mutations(
    gameplay_cam_raw: bool,
    bot_cam_rendering: bool,
    pause_or_frontend: bool,
    loading: bool,
    faded: bool,
    player_switching: bool,
) -> bool {
    (gameplay_cam_raw || bot_cam_rendering || pause_or_frontend) && !loading && !faded && !player_switching
}

/// The host as a guest's hold sees them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostView {
    pub at: Vec3,
    pub heading: f32,
    /// The host's `IN_CUTSCENE` bit.
    pub cutscene: bool,
    /// Down or dead (a cutscene then is the title's death screen: no hold).
    pub down: bool,
}

/// The local player as the hold sees them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeView {
    pub at: Vec3,
    /// In a cutscene of their own (the title holds them then).
    pub own_cutscene: bool,
    /// In a vehicle, dead, down or already held by something else.
    pub busy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Hold {
    #[default]
    Idle,
    /// Held while the host's cutscene plays.
    Held { since: f64 },
    /// Brought to `spots[tried]` near the host, held until the world there loaded.
    Returning { since: f64, tried: usize },
}

/// What to do now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HoldAction {
    Nothing,
    /// Hold the player in place, unhurt.
    Freeze,
    /// Put them at `to` facing `heading` (still held) and ask for the world there.
    Warp { to: Vec3, heading: f32 },
    /// Ask again for the world at `at` (still held).
    Collision { at: Vec3 },
    /// Let go: first put on the ground at `to` (`ground` the height found) when given.
    Release { to: Option<Vec3>, ground: Option<f32> },
}

/// A guest waiting through the host's cutscene, then brought back beside them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CutsceneHold {
    state: Hold,
    spots: Vec<Vec3>,
    heading: f32,
}

impl CutsceneHold {
    pub fn state(&self) -> Hold {
        self.state
    }

    /// Held now (the `cutscene_hold` byte of the shared file).
    pub fn holding(&self) -> bool {
        !matches!(self.state, Hold::Idle)
    }

    /// Let go now, whatever the state (the session ends): whether it held.
    pub fn reset(&mut self) -> bool {
        let held = self.holding();
        *self = CutsceneHold::default();
        held
    }

    fn release(&mut self, to: Option<Vec3>, ground: Option<f32>) -> HoldAction {
        self.state = Hold::Idle;
        self.spots.clear();
        HoldAction::Release { to, ground }
    }

    /// One step. `enabled`: a joined guest in a settled world with a live
    /// session; `loaded`: whether the world around the local player is
    /// loaded; `occupied(spot)`: whether something stands there; `ground(spot)`:
    /// the ground's height under it.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        now: f64,
        enabled: bool,
        host: Option<HostView>,
        me: Option<MeView>,
        loaded: impl FnOnce() -> bool,
        occupied: impl FnOnce(Vec3) -> bool,
        ground: impl FnOnce(Vec3) -> Option<f32>,
    ) -> HoldAction {
        match self.state {
            Hold::Idle => {
                let (Some(h), Some(m)) = (host, me) else { return HoldAction::Nothing };
                if enabled && h.cutscene && !h.down && !m.own_cutscene && !m.busy && far(h.at, m.at) <= HOLD_RANGE_M {
                    self.state = Hold::Held { since: now };
                    return HoldAction::Freeze;
                }
                HoldAction::Nothing
            }
            Hold::Held { since } => {
                let (Some(h), Some(m)) = (host, me) else { return self.release(None, None) };
                if !enabled || m.own_cutscene || now - since > HOLD_AT_MOST_MS {
                    return self.release(None, None);
                }
                if h.cutscene && !h.down {
                    return HoldAction::Nothing;
                }
                if far(h.at, m.at) <= RETURN_FAR_M {
                    return self.release(None, None);
                }
                self.spots = beside::candidate_spots(h.at, h.heading, BEHIND_M);
                self.heading = h.heading;
                self.state = Hold::Returning { since: now, tried: 0 };
                HoldAction::Warp { to: self.spots[0], heading: h.heading }
            }
            Hold::Returning { since, tried } => {
                let to = self.spots.get(tried).copied();
                let (Some(to), Some(_)) = (to, me) else { return self.release(None, None) };
                if !enabled {
                    return self.release(None, None);
                }
                if host.is_some_and(|h| h.cutscene && !h.down) {
                    // Another cutscene: wait through it where they are now.
                    self.state = Hold::Held { since: now };
                    return HoldAction::Nothing;
                }
                if !loaded() {
                    if now - since > COLLISION_WAIT_MS {
                        return self.release(Some(to), None);
                    }
                    return HoldAction::Collision { at: to };
                }
                if tried + 1 < self.spots.len() && occupied(to) {
                    let next = self.spots[tried + 1];
                    self.state = Hold::Returning { since, tried: tried + 1 };
                    return HoldAction::Warp { to: next, heading: self.heading };
                }
                let g = ground(to);
                self.release(Some(to), g)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gameplay() -> Signals {
        Signals { gameplay_cam: true, ..Signals::default() }
    }

    #[test]
    fn a_cutscene_is_seen_from_the_camera_the_fade_and_the_loading_screen() {
        assert!(!gameplay().cutscene_now());
        assert!(Signals { gameplay_cam: false, ..gameplay() }.cutscene_now());
        assert!(Signals { cinematic_cam: true, ..gameplay() }.cutscene_now());
        assert!(!Signals { cinematic_cam: true, in_vehicle: true, ..gameplay() }.cutscene_now(), "the vehicle's cinematic camera is the player's choice");
        assert!(Signals { faded_out: true, ..gameplay() }.cutscene_now());
        assert!(Signals { fading_out: true, ..gameplay() }.cutscene_now());
        assert!(Signals { loading: true, ..gameplay() }.cutscene_now());
        assert!(!Signals { mission_flag: true, ..gameplay() }.cutscene_now(), "a mission alone is no cutscene");
    }

    #[test]
    fn the_story_state_is_debounced_and_sent_as_pose_bits() {
        let mut w = StoryWatch::default();
        assert_eq!(w.step(gameplay(), 0.0), (Story::default(), false));
        let (s, changed) = w.step(Signals { mission_flag: true, ..gameplay() }, 10.0);
        assert!(s.in_mission && !s.in_cutscene && changed, "the mission flag is taken at once");
        let cut = Signals { mission_flag: true, gameplay_cam: false, ..gameplay() };
        assert!(!w.step(cut, 100.0).0.in_cutscene, "not yet");
        assert!(!w.step(cut, 100.0 + CUTSCENE_ON_MS - 1.0).0.in_cutscene);
        let (s, changed) = w.step(cut, 100.0 + CUTSCENE_ON_MS);
        assert!(s.in_cutscene && changed);
        assert_eq!(s.pose_bits(), pose::IN_MISSION | pose::IN_CUTSCENE);
        assert_eq!(Story::of_pose(s.pose_bits()), s);
        // A one-frame flicker back to the gameplay camera ends nothing.
        let back = Signals { mission_flag: true, ..gameplay() };
        assert!(w.step(back, 1000.0).0.in_cutscene);
        assert!(w.step(cut, 1010.0).0.in_cutscene);
        assert!(w.step(back, 1020.0).0.in_cutscene);
        assert!(w.step(back, 1020.0 + CUTSCENE_OFF_MS - 1.0).0.in_cutscene);
        let (s, changed) = w.step(back, 1020.0 + CUTSCENE_OFF_MS);
        assert!(!s.in_cutscene && changed);
        // A short camera blip is no cutscene at all.
        assert!(!w.step(cut, 3000.0).0.in_cutscene);
        assert!(!w.step(back, 3100.0).0.in_cutscene);
        assert!(!w.step(cut, 3200.0).0.in_cutscene, "the wait starts again");
        assert!(!w.step(cut, 3200.0 + CUTSCENE_ON_MS - 1.0).0.in_cutscene);
        w.reset();
        assert_eq!(w.story(), Story::default());
        assert_eq!(Story::default().pose_bits(), 0);
        assert!(Story { in_mission: true, in_cutscene: false }.busy() && Story { in_mission: false, in_cutscene: true }.busy());
    }

    #[test]
    fn the_role_switch_and_the_npc_parking_yield_to_the_story() {
        let free = Story::default();
        let mission = Story { in_mission: true, in_cutscene: false };
        let cutscene = Story { in_mission: true, in_cutscene: true };
        assert_eq!(role_switch_gate(true, free, false), RoleGate::Run { enabled: true });
        assert_eq!(role_switch_gate(false, free, true), RoleGate::Run { enabled: false });
        // Not switched: nothing starts in a mission or a cutscene.
        assert_eq!(role_switch_gate(true, mission, false), RoleGate::Run { enabled: false });
        assert_eq!(role_switch_gate(true, cutscene, false), RoleGate::Run { enabled: false });
        // Switched: wait through a cutscene, then give the game its protagonist back.
        assert_eq!(role_switch_gate(true, cutscene, true), RoleGate::Hold);
        assert_eq!(role_switch_gate(true, Story { in_mission: false, in_cutscene: true }, true), RoleGate::Hold);
        assert_eq!(role_switch_gate(true, mission, true), RoleGate::Restore);
        assert!(dedup_allowed(true, free));
        assert!(!dedup_allowed(true, mission) && !dedup_allowed(true, cutscene));
        assert!(!dedup_allowed(false, free));
    }

    fn host(at: Vec3, cutscene: bool) -> Option<HostView> {
        Some(HostView { at, heading: 0.0, cutscene, down: false })
    }

    fn me(at: Vec3) -> Option<MeView> {
        Some(MeView { at, own_cutscene: false, busy: false })
    }

    fn step(h: &mut CutsceneHold, now: f64, host: Option<HostView>, me: Option<MeView>, loaded: bool, occupied: bool) -> HoldAction {
        h.step(now, true, host, me, || loaded, |_| occupied, |_| Some(4.0))
    }

    #[test]
    fn a_near_guest_waits_through_the_hosts_cutscene_and_is_let_go_where_it_stands() {
        let mut h = CutsceneHold::default();
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], false), me([5.0, 0.0, 0.0]), true, false), HoldAction::Nothing);
        assert_eq!(step(&mut h, 10.0, host([0.0; 3], true), me([5.0, 0.0, 0.0]), true, false), HoldAction::Freeze);
        assert!(h.holding());
        assert_eq!(step(&mut h, 5000.0, host([0.0; 3], true), me([5.0, 0.0, 0.0]), true, false), HoldAction::Nothing);
        // Over, and within 20 m: let go where they are.
        assert_eq!(step(&mut h, 6000.0, host([10.0, 0.0, 0.0], false), me([5.0, 0.0, 0.0]), true, false), HoldAction::Release { to: None, ground: None });
        assert!(!h.holding());
    }

    #[test]
    fn nobody_is_held_far_away_in_a_vehicle_in_their_own_cutscene_or_for_a_downed_host() {
        let mut h = CutsceneHold::default();
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), me([HOLD_RANGE_M + 1.0, 0.0, 0.0]), true, false), HoldAction::Nothing);
        let busy = Some(MeView { at: [1.0; 3], own_cutscene: false, busy: true });
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), busy, true, false), HoldAction::Nothing);
        let own = Some(MeView { at: [1.0; 3], own_cutscene: true, busy: false });
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), own, true, false), HoldAction::Nothing);
        let down = Some(HostView { at: [0.0; 3], heading: 0.0, cutscene: true, down: true });
        assert_eq!(step(&mut h, 0.0, down, me([1.0; 3]), true, false), HoldAction::Nothing);
        assert_eq!(h.step(0.0, false, host([0.0; 3], true), me([1.0; 3]), || true, |_| false, |_| None), HoldAction::Nothing, "not enabled");
        assert_eq!(step(&mut h, 0.0, None, me([1.0; 3]), true, false), HoldAction::Nothing);
    }

    #[test]
    fn a_far_guest_is_brought_behind_the_host_once_the_world_there_loaded() {
        let mut h = CutsceneHold::default();
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), me([100.0, 0.0, 0.0]), true, false), HoldAction::Freeze);
        // The host moved during the cutscene; the guest is now 100 m off.
        let act = step(&mut h, 1000.0, host([0.0, 50.0, 10.0], false), me([100.0, 0.0, 0.0]), true, false);
        let HoldAction::Warp { to, heading } = act else { panic!("{act:?}") };
        assert!((to[0]).abs() < 1e-4 && (to[1] - 47.5).abs() < 1e-4 && to[2] == 11.0 && heading == 0.0, "{to:?}");
        // Waiting for the world there.
        assert_eq!(step(&mut h, 1100.0, host([0.0, 50.0, 10.0], false), me(to), false, false), HoldAction::Collision { at: to });
        assert!(h.holding());
        // Loaded, but someone stands there: the next spot.
        let act = step(&mut h, 1200.0, host([0.0, 50.0, 10.0], false), me(to), true, true);
        let HoldAction::Warp { to: next, .. } = act else { panic!("{act:?}") };
        assert_eq!(next, beside::beside_spot([0.0, 50.0, 10.0], 0.0, 0));
        // Free: put on the ground there and let go.
        assert_eq!(step(&mut h, 1300.0, host([0.0, 50.0, 10.0], false), me(next), true, false), HoldAction::Release { to: Some(next), ground: Some(4.0) });
        assert!(!h.holding());
    }

    #[test]
    fn a_world_that_never_loads_or_a_session_that_ends_lets_go() {
        let mut h = CutsceneHold::default();
        step(&mut h, 0.0, host([0.0; 3], true), me([100.0, 0.0, 0.0]), true, false);
        let HoldAction::Warp { to, .. } = step(&mut h, 1000.0, host([0.0; 3], false), me([100.0, 0.0, 0.0]), true, false) else { panic!() };
        assert_eq!(step(&mut h, 1000.0 + COLLISION_WAIT_MS, host([0.0; 3], false), me(to), false, false), HoldAction::Collision { at: to });
        assert_eq!(step(&mut h, 1001.0 + COLLISION_WAIT_MS, host([0.0; 3], false), me(to), false, false), HoldAction::Release { to: Some(to), ground: None });
        // Held, then the session goes: let go at once.
        let mut h = CutsceneHold::default();
        step(&mut h, 0.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        assert_eq!(h.step(10.0, false, host([0.0; 3], true), me([1.0; 3]), || true, |_| false, |_| None), HoldAction::Release { to: None, ground: None });
        // Held, then the host is gone from the session.
        step(&mut h, 20.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        assert_eq!(step(&mut h, 30.0, None, me([1.0; 3]), true, false), HoldAction::Release { to: None, ground: None });
        // Held, then the guest's own cutscene starts: the title holds them now.
        step(&mut h, 40.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        let own = Some(MeView { at: [1.0; 3], own_cutscene: true, busy: false });
        assert_eq!(step(&mut h, 50.0, host([0.0; 3], true), own, true, false), HoldAction::Release { to: None, ground: None });
        // Never longer than the cap.
        step(&mut h, 100.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        assert_eq!(step(&mut h, 101.0 + HOLD_AT_MOST_MS, host([0.0; 3], true), me([1.0; 3]), true, false), HoldAction::Release { to: None, ground: None });
        // A second cutscene while being brought back: held again where they are.
        let mut h = CutsceneHold::default();
        step(&mut h, 0.0, host([0.0; 3], true), me([100.0, 0.0, 0.0]), true, false);
        step(&mut h, 10.0, host([0.0; 3], false), me([100.0, 0.0, 0.0]), true, false);
        assert_eq!(step(&mut h, 20.0, host([0.0; 3], true), me([0.0, -2.5, 1.0]), false, false), HoldAction::Nothing);
        assert!(matches!(h.state(), Hold::Held { .. }));
        assert!(h.reset());
        assert!(!h.reset());
    }

    #[test]
    fn stand_in_mutations_blocked_outside_gameplay_and_during_replay() {
        assert!(allows_stand_in_mutations(true, false, false, false, false, false));
        assert!(allows_stand_in_mutations(false, true, false, false, false, false));
        assert!(allows_stand_in_mutations(false, false, true, false, false, false));
        // Replay or cutscene (no gameplay cam, no bot cam, no pause menu): blocked.
        assert!(!allows_stand_in_mutations(false, false, false, false, false, false));
        // Loading, fade, or player switch: blocked even if cam reports true.
        assert!(!allows_stand_in_mutations(true, false, false, true, false, false));
        assert!(!allows_stand_in_mutations(true, false, false, false, true, false));
        assert!(!allows_stand_in_mutations(true, false, false, false, false, true));
    }
}
