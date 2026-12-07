//! How a remote player's stand-in is moved on foot, and which character it
//! is made as. Pure: computed from the interpolated remote state the bridge
//! writes into the shared file; the DLL only turns the result into script
//! commands.
//!
//! On foot the stand-in is walked with the title's "go straight to this
//! point" task towards a point well ahead of the player on their way, at the
//! pace of their speed (faster while behind), and to where they stand,
//! facing as they face, once they stop. Farther than [`Tune::warp_m`] it is
//! put where it should be.
//!
//! Once there ([`foot_plan`]): one "stand still" order, then it is left alone
//! so the title plays its own idle animations (no walk orders that reset
//! them); it is turned (walking round, never snapped) only when the player
//! has turned more than [`STAND_TURN`]. A stand-in told to walk that stays
//! put short of where it should be ([`StuckWatch`]: a door closed only in
//! this game, a railing, a parked car) is put there.
//!
//! Adapted from earlier GPL-3.0-or-later co-op implementations.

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
    /// Sized for ~130 ms RTT: a walk is told again at most every 200 ms (fast
    /// enough for curves, slow enough never to restart a walk animation),
    /// towards a point 0.7 s of their speed ahead (at least 1.5 m), when it
    /// moved 0.6 m: turns follow at once and nothing overshoots.
    pub const DEFAULT: Tune = Tune {
        lead_s: 0.7,
        lead_min_m: 1.5,
        every_ms: 200.0,
        retell_m: 0.6,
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

/// A still player's stand-in this near them (m) stands, if they are slower
/// than [`STAND_SPEED`] (m/s); it is turned when facing more than
/// [`STAND_TURN`] (radians, ~20 degrees) off their heading.
pub const STAND_WITHIN_M: f32 = 0.6;
pub const STAND_SPEED: f32 = 0.35;
pub const STAND_TURN: f32 = 0.35;

/// What a stand-in on foot is told.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Foot {
    /// Walk (or run) as [`Walk`] says.
    Walk(Walk),
    /// Turn where it stands towards `heading` of the walk: walked round to
    /// the player's place facing as they face, never snapped.
    Turn(Walk),
    /// Stand still, once, and be left to the title's idle animations.
    StandStill,
    /// Nothing new: it stands, as it should.
    Nothing,
}

/// The order for a remote player in `state` whose stand-in is at `here`
/// facing `facing`; `standing`: it already has its stand-still order.
pub fn foot_plan(state: &PlayerSnapshot, here: Vec3, facing: f32, standing: bool, tune: &Tune) -> Foot {
    let speed = state.velocity[0].hypot(state.velocity[1]);
    let still = state.gait == GAIT_STILL && speed < STAND_SPEED;
    if !still || far(here, state.position) > STAND_WITHIN_M {
        return match walk_for(state, here, facing, tune) {
            Some(w) => Foot::Walk(w),
            None if standing => Foot::Nothing,
            None => Foot::StandStill,
        };
    }
    if turn(facing, state.heading) > STAND_TURN {
        return Foot::Turn(Walk { to: state.position, pace: 1.0, heading: state.heading });
    }
    if standing { Foot::Nothing } else { Foot::StandStill }
}

/// A stand-in this far (m) from where it should be while told to walk
/// there, that moved less than [`STUCK_MOVED_M`] for [`STUCK_MS`], is stuck.
pub const STUCK_GAP_M: f32 = 1.5;
pub const STUCK_MOVED_M: f32 = 0.3;
pub const STUCK_MS: f64 = 1500.0;
/// Stuck stand-ins are logged at most this often (ms).
pub const STUCK_LOG_MS: f64 = 5000.0;

/// Tells a stand-in walking into something only this game has (a door
/// closed here, a railing, a parked car) from one still on its way.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StuckWatch {
    /// Where it was when it last moved, and when.
    anchor: Option<(Vec3, f64)>,
    logged_ms: Option<f64>,
    /// Stuck stand-ins put right since the last log line.
    pub unlogged: u32,
}

impl StuckWatch {
    /// `here`: the stand-in; `target`: where the player is; `walking`: it is
    /// under a walk order. True (once) when it is stuck: put it there.
    pub fn step(&mut self, here: Vec3, target: Vec3, walking: bool, now: f64) -> bool {
        let anchor = match self.anchor {
            Some((at, since)) if walking && far(here, target) >= STUCK_GAP_M && far(here, at) <= STUCK_MOVED_M => (at, since),
            _ => {
                self.anchor = Some((here, now));
                return false;
            }
        };
        if now - anchor.1 < STUCK_MS {
            return false;
        }
        self.anchor = None;
        self.unlogged += 1;
        true
    }

    /// Forgets where it was (it was put somewhere, or stopped walking).
    pub fn reset(&mut self) {
        self.anchor = None;
    }

    /// How many were put right since the last line, when one is due (at most
    /// every [`STUCK_LOG_MS`]).
    pub fn log_due(&mut self, now: f64) -> Option<u32> {
        if self.unlogged == 0 || self.logged_ms.is_some_and(|t| now - t < STUCK_LOG_MS) {
            return None;
        }
        self.logged_ms = Some(now);
        Some(std::mem::take(&mut self.unlogged))
    }
}

/// A stand-in walking up to a curb or a low ledge it cannot step onto
/// climbs it ([`CurbAssist`]) before [`StuckWatch`] would put it there: the
/// player is this near on the map (m), this much higher (m), and the
/// stand-in nearly still (m/s); at most once per [`CURB_COOLDOWN_MS`].
pub const CURB_NEAR_M: f32 = 1.5;
pub const CURB_DZ_MIN_M: f32 = 0.25;
pub const CURB_DZ_MAX_M: f32 = 1.2;
pub const CURB_STALL_SPEED: f32 = 0.4;
pub const CURB_COOLDOWN_MS: f64 = 2500.0;

/// One climb order for a stand-in stalled at a curb (see [`CURB_NEAR_M`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CurbAssist {
    last_ms: Option<f64>,
}

impl CurbAssist {
    /// `here`: the stand-in, `speed` its speed on the map; `target`: where the
    /// player is; `walking`: it is under a walk order (a stand-in left
    /// standing beside a player on a curb never climbs); `hold`: a copied
    /// jump or climb still plays (never a second order on top of it).
    /// Whether to climb now.
    pub fn step(&mut self, here: Vec3, target: Vec3, speed: f32, walking: bool, hold: bool, now: f64) -> bool {
        if hold {
            return false;
        }
        let flat = (target[0] - here[0]).hypot(target[1] - here[1]);
        let dz = target[2] - here[2];
        let stalled = walking && flat < CURB_NEAR_M && (CURB_DZ_MIN_M..=CURB_DZ_MAX_M).contains(&dz) && speed < CURB_STALL_SPEED;
        if !stalled || self.last_ms.is_some_and(|t| now - t < CURB_COOLDOWN_MS) {
            return false;
        }
        self.last_ms = Some(now);
        true
    }

    pub fn reset(&mut self) {
        self.last_ms = None;
    }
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
        // Running north at 4.2 m/s, stand-in right on them: 0.7 s ahead.
        let s = state([0.0, 0.0, 10.0], [0.0, 4.2, 0.0], 0.0, 2);
        let w = walk_for(&s, [0.0, 0.0, 10.0], 0.0, &t).expect("a walk");
        assert_eq!(w.heading, ANY_HEADING);
        assert!((w.to[1] - 2.94).abs() < 1e-4 && w.to[0].abs() < 1e-4, "{:?}", w.to);
        assert_eq!(w.pace, 2.0);
        // 3 m behind: faster.
        let w = walk_for(&s, [0.0, -3.0, 10.0], 0.0, &t).unwrap();
        assert_eq!(w.pace, 3.0);
        // Ahead: slower (but never below 0.5).
        let w = walk_for(&s, [0.0, 3.0, 10.0], 0.0, &t).unwrap();
        assert!(w.pace < 2.0 && w.pace >= 0.5, "{}", w.pace);
        // Starting to walk while still slow: along their heading (west = pi/2), at least 1.5 m.
        let s = state([0.0; 3], [0.0; 3], std::f32::consts::FRAC_PI_2, 1);
        let w = walk_for(&s, [0.0; 3], 0.0, &t).unwrap();
        assert!((w.to[0] + 1.5).abs() < 1e-4 && w.to[1].abs() < 1e-3, "{:?}", w.to);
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
        assert!(!worth_telling(Some(&a), &Walk { to: [0.0, 10.5, 0.0], ..a }, &t));
        assert!(worth_telling(Some(&a), &Walk { to: [0.0, 10.7, 0.0], ..a }, &t), "0.6 m: retold");
        assert!(worth_telling(Some(&a), &Walk { pace: 2.25, ..a }, &t));
        let stop = Walk { to: [0.0, 10.0, 0.0], pace: 1.0, heading: 0.5 };
        assert!(changes_kind(Some(&a), &stop));
        assert!(!changes_kind(Some(&a), &a));
        assert!(worth_telling(Some(&stop), &Walk { heading: 0.8, ..stop }, &t));
        assert!(!worth_telling(Some(&stop), &Walk { heading: 0.6, ..stop }, &t));
    }

    #[test]
    fn the_defaults_suit_a_130_ms_link() {
        let t = Tune::DEFAULT;
        assert_eq!((t.every_ms, t.lead_s, t.lead_min_m, t.retell_m), (200.0, 0.7, 1.5, 0.6));
        assert_eq!((t.warp_m, t.car_warp_m, t.car_pull), (15.0, 15.0, 4.0));
        // A tuning file written for the old defaults still reads the same way.
        let old = t.with("every_ms=500\nlead_s=2\nlead_min_m=4\nretell_m=1.5");
        assert_eq!((old.every_ms, old.lead_s, old.lead_min_m, old.retell_m), (500.0, 2.0, 4.0, 1.5));
        // Walking at 1.75 m/s, the point moves 0.35 m per 200 ms: retold every other look at most.
        let s = state([0.0; 3], [0.0, 1.75, 0.0], 0.0, 1);
        let a = walk_for(&s, [0.0; 3], 0.0, &t).unwrap();
        let s2 = state([0.0, 0.35, 0.0], [0.0, 1.75, 0.0], 0.0, 1);
        let b = walk_for(&s2, [0.0, 0.35, 0.0], 0.0, &t).unwrap();
        assert!(!worth_telling(Some(&a), &b, &t));
        let s3 = state([0.0, 0.7, 0.0], [0.0, 1.75, 0.0], 0.0, 1);
        assert!(worth_telling(Some(&a), &walk_for(&s3, [0.0, 0.7, 0.0], 0.0, &t).unwrap(), &t));
    }

    #[test]
    fn a_still_player_s_stand_in_stands_once_and_turns_only_when_they_turn() {
        let t = Tune::DEFAULT;
        let s = state([5.0, 5.0, 0.0], [0.0; 3], 1.0, GAIT_STILL);
        // Right there, facing right: one stand-still order, then nothing.
        assert_eq!(foot_plan(&s, [5.0, 5.4, 0.0], 1.1, false, &t), Foot::StandStill);
        assert_eq!(foot_plan(&s, [5.0, 5.4, 0.0], 1.1, true, &t), Foot::Nothing);
        // Small turns are left to the idle animations; more than 0.35 rad: turned, not snapped.
        assert_eq!(foot_plan(&s, [5.0, 5.4, 0.0], 1.3, true, &t), Foot::Nothing);
        assert_eq!(
            foot_plan(&s, [5.0, 5.4, 0.0], 1.4, true, &t),
            Foot::Turn(Walk { to: [5.0, 5.0, 0.0], pace: 1.0, heading: 1.0 })
        );
        // Across the 0/2pi seam the short way counts.
        let north = state([0.0; 3], [0.0; 3], 0.1, GAIT_STILL);
        assert_eq!(foot_plan(&north, [0.0; 3], std::f32::consts::TAU - 0.1, true, &t), Foot::Nothing);
        // Farther than 0.6 m: walked there, facing as they face.
        assert_eq!(foot_plan(&s, [5.0, 6.0, 0.0], 1.0, true, &t), Foot::Walk(Walk { to: [5.0, 5.0, 0.0], pace: 1.0, heading: 1.0 }));
        // Drifting slowly (0.4 m/s) is not standing.
        let drift = state([5.0, 5.0, 0.0], [0.0, 0.4, 0.0], 1.0, GAIT_STILL);
        assert!(!matches!(foot_plan(&drift, [5.0, 5.4, 0.0], 1.0, false, &t), Foot::StandStill));
        // Moving: a walk, whatever it was doing.
        let run = state([0.0; 3], [0.0, 4.2, 0.0], 0.0, 2);
        assert!(matches!(foot_plan(&run, [0.0; 3], 0.0, true, &t), Foot::Walk(w) if w.heading == ANY_HEADING));
    }

    #[test]
    fn a_stand_in_walking_into_something_only_here_is_put_where_it_should_be() {
        let mut w = StuckWatch::default();
        let target = [10.0, 0.0, 0.0];
        // Blocked 3 m short: it creeps 0.1 m in 1.5 s.
        assert!(!w.step([7.0, 0.0, 0.0], target, true, 0.0));
        assert!(!w.step([7.05, 0.0, 0.0], target, true, 800.0));
        assert!(!w.step([7.1, 0.0, 0.0], target, true, 1499.0));
        assert!(w.step([7.1, 0.0, 0.0], target, true, 1500.0), "stuck");
        assert!(!w.step([7.1, 0.0, 0.0], target, true, 1510.0), "once, then watched afresh");
        assert_eq!(w.log_due(1510.0), Some(1));
        assert_eq!(w.log_due(1520.0), None, "nothing new to say");
        // Moving on its way is never stuck.
        let mut w = StuckWatch::default();
        for k in 0..40 {
            let x = k as f32 * 0.2;
            assert!(!w.step([x, 0.0, 0.0], [x + 3.0, 0.0, 0.0], true, f64::from(k) * 100.0));
        }
        // Close enough, or not walking (standing, a jump held): never stuck.
        let mut w = StuckWatch::default();
        for k in 0..40 {
            assert!(!w.step([9.0, 0.0, 0.0], target, true, f64::from(k) * 100.0), "1 m short");
            assert!(!w.step([0.0, 0.0, 0.0], target, false, f64::from(k) * 100.0 + 50.0), "not walking");
        }
        // Logged at most every 5 s, counting those in between.
        let mut w = StuckWatch::default();
        let mut stuck = 0;
        for k in 0..100 {
            let now = f64::from(k) * 100.0;
            if w.step([0.0; 3], target, true, now) {
                stuck += 1;
            }
            if let Some(n) = w.log_due(now) {
                assert!(n >= 1);
            }
        }
        assert!(stuck >= 6, "{stuck}");
        assert!(w.unlogged > 0, "the ones after the last line wait for the next");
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

    #[test]
    fn a_stand_in_stalled_at_a_curb_climbs_it_once_per_cooldown() {
        let here = [0.0, 0.0, 10.0];
        let curb = [1.0, 0.3, 10.4];
        let mut c = CurbAssist::default();
        assert!(c.step(here, curb, 0.1, true, false, 0.0), "0.4 m up, 1 m away, stalled: climb");
        assert!(!c.step(here, curb, 0.1, true, false, CURB_COOLDOWN_MS - 1.0), "cooldown");
        assert!(c.step(here, curb, 0.1, true, false, CURB_COOLDOWN_MS), "still stuck after the cooldown: again");
        // Low wall up to 1.2 m: climbed; anything taller is a wall for StuckWatch.
        let mut c = CurbAssist::default();
        assert!(c.step(here, [0.5, 0.0, 11.2], 0.0, true, false, 0.0));
        let mut c = CurbAssist::default();
        assert!(!c.step(here, [0.5, 0.0, 11.3], 0.0, true, false, 0.0), "too tall");
        // Flat ground, a small step it walks up by itself, or a drop: never.
        assert!(!c.step(here, [1.0, 0.0, 10.0], 0.0, true, false, 0.0), "flat");
        assert!(!c.step(here, [1.0, 0.0, 10.2], 0.0, true, false, 0.0), "a step the walk takes");
        assert!(!c.step(here, [1.0, 0.0, 9.0], 0.0, true, false, 0.0), "a drop");
        // Still moving (walking up a slope), too far, or not trying to get there: never.
        assert!(!c.step(here, curb, 0.5, true, false, 0.0), "moving");
        assert!(!c.step(here, [1.6, 0.0, 10.4], 0.0, true, false, 0.0), "too far on the map");
        assert!(!c.step(here, curb, 0.0, false, false, 0.0), "standing beside a player on a curb");
        c.reset();
        assert!(c.step(here, curb, 0.0, true, false, 0.0));
        // A copied jump or climb still playing: never a curb climb on top of it.
        let mut c = CurbAssist::default();
        assert!(!c.step(here, curb, 0.0, true, true, 0.0));
        assert!(c.step(here, curb, 0.0, true, false, 10.0), "once the hold is over");
        const { assert!(CURB_COOLDOWN_MS == 2500.0) };
    }
}
