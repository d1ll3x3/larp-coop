//! A deterministic synthetic player for solo and chaos tests.
//!
//! The bot goes round a circle (counter-clockwise, seen from above) about a
//! centre: the given point, or the local player when the bridge knows where
//! they are ([`Follow`] re-centres the orbit smoothly when the player walks
//! away). It cycles through its phases:
//!
//! - on foot ([`FOOT_PHASES`]): walk 5 s, run 4 s, stand 2 s;
//! - vehicle demo ([`VEHICLE_DEMO_PHASES`]): walk 2 s, run 2 s, drive 4 s,
//!   in a vehicle (driver's seat) at [`Bot::car_speed`] along the same circle.
//!
//! Its heading is the circle's tangent (the title's heading 0 is north, +y,
//! counting counter-clockwise, so on a counter-clockwise circle at angle
//! `theta` the heading is `theta` itself; a vehicle's yaw likewise).
//!
//! Where it is depends only on the wall clock (ms since the Unix epoch), so
//! any process on the same machine can compute the truth for a moment
//! (`coop-bridge qa-track` does, to measure convergence under chaos).

use crate::{Gait, PlayerState, Protagonist, VehicleState, flag};

/// What the bot does in a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Foot(Gait),
    Drive,
}

/// (motion, duration ms, speed factor of the base speed; driving uses `car_speed`).
pub type Phase = (Motion, u64, f64);

pub const FOOT_PHASES: [Phase; 3] = [(Motion::Foot(Gait::Walk), 5_000, 1.0), (Motion::Foot(Gait::Run), 4_000, 2.0), (Motion::Foot(Gait::Still), 2_000, 0.0)];
pub const VEHICLE_DEMO_PHASES: [Phase; 3] = [(Motion::Foot(Gait::Walk), 2_000, 1.0), (Motion::Foot(Gait::Run), 2_000, 2.0), (Motion::Drive, 4_000, 0.0)];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bot {
    pub center: [f32; 3],
    pub radius: f32,
    /// Base (walking) speed in m/s; running is twice this.
    pub speed: f32,
    pub role: Protagonist,
    pub model: u64,
    pub outfit: u32,
    /// Alternate walking and driving ([`VEHICLE_DEMO_PHASES`]).
    pub vehicle_demo: bool,
    /// Driving speed (m/s).
    pub car_speed: f32,
    /// The vehicle's model key (0: the DLL picks one it knows).
    pub vehicle_model: u64,
}

impl Default for Bot {
    fn default() -> Bot {
        Bot {
            center: [0.0; 3],
            radius: 6.0,
            speed: 2.2,
            role: Protagonist::Secondary,
            model: 0,
            outfit: 0,
            vehicle_demo: false,
            car_speed: 8.0,
            vehicle_model: 0,
        }
    }
}

impl Bot {
    pub fn phases(&self) -> &'static [Phase] {
        if self.vehicle_demo { &VEHICLE_DEMO_PHASES } else { &FOOT_PHASES }
    }

    fn cycle_ms(&self) -> u64 {
        self.phases().iter().map(|p| p.1).sum()
    }

    fn phase_speed(&self, (motion, _, k): Phase) -> f64 {
        match motion {
            Motion::Foot(_) => k * f64::from(self.speed),
            Motion::Drive => f64::from(self.car_speed),
        }
    }

    /// Metres travelled along the circle in one whole cycle.
    fn cycle_m(&self) -> f64 {
        self.phases().iter().map(|p| p.1 as f64 / 1000.0 * self.phase_speed(*p)).sum()
    }

    /// (metres travelled since the epoch, motion, speed now) at `unix_ms`.
    fn travel(&self, unix_ms: u64) -> (f64, Motion, f64) {
        let cycle = self.cycle_ms();
        let mut within = unix_ms % cycle;
        let mut metres = (unix_ms / cycle) as f64 * self.cycle_m();
        for phase in self.phases() {
            let v = self.phase_speed(*phase);
            if within < phase.1 {
                return (metres + within as f64 / 1000.0 * v, phase.0, v);
            }
            metres += phase.1 as f64 / 1000.0 * v;
            within -= phase.1;
        }
        unreachable!("within < cycle")
    }

    /// What the bot does at `unix_ms`.
    pub fn motion_at(&self, unix_ms: u64) -> Motion {
        self.travel(unix_ms).1
    }

    /// Angle round the circle (radians, 0..2pi) at `unix_ms`.
    pub fn angle_at(&self, unix_ms: u64) -> f64 {
        let (metres, _, _) = self.travel(unix_ms);
        (metres / f64::from(self.radius.max(0.1))).rem_euclid(std::f64::consts::TAU)
    }

    /// Where the bot (or its vehicle) is at `unix_ms`.
    pub fn position_at(&self, unix_ms: u64) -> [f32; 3] {
        let theta = self.angle_at(unix_ms);
        let r = f64::from(self.radius);
        [(f64::from(self.center[0]) + r * theta.cos()) as f32, (f64::from(self.center[1]) + r * theta.sin()) as f32, self.center[2]]
    }

    /// The bot's whole state at `unix_ms`, stamped with the sender clock `time_ms`.
    pub fn state_at(&self, unix_ms: u64, time_ms: u32) -> PlayerState {
        let (_, motion, v) = self.travel(unix_ms);
        let theta = self.angle_at(unix_ms);
        let (sin, cos) = theta.sin_cos();
        let position = self.position_at(unix_ms);
        let velocity = [(-sin * v) as f32, (cos * v) as f32, 0.0];
        let mut s = PlayerState {
            time_ms,
            role: self.role,
            flags: flag::SYNTHETIC,
            gait: Gait::Still,
            position,
            velocity,
            heading: theta as f32,
            health: 200,
            model: self.model,
            outfit: self.outfit,
            health_pct: 100,
            ..PlayerState::default()
        };
        match motion {
            Motion::Foot(gait) => s.gait = gait,
            Motion::Drive => {
                s.flags |= flag::IN_VEHICLE;
                s.vehicle = VehicleState { model: self.vehicle_model, position, rotation: [0.0, 0.0, theta as f32], velocity, seat: -1, ..VehicleState::default() };
            }
        }
        s
    }
}

/// Keeps a following bot's orbit near the local player: the first position
/// seen is the centre; once the player is more than [`RECENTER_M`] from it,
/// the centre glides towards them at [`RECENTER_SPEED`] m/s.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Follow {
    center: Option<[f32; 3]>,
    target: Option<[f32; 3]>,
}

pub const RECENTER_M: f32 = 25.0;
pub const RECENTER_SPEED: f32 = 4.0;

impl Follow {
    pub fn center(&self) -> Option<[f32; 3]> {
        self.center
    }

    /// The centre after `dt_s` seconds with the player at `player`.
    pub fn update(&mut self, player: [f32; 3], dt_s: f32) -> [f32; 3] {
        let Some(mut center) = self.center else {
            self.center = Some(player);
            return player;
        };
        if crate::interp::distance(center, player) > RECENTER_M {
            self.target = Some(player);
        }
        if let Some(target) = self.target {
            let gap = crate::interp::distance(center, target);
            let step = RECENTER_SPEED * dt_s.clamp(0.0, 1.0);
            if gap <= step || gap < 1e-3 {
                center = target;
                self.target = None;
            } else {
                for i in 0..3 {
                    center[i] += (target[i] - center[i]) * step / gap;
                }
            }
            self.center = Some(center);
        }
        center
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::distance;

    fn cycle_start(bot: &Bot) -> u64 {
        1_765_000_000_000u64 / bot.cycle_ms() * bot.cycle_ms()
    }

    #[test]
    fn the_bot_stays_on_its_circle_and_faces_its_way() {
        for vehicle_demo in [false, true] {
            let bot = Bot { center: [100.0, -50.0, 30.0], vehicle_demo, ..Bot::default() };
            let t0 = 1_765_000_000_000u64;
            for k in 0..400u64 {
                let s = bot.state_at(t0 + k * 37, k as u32);
                assert!((distance(s.position, bot.center) - 6.0).abs() < 1e-3);
                assert_eq!(s.role, Protagonist::Secondary);
                assert!(s.has(flag::SYNTHETIC));
                let speed = s.velocity[0].hypot(s.velocity[1]);
                if speed > 0.1 {
                    let fwd = [-s.heading.sin(), s.heading.cos()];
                    let dot = (fwd[0] * s.velocity[0] + fwd[1] * s.velocity[1]) / speed;
                    assert!(dot > 0.999, "heading vs velocity {dot}");
                }
                assert!((0.0..std::f32::consts::TAU).contains(&s.heading));
            }
        }
    }

    #[test]
    fn the_bot_cycles_through_walk_run_and_still_continuously() {
        let bot = Bot::default();
        let t0 = cycle_start(&bot);
        assert_eq!(bot.state_at(t0 + 1_000, 0).gait, Gait::Walk);
        assert_eq!(bot.state_at(t0 + 6_000, 0).gait, Gait::Run);
        assert_eq!(bot.state_at(t0 + 10_000, 0).gait, Gait::Still);
        assert_eq!(bot.state_at(t0 + 10_000, 0).velocity, [0.0, 0.0, 0.0]);
        for boundary in [t0, t0 + 5_000, t0 + 9_000, t0 + 11_000] {
            assert!(distance(bot.position_at(boundary - 1), bot.position_at(boundary)) < 0.01);
        }
        let d = distance(bot.position_at(t0 + 2_000), bot.position_at(t0 + 2_100));
        assert!((d - 0.22).abs() < 0.005, "{d}");
        let d = distance(bot.position_at(t0 + 7_000), bot.position_at(t0 + 7_100));
        assert!((d - 0.44).abs() < 0.005, "{d}");
        assert!(!bot.state_at(t0 + 7_000, 0).has(flag::IN_VEHICLE), "never drives without the demo");
    }

    #[test]
    fn the_vehicle_demo_alternates_walking_and_driving() {
        let bot = Bot { vehicle_demo: true, radius: 10.0, vehicle_model: 0xabc, ..Bot::default() };
        let t0 = cycle_start(&bot);
        let walk = bot.state_at(t0 + 1_000, 1);
        assert_eq!((walk.gait, walk.has(flag::IN_VEHICLE)), (Gait::Walk, false));
        assert_eq!(bot.motion_at(t0 + 3_000), Motion::Foot(Gait::Run));
        let car = bot.state_at(t0 + 6_000, 2);
        assert!(car.has(flag::IN_VEHICLE));
        assert_eq!(car.vehicle.seat, -1);
        assert_eq!(car.vehicle.model, 0xabc);
        assert_eq!(car.vehicle.position, car.position);
        assert!((car.vehicle.rotation[2] - car.heading).abs() < 1e-6, "yaw follows the tangent");
        assert_eq!((car.vehicle.rotation[0], car.vehicle.rotation[1]), (0.0, 0.0));
        let speed = car.vehicle.velocity[0].hypot(car.vehicle.velocity[1]);
        assert!((speed - 8.0).abs() < 1e-4, "{speed}");
        // 8 m/s along the circle: 0.8 m in 100 ms; continuous into and out of the vehicle.
        let d = distance(bot.position_at(t0 + 5_000), bot.position_at(t0 + 5_100));
        assert!((d - 0.8).abs() < 0.01, "{d}");
        for boundary in [t0 + 4_000, t0 + 8_000] {
            assert!(distance(bot.position_at(boundary - 1), bot.position_at(boundary)) < 0.01);
        }
        // Any 5 s window has both walking and driving (the QA relies on it).
        for start in (0..8_000).step_by(250) {
            let kinds: Vec<bool> = (0..=50).map(|i| bot.state_at(t0 + start + i * 100, 0).has(flag::IN_VEHICLE)).collect();
            assert!(kinds.contains(&true) && kinds.contains(&false), "window at {start}");
        }
        // The state survives the wire.
        let (kind, body) = crate::Message::State { player: 1, state: car }.encode();
        assert_eq!(crate::Message::decode(kind, &body), Some(crate::Message::State { player: 1, state: car }));
    }

    #[test]
    fn the_bot_is_deterministic() {
        let a = Bot { role: Protagonist::Primary, model: 7, ..Bot::default() };
        let b = a;
        for t in [0u64, 1, 999_999, 1_765_123_456_789] {
            assert_eq!(a.state_at(t, 5), b.state_at(t, 5));
        }
        assert_eq!(a.state_at(1, 1).role, Protagonist::Primary);
        assert_eq!(a.state_at(1, 1).model, 7);
    }

    #[test]
    fn a_following_orbit_recenters_smoothly_on_a_wandering_player() {
        let mut f = Follow::default();
        assert_eq!(f.update([10.0, 0.0, 5.0], 0.1), [10.0, 0.0, 5.0], "first sight: centred on the player");
        // Within 25 m: the centre stays.
        assert_eq!(f.update([30.0, 0.0, 5.0], 0.1), [10.0, 0.0, 5.0]);
        // Beyond 25 m: it glides at 4 m/s towards where the player was.
        let c = f.update([40.0, 0.0, 5.0], 0.5);
        assert!((c[0] - 12.0).abs() < 1e-4, "{c:?}");
        let mut c = c;
        for _ in 0..20 {
            let next = f.update([40.0, 0.0, 5.0], 0.5);
            assert!(distance(next, c) <= 2.0 + 1e-4, "smooth");
            c = next;
        }
        assert_eq!(c, [40.0, 0.0, 5.0], "arrived");
        assert_eq!(f.center(), Some([40.0, 0.0, 5.0]));
    }
}
