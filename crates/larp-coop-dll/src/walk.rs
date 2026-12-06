//! How a remote player's stand-in is moved on foot, and which character it
//! is made as. Pure: computed from the interpolated remote state the bridge
//! writes into the shared file; the DLL only turns the result into script
//! commands.
//!
//! On foot the stand-in is walked with the title's "go straight to this
//! point" task towards a point well ahead of the player on their way, at the
//! pace of their speed (faster while behind), and to where they stand,
//! facing as they face, once they stop. Farther than [`Tune::warp_m`] it is
//! put where it should be. Adapted from an earlier GPL-3.0-or-later co-op implementation.

use coop_ipc::PlayerSnapshot;

pub type Vec3 = [f32; 3];

/// The heading that means "any" to the title's walk.
pub const ANY_HEADING: f32 = 40_000.0;
/// A stand-in facing this far off (radians) is turned.
pub const TURN: f32 = 0.2;
/// Gait values (`coop_proto::Gait`).
pub const GAIT_STILL: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tune {
    /// A moving player's stand-in is sent this many seconds of their speed
    /// ahead of them, at least `lead_min_m`: it never arrives while they move.
    pub lead_s: f32,
    pub lead_min_m: f32,
    /// A walk is not told again sooner (ms), nor before its point moved
    /// `retell_m` or its pace changed.
    pub every_ms: f32,
    pub retell_m: f32,
    /// Speeds (m/s) of the paces 1 walk, 2 run, 3 sprint.
    pub walk_ms: f32,
    pub run_ms: f32,
    pub sprint_ms: f32,
    /// Paces added per metre behind.
    pub catch_up: f32,
    /// Farther than this, the stand-in is put there instead of walked.
    pub warp_m: f32,
    /// A remote driver's vehicle farther off than this is put there (m);
    /// 15 m is ~2 s of city driving, beyond what 130 ms RTT ever causes.
    pub car_warp_m: f32,
    /// How hard a vehicle is pulled towards where it should be (1/s).
    pub car_pull: f32,
}

impl Tune {
    pub const DEFAULT: Tune = Tune {
        lead_s: 2.0,
        lead_min_m: 4.0,
        every_ms: 500.0,
        retell_m: 1.5,
        walk_ms: 1.75,
        run_ms: 4.2,
        sprint_ms: 7.0,
        catch_up: 0.35,
        warp_m: 15.0,
        car_warp_m: 15.0,
        car_pull: 4.0,
    };

    /// `name=value` lines over these values (unknown names and non-numbers ignored).
    pub fn with(mut self, text: &str) -> Tune {
        for (name, value) in text.lines().filter_map(|l| l.split_once('=')) {
            let Ok(value) = value.trim().parse::<f32>() else { continue };
            if !value.is_finite() {
                continue;
            }
            match name.trim() {
                "lead_s" => self.lead_s = value,
                "lead_min_m" => self.lead_min_m = value,
                "every_ms" => self.every_ms = value,
                "retell_m" => self.retell_m = value,
                "walk_ms" => self.walk_ms = value,
                "run_ms" => self.run_ms = value,
                "sprint_ms" => self.sprint_ms = value,
                "catch_up" => self.catch_up = value,
                "warp_m" => self.warp_m = value,
                "car_warp_m" => self.car_warp_m = value,
                "car_pull" => self.car_pull = value,
                _ => {}
            }
        }
        self
    }

    /// The pace (0..3) that goes with `speed` (m/s).
    pub fn pace(&self, speed: f32) -> f32 {
        let marks = [(0.0, 0.0), (self.walk_ms, 1.0), (self.run_ms, 2.0), (self.sprint_ms, 3.0)];
        for pair in marks.windows(2) {
            let ((s0, p0), (s1, p1)) = (pair[0], pair[1]);
            if speed <= s1 && s1 > s0 {
                return p0 + (p1 - p0) * ((speed - s0) / (s1 - s0)).max(0.0);
            }
        }
        3.0
    }
}

pub fn far(a: Vec3, b: Vec3) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Between two headings, the short way: how far apart (radians).
pub fn turn(a: f32, b: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    ((b - a + 3.0 * PI).rem_euclid(TAU) - PI).abs()
}

/// Where a walk is sent, at which pace, to end facing where.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    pub to: Vec3,
    pub pace: f32,
    pub heading: f32,
}

/// The walk for a remote player in `state` whose stand-in is at `here`
/// facing `facing`; `None` when it stands where it should, facing right.
pub fn walk_for(state: &PlayerSnapshot, here: Vec3, facing: f32, tune: &Tune) -> Option<Walk> {
    let speed = state.velocity[0].hypot(state.velocity[1]);
    if state.gait != GAIT_STILL || speed > 0.5 {
        let way = if speed > 0.5 { [state.velocity[0] / speed, state.velocity[1] / speed] } else { [-state.heading.sin(), state.heading.cos()] };
        let lead = (speed * tune.lead_s).max(tune.lead_min_m);
        let to = [state.position[0] + way[0] * lead, state.position[1] + way[1] * lead, state.position[2]];
        let behind = (state.position[0] - here[0]) * way[0] + (state.position[1] - here[1]) * way[1];
        let base = tune.pace(speed.max(0.5 * tune.walk_ms));
        let pace = (base + (behind * tune.catch_up).clamp(-0.6, 1.2)).clamp(0.5, 3.0);
        return Some(Walk { to, pace: (pace * 4.0).round() / 4.0, heading: ANY_HEADING });
    }
    let off = far(here, state.position);
    (off > 0.35 || turn(facing, state.heading) > TURN).then_some(Walk {
        to: state.position,
        pace: if off > 3.0 { 2.0 } else { 1.0 },
        heading: state.heading,
    })
}

/// Whether `next` differs enough from the walk last told to tell it again.
pub fn worth_telling(last: Option<&Walk>, next: &Walk, tune: &Tune) -> bool {
    let Some(last) = last else { return true };
    let moving = next.heading == ANY_HEADING;
    far(last.to, next.to) > if moving { tune.retell_m } else { 0.25 }
        || (last.pace - next.pace).abs() >= 0.25
        || (last.heading == ANY_HEADING) != moving
        || (!moving && turn(last.heading, next.heading) > TURN)
}

/// Whether a walk changes kind (going <-> stopping): told at once.
pub fn changes_kind(last: Option<&Walk>, next: &Walk) -> bool {
    last.is_some_and(|l| (l.heading == ANY_HEADING) != (next.heading == ANY_HEADING))
}

/// The ten cells of the title's "go straight" record (0x50 bytes): point,
/// pace at +0x10, time limit -1 at +0x14, distance 0.5 at +0x1c, heading at +0x20.
pub fn walk_cells(walk: &Walk) -> [u64; 10] {
    let mut record = [0u8; 0x50];
    for (i, c) in walk.to.iter().enumerate() {
        record[4 * i..4 * i + 4].copy_from_slice(&c.to_le_bytes());
    }
    record[0x10..0x14].copy_from_slice(&walk.pace.to_le_bytes());
    record[0x14..0x18].copy_from_slice(&(-1i32).to_le_bytes());
    record[0x1c..0x20].copy_from_slice(&0.5f32.to_le_bytes());
    record[0x20..0x24].copy_from_slice(&walk.heading.to_le_bytes());
    let mut cells = [0u64; 10];
    let (words, _) = record.as_chunks::<8>();
    for (cell, bytes) in cells.iter_mut().zip(words) {
        *cell = u64::from_le_bytes(*bytes);
    }
    cells
}

/// Where a stand-in's character comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFrom {
    /// The remote player's own character (their game told it).
    Remote,
    /// The remote player sent the same character as the local player while
    /// holding the complementary role (e.g. both loaded the same save before
    /// switching): overridden to their assigned protagonist model so each
    /// player appears distinct and the active player's MetaPed is not cloned.
    RoleOverride,
    /// The other protagonist present in this world (secondary ped), when it
    /// is the protagonist the remote player plays (or they play `Any`): a bot
    /// (model 0) shows the real other protagonist, dressed as the game has them.
    Secondary,
    /// The known model of the remote player's role (in build 1.0.2.1):
    /// the right protagonist at once, before the secondary ped is ever seen.
    KnownRole,
    /// This player's own character: last resort, for a role of `Any` only.
    Local,
    /// Nothing known yet.
    None,
}

/// The (model, outfit) a stand-in is made as.
///
/// 1. `RoleOverride` (when `prefer_role_model` is true): if both players are
///    assigned complementary roles (`Primary` vs `Secondary`), yet the remote
///    game sent the exact same playable model as the local player, render the
///    remote stand-in as their assigned role's known model (using the seen
///    secondary's outfit when it matches).
/// 2. `Remote`: the live model the remote game sent (a later chapter or patch
///    may change it).
/// 3. `Secondary`: the other protagonist seen in this world, if it is the
///    remote player's role (or their role is `Any`).
/// 4. `KnownRole`: the known model of their role.
/// 5. `Local`: this player's own model, only for a role of `Any`.
pub fn choose_model(
    remote: (u64, u32),
    remote_role: u8,
    secondary: Option<(u64, u32)>,
    local: (u64, u32),
    local_role: u8,
    prefer_role_model: bool,
) -> (u64, u32, ModelFrom) {
    use crate::protagonist::{ROLE_ANY, complement, is_playable_model, known_model_for_role, known_role_for_model};
    if prefer_role_model
        && is_playable_model(remote.0)
        && is_playable_model(local.0)
        && remote.0 == local.0
        && local_role != ROLE_ANY
        && remote_role == complement(local_role)
    {
        let known = known_model_for_role(remote_role);
        if known != 0 && known != local.0 {
            let outfit = secondary.filter(|s| s.0 == known).map_or(0, |s| s.1);
            return (known, outfit, ModelFrom::RoleOverride);
        }
    }
    if is_playable_model(remote.0) {
        return (remote.0, remote.1, ModelFrom::Remote);
    }
    if let Some((m, o)) = secondary.filter(|s| is_playable_model(s.0) && (remote_role == ROLE_ANY || known_role_for_model(s.0) == Some(remote_role))) {
        return (m, o, ModelFrom::Secondary);
    }
    let known = known_model_for_role(remote_role);
    if known != 0 {
        return (known, 0, ModelFrom::KnownRole);
    }
    if remote_role == ROLE_ANY && is_playable_model(local.0) {
        return (local.0, local.1, ModelFrom::Local);
    }
    (0, 0, ModelFrom::None)
}

/// Stand-in lifecycle reaction to changes in the remote player's `DEAD` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeathAction {
    None,
    /// Remote player just died: drop invincibility and set stand-in health to 0.
    Kill,
    /// Remote player respawned: recreate the stand-in alive and invincible.
    Respawn,
}

/// Decides how a stand-in should react to the remote `DEAD` flag transition.
pub fn death_transition(was_dead: bool, is_dead: bool) -> DeathAction {
    match (was_dead, is_dead) {
        (false, true) => DeathAction::Kill,
        (true, false) => DeathAction::Respawn,
        _ => DeathAction::None,
    }
}

/// Whether the other protagonist, as `GET_SECONDARY_PLAYER_PED` gives
/// them, is in play: a character out of play is parked off the map.
pub fn secondary_in_play(z: f32) -> bool {
    z.is_finite() && (-100.0..=3000.0).contains(&z)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(pos: Vec3, vel: Vec3, heading: f32, gait: u8) -> PlayerSnapshot {
        PlayerSnapshot { position: pos, velocity: vel, heading, gait, ..PlayerSnapshot::default() }
    }

    #[test]
    fn a_moving_player_is_led_ahead_at_their_pace() {
        let t = Tune::DEFAULT;
        // Running north at 4.2 m/s, stand-in right on them.
        let s = state([0.0, 0.0, 10.0], [0.0, 4.2, 0.0], 0.0, 2);
        let w = walk_for(&s, [0.0, 0.0, 10.0], 0.0, &t).expect("a walk");
        assert_eq!(w.heading, ANY_HEADING);
        assert!((w.to[1] - 8.4).abs() < 1e-4 && w.to[0].abs() < 1e-4, "{:?}", w.to);
        assert_eq!(w.pace, 2.0);
        // 3 m behind: faster.
        let w = walk_for(&s, [0.0, -3.0, 10.0], 0.0, &t).unwrap();
        assert_eq!(w.pace, 3.0);
        // Ahead: slower (but never below 0.5).
        let w = walk_for(&s, [0.0, 3.0, 10.0], 0.0, &t).unwrap();
        assert!(w.pace < 2.0 && w.pace >= 0.5, "{}", w.pace);
        // Starting to walk while still slow: along their heading (west = pi/2).
        let s = state([0.0; 3], [0.0; 3], std::f32::consts::FRAC_PI_2, 1);
        let w = walk_for(&s, [0.0; 3], 0.0, &t).unwrap();
        assert!(w.to[0] < -3.9 && w.to[1].abs() < 1e-3, "{:?}", w.to);
    }

    #[test]
    fn a_still_player_is_walked_to_and_turned_then_left_alone() {
        let t = Tune::DEFAULT;
        let s = state([5.0, 5.0, 0.0], [0.0; 3], 1.0, GAIT_STILL);
        assert_eq!(walk_for(&s, [5.0, 5.1, 0.0], 1.05, &t), None, "close enough");
        let w = walk_for(&s, [5.0, 6.0, 0.0], 1.0, &t).unwrap();
        assert_eq!((w.to, w.pace, w.heading), ([5.0, 5.0, 0.0], 1.0, 1.0));
        assert_eq!(walk_for(&s, [9.0, 5.0, 0.0], 1.0, &t).unwrap().pace, 2.0, "far: run");
        assert!(walk_for(&s, [5.0, 5.0, 0.0], 1.0 + 0.5, &t).is_some(), "turned");
    }

    #[test]
    fn walks_are_retold_only_when_they_change_enough() {
        let t = Tune::DEFAULT;
        let a = Walk { to: [0.0, 10.0, 0.0], pace: 2.0, heading: ANY_HEADING };
        assert!(worth_telling(None, &a, &t));
        assert!(!worth_telling(Some(&a), &Walk { to: [0.0, 11.0, 0.0], ..a }, &t));
        assert!(worth_telling(Some(&a), &Walk { to: [0.0, 12.0, 0.0], ..a }, &t));
        assert!(worth_telling(Some(&a), &Walk { pace: 2.25, ..a }, &t));
        let stop = Walk { to: [0.0, 10.0, 0.0], pace: 1.0, heading: 0.5 };
        assert!(changes_kind(Some(&a), &stop));
        assert!(!changes_kind(Some(&a), &a));
        assert!(worth_telling(Some(&stop), &Walk { heading: 0.8, ..stop }, &t));
        assert!(!worth_telling(Some(&stop), &Walk { heading: 0.6, ..stop }, &t));
    }

    #[test]
    fn the_go_straight_record_is_laid_out_as_the_title_reads_it() {
        let w = Walk { to: [1.5, -2.0, 30.25], pace: 2.0, heading: ANY_HEADING };
        let c = walk_cells(&w);
        let f = |cell: u64, hi: bool| f32::from_bits(if hi { (cell >> 32) as u32 } else { cell as u32 });
        assert_eq!((f(c[0], false), f(c[0], true), f(c[1], false)), (1.5, -2.0, 30.25));
        assert_eq!(f(c[1], true), 0.0, "fourth float");
        assert_eq!(f(c[2], false), 2.0, "pace at +0x10");
        assert_eq!((c[2] >> 32) as u32 as i32, -1, "no time limit at +0x14");
        assert_eq!(c[3] as u32, 0, "flag at +0x18");
        assert_eq!(f(c[3], true), 0.5, "distance at +0x1c");
        assert_eq!(f(c[4], false), ANY_HEADING, "heading at +0x20");
        assert!(c[5..].iter().all(|x| *x == 0));
    }

    #[test]
    fn paces_follow_speeds_and_tuning_reads_lines() {
        let t = Tune::DEFAULT;
        assert_eq!(t.pace(0.0), 0.0);
        assert_eq!(t.pace(1.75), 1.0);
        assert_eq!(t.pace(4.2), 2.0);
        assert_eq!(t.pace(7.0), 3.0);
        assert_eq!(t.pace(20.0), 3.0);
        assert!((t.pace(2.975) - 1.5).abs() < 1e-4);
        let tuned = t.with("warp_m = 20\nlead_s=1.5\nbogus=3\nwalk_ms=x\ncatch_up=inf\ncar_pull=2.5\ncar_warp_m=18");
        assert_eq!((tuned.warp_m, tuned.lead_s, tuned.walk_ms, tuned.catch_up), (20.0, 1.5, 1.75, 0.35));
        assert_eq!((tuned.car_pull, tuned.car_warp_m), (2.5, 18.0));
        assert!((turn(0.1, std::f32::consts::TAU - 0.1) - 0.2).abs() < 1e-5);
    }

    #[test]
    fn a_stand_in_is_made_as_the_right_protagonist_at_once() {
        use crate::protagonist::{MODEL_PRIMARY, MODEL_SECONDARY, ROLE_ANY, ROLE_PRIMARY, ROLE_SECONDARY};
        let local = (MODEL_PRIMARY, 1);
        let secondary_seen = Some((MODEL_SECONDARY, 7));
        // The live model from the remote game wins when distinct from local.
        assert_eq!(choose_model((0x3333, 3), ROLE_SECONDARY, secondary_seen, local, ROLE_PRIMARY, true), (0x3333, 3, ModelFrom::Remote));
        // Complementary roles yet remote sent the exact same model as local (same save before switching):
        // override to their assigned role's protagonist model (picking secondary's outfit if known).
        assert_eq!(
            choose_model((MODEL_PRIMARY, 0), ROLE_SECONDARY, secondary_seen, local, ROLE_PRIMARY, true),
            (MODEL_SECONDARY, 7, ModelFrom::RoleOverride)
        );
        assert_eq!(
            choose_model((MODEL_PRIMARY, 0), ROLE_SECONDARY, None, local, ROLE_PRIMARY, true),
            (MODEL_SECONDARY, 0, ModelFrom::RoleOverride)
        );
        // Opt-out via LARP_COOP_EXACT_REMOTE_MODEL=1 keeps the exact remote model.
        assert_eq!(
            choose_model((MODEL_PRIMARY, 0), ROLE_SECONDARY, secondary_seen, local, ROLE_PRIMARY, false),
            (MODEL_PRIMARY, 0, ModelFrom::Remote)
        );
        // A bot playing the secondary role with the secondary ped seen: that ped (its outfit too).
        assert_eq!(choose_model((0, 0), ROLE_SECONDARY, secondary_seen, local, ROLE_PRIMARY, true), (MODEL_SECONDARY, 7, ModelFrom::Secondary));
        // The live run's case: the secondary ped not seen yet. Before, a clone of
        // the local primary was made and remade 2 s later; now the secondary at once.
        assert_eq!(choose_model((0, 0), ROLE_SECONDARY, None, local, ROLE_PRIMARY, true), (MODEL_SECONDARY, 0, ModelFrom::KnownRole));
        // A secondary that is the other protagonist than the remote's role is not used.
        assert_eq!(
            choose_model((0, 0), ROLE_PRIMARY, secondary_seen, (MODEL_SECONDARY, 1), ROLE_SECONDARY, true),
            (MODEL_PRIMARY, 0, ModelFrom::KnownRole)
        );
        // Role Any: the secondary, else the local model as last resort.
        assert_eq!(choose_model((0, 0), ROLE_ANY, Some((0x2222, 2)), local, ROLE_PRIMARY, true), (0x2222, 2, ModelFrom::Secondary));
        assert_eq!(choose_model((0, 0), ROLE_ANY, None, (0x1111, 1), ROLE_ANY, true), (0x1111, 1, ModelFrom::Local));
        assert_eq!(choose_model((0, 0), ROLE_ANY, Some((0, 5)), (0x1111, 1), ROLE_ANY, true), (0x1111, 1, ModelFrom::Local));
        assert_eq!(choose_model((0, 0), ROLE_ANY, None, (0, 0), ROLE_ANY, true), (0, 0, ModelFrom::None));
        // An unknown role byte with nothing else known: nothing.
        assert_eq!(choose_model((0, 0), 9, None, local, ROLE_PRIMARY, true), (0, 0, ModelFrom::None));
        assert!(secondary_in_play(31.0));
        assert!(!secondary_in_play(-200.0) && !secondary_in_play(5000.0) && !secondary_in_play(f32::NAN));
    }

    #[test]
    fn death_transitions_trigger_kill_and_respawn_once() {
        assert_eq!(death_transition(false, false), DeathAction::None);
        assert_eq!(death_transition(false, true), DeathAction::Kill);
        assert_eq!(death_transition(true, true), DeathAction::None);
        assert_eq!(death_transition(true, false), DeathAction::Respawn);
    }
}
