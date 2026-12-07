//! Smooth on-foot stand-in movement and protagonist selection (v2 Phase 1).
//!
//! Pure logic driven by interpolated [`RemotePlayerSlot`] snapshots from
//! `coop-client`. Intentionally excludes `TaskClimb` / `CurbAssist` in Phase 1
//! for maximum crash safety.

use coop_ipc::RemotePlayerSlot;
use coop_proto::pflag;

pub type Vec3 = [f32; 3];

pub const ANY_HEADING: f32 = 40_000.0;
pub const TURN: f32 = 0.2;
pub const STAND_WITHIN_M: f32 = 0.6;
pub const STAND_SPEED: f32 = 0.35;
pub const STAND_TURN: f32 = 0.35;
pub const STUCK_GAP_M: f32 = 1.5;
pub const STUCK_MOVED_M: f32 = 0.3;
pub const STUCK_MS: f64 = 1500.0;
pub const STUCK_LOG_MS: f64 = 5000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tune {
    pub lead_s: f32,
    pub lead_min_m: f32,
    pub every_ms: f32,
    pub retell_m: f32,
    pub walk_ms: f32,
    pub run_ms: f32,
    pub sprint_ms: f32,
    pub catch_up: f32,
    pub warp_m: f32,
}

impl Tune {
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
    };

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
                _ => {}
            }
        }
        self
    }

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

pub fn turn(a: f32, b: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    ((b - a + 3.0 * PI).rem_euclid(TAU) - PI).abs()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    pub to: Vec3,
    pub pace: f32,
    pub heading: f32,
}

pub fn walk_for(slot: &RemotePlayerSlot, here: Vec3, facing: f32, tune: &Tune) -> Option<Walk> {
    if slot.flags & pflag::PAUSED != 0 {
        let off = far(here, slot.pos);
        return (off > 0.35 || turn(facing, slot.heading) > TURN).then_some(Walk {
            to: slot.pos,
            pace: if off > 3.0 { 2.0 } else { 1.0 },
            heading: slot.heading,
        });
    }
    let vel_speed = slot.vel[0].hypot(slot.vel[1]);
    let speed = vel_speed.max(slot.move_speed);
    if speed > 0.5 || slot.flags & pflag::SPRINT != 0 {
        let way = if vel_speed > 0.5 {
            [slot.vel[0] / vel_speed, slot.vel[1] / vel_speed]
        } else {
            [-slot.heading.sin(), slot.heading.cos()]
        };
        let lead = (speed * tune.lead_s).max(tune.lead_min_m);
        let to = [slot.pos[0] + way[0] * lead, slot.pos[1] + way[1] * lead, slot.pos[2]];
        let behind = (slot.pos[0] - here[0]) * way[0] + (slot.pos[1] - here[1]) * way[1];
        let mut base = tune.pace(speed.max(0.5 * tune.walk_ms));
        if slot.flags & pflag::SPRINT != 0 {
            base = base.max(2.75);
        }
        let pace = (base + (behind * tune.catch_up).clamp(-0.6, 1.2)).clamp(0.5, 3.0);
        return Some(Walk { to, pace: (pace * 4.0).round() / 4.0, heading: ANY_HEADING });
    }
    let off = far(here, slot.pos);
    (off > 0.35 || turn(facing, slot.heading) > TURN).then_some(Walk {
        to: slot.pos,
        pace: if off > 3.0 { 2.0 } else { 1.0 },
        heading: slot.heading,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Foot {
    Walk(Walk),
    Turn(Walk),
    StandStill,
    Nothing,
}

pub fn foot_plan(slot: &RemotePlayerSlot, here: Vec3, facing: f32, standing: bool, tune: &Tune) -> Foot {
    let speed = slot.vel[0].hypot(slot.vel[1]).max(slot.move_speed);
    let still = (slot.flags & pflag::PAUSED != 0) || (speed < STAND_SPEED && slot.flags & pflag::SPRINT == 0);
    if !still || far(here, slot.pos) > STAND_WITHIN_M {
        return match walk_for(slot, here, facing, tune) {
            Some(w) => Foot::Walk(w),
            None if standing => Foot::Nothing,
            None => Foot::StandStill,
        };
    }
    if turn(facing, slot.heading) > STAND_TURN {
        return Foot::Turn(Walk { to: slot.pos, pace: 1.0, heading: slot.heading });
    }
    if standing { Foot::Nothing } else { Foot::StandStill }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StuckWatch {
    anchor: Option<(Vec3, f64)>,
    logged_ms: Option<f64>,
    pub unlogged: u32,
}

impl StuckWatch {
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

    pub fn reset(&mut self) {
        self.anchor = None;
    }

    pub fn log_due(&mut self, now: f64) -> Option<u32> {
        if self.unlogged == 0 || self.logged_ms.is_some_and(|t| now - t < STUCK_LOG_MS) {
            return None;
        }
        self.logged_ms = Some(now);
        Some(std::mem::take(&mut self.unlogged))
    }
}

pub fn worth_telling(last: Option<&Walk>, next: &Walk, tune: &Tune) -> bool {
    let Some(last) = last else { return true };
    let moving = next.heading == ANY_HEADING;
    far(last.to, next.to) > if moving { tune.retell_m } else { 0.25 }
        || (last.pace - next.pace).abs() >= 0.25
        || (last.heading == ANY_HEADING) != moving
        || (!moving && turn(last.heading, next.heading) > TURN)
}

pub fn changes_kind(last: Option<&Walk>, next: &Walk) -> bool {
    last.is_some_and(|l| (l.heading == ANY_HEADING) != (next.heading == ANY_HEADING))
}

/// Ten 8-byte cells for `TASK_GO_STRAIGHT_TO_COORD` (build 1.0.2.1).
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFrom {
    Remote,
    RoleOverride,
    Secondary,
    KnownRole,
    Local,
    None,
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeathAction {
    None,
    Kill,
    Respawn,
}

pub fn death_transition(was_dead: bool, is_dead: bool) -> DeathAction {
    match (was_dead, is_dead) {
        (false, true) => DeathAction::Kill,
        (true, false) => DeathAction::Respawn,
        _ => DeathAction::None,
    }
}

pub fn secondary_in_play(z: f32) -> bool {
    z.is_finite() && (-100.0..=3000.0).contains(&z)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(pos: Vec3, vel: Vec3, heading: f32, flags: u16) -> RemotePlayerSlot {
        let speed = vel[0].hypot(vel[1]);
        RemotePlayerSlot { active: 1, pos, vel, heading, move_speed: speed, flags, ..RemotePlayerSlot::default() }
    }

    #[test]
    fn moving_player_is_led_ahead_at_their_pace() {
        let t = Tune::DEFAULT;
        let s = slot([0.0, 0.0, 10.0], [0.0, 4.2, 0.0], 0.0, 0);
        let w = walk_for(&s, [0.0, 0.0, 10.0], 0.0, &t).unwrap();
        assert_eq!(w.heading, ANY_HEADING);
        assert!((w.to[1] - 2.94).abs() < 1e-4);
        assert_eq!(w.pace, 2.0);
        // Sprinting forces high pace.
        let sp = slot([0.0, 0.0, 10.0], [0.0, 3.0, 0.0], 0.0, pflag::SPRINT);
        assert!(walk_for(&sp, [0.0, 0.0, 10.0], 0.0, &t).unwrap().pace >= 2.75);
    }

    #[test]
    fn still_and_paused_players_stand_idle() {
        let t = Tune::DEFAULT;
        let s = slot([5.0, 0.0, 0.0], [0.0; 3], 1.0, pflag::PAUSED);
        assert_eq!(foot_plan(&s, [5.0, 0.0, 0.0], 1.0, false, &t), Foot::StandStill);
        assert_eq!(foot_plan(&s, [5.0, 0.0, 0.0], 1.0, true, &t), Foot::Nothing);
    }

    #[test]
    fn stuck_watch_triggers_warp_after_timeout() {
        let mut sw = StuckWatch::default();
        assert!(!sw.step([0.0; 3], [5.0, 0.0, 0.0], true, 0.0));
        assert!(!sw.step([0.1, 0.0, 0.0], [5.0, 0.0, 0.0], true, STUCK_MS - 1.0));
        assert!(sw.step([0.1, 0.0, 0.0], [5.0, 0.0, 0.0], true, STUCK_MS));
        assert_eq!(sw.log_due(STUCK_MS), Some(1));
    }
}
