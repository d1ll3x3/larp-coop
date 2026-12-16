//! Server-side checks for Phase 3 combat: every `Impact` is validated before
//! it reaches its target's owner (the target exists and is not the attacker,
//! the attacker stands within the kind's reach of it, and at most
//! [`MAX_IMPACTS_PER_SEC`] per attacker in any one-second window).

use std::collections::{HashMap, VecDeque};

use coop_proto::Impact;

/// The most impacts one attacker may send in any one-second window.
pub const MAX_IMPACTS_PER_SEC: usize = 30;
/// The most explosions one player may relay in any one-second window.
pub const MAX_EXPLOSIONS_PER_SEC: usize = 8;
const WINDOW_MS: u64 = 1_000;

/// A per-player sliding one-second window.
#[derive(Debug, Clone, Default)]
pub struct RateWindow {
    sent: HashMap<u8, VecDeque<u64>>,
}

impl RateWindow {
    /// Whether `player` may send one more now (counted if so).
    pub fn take(&mut self, player: u8, max: usize, now_ms: u64) -> bool {
        let window = self.sent.entry(player).or_default();
        while window.front().is_some_and(|t| now_ms.saturating_sub(*t) >= WINDOW_MS) {
            window.pop_front();
        }
        if window.len() >= max {
            return false;
        }
        window.push_back(now_ms);
        true
    }

    pub fn forget(&mut self, player: u8) {
        self.sent.remove(&player);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImpactVerdict {
    Forward,
    NoTarget,
    SelfHit,
    UnknownPosition,
    OutOfReach { dist: f32, reach: f32 },
    RateLimited,
}

#[derive(Debug, Clone, Default)]
pub struct ImpactGate {
    window: RateWindow,
}

impl ImpactGate {
    /// Checks one impact from `attacker` (at `attacker_pos`) on its target
    /// (`target_pos`: `None` when the target is not connected, `Some(None)`
    /// when connected but no position was heard yet).
    pub fn check(&mut self, attacker: u8, attacker_pos: Option<[f32; 3]>, target_pos: Option<Option<[f32; 3]>>, impact: &Impact, now_ms: u64) -> ImpactVerdict {
        if !self.window.take(attacker, MAX_IMPACTS_PER_SEC, now_ms) {
            return ImpactVerdict::RateLimited;
        }
        if impact.target_id == attacker {
            return ImpactVerdict::SelfHit;
        }
        let Some(target_pos) = target_pos else { return ImpactVerdict::NoTarget };
        let (Some(a), Some(t)) = (attacker_pos, target_pos) else { return ImpactVerdict::UnknownPosition };
        let dist = ((a[0] - t[0]).powi(2) + (a[1] - t[1]).powi(2) + (a[2] - t[2]).powi(2)).sqrt();
        let reach = impact.kind.reach_m();
        if !dist.is_finite() || dist > reach {
            return ImpactVerdict::OutOfReach { dist, reach };
        }
        ImpactVerdict::Forward
    }

    pub fn forget(&mut self, player: u8) {
        self.window.forget(player);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::ImpactKind;

    fn hit(target: u8, kind: ImpactKind) -> Impact {
        Impact { target_id: target, attacker_id: 0, kind, damage: 20, weapon: 0, bone: -1, at: [0.0; 3] }
    }

    #[test]
    fn impacts_are_checked_for_target_reach_and_kind() {
        let mut g = ImpactGate::default();
        let me = Some([0.0, 0.0, 0.0]);
        assert_eq!(g.check(1, me, Some(Some([5.0, 0.0, 0.0])), &hit(2, ImpactKind::Melee), 0), ImpactVerdict::Forward);
        assert!(matches!(g.check(1, me, Some(Some([13.0, 0.0, 0.0])), &hit(2, ImpactKind::Melee), 0), ImpactVerdict::OutOfReach { .. }));
        assert_eq!(g.check(1, me, Some(Some([35.0, 0.0, 0.0])), &hit(2, ImpactKind::Vehicle), 0), ImpactVerdict::Forward);
        assert!(matches!(g.check(1, me, Some(Some([45.0, 0.0, 0.0])), &hit(2, ImpactKind::Vehicle), 0), ImpactVerdict::OutOfReach { .. }));
        assert_eq!(g.check(1, me, Some(Some([290.0, 0.0, 0.0])), &hit(2, ImpactKind::Bullet), 0), ImpactVerdict::Forward);
        assert!(matches!(g.check(1, me, Some(Some([310.0, 0.0, 0.0])), &hit(2, ImpactKind::Bullet), 0), ImpactVerdict::OutOfReach { .. }));
        assert_eq!(g.check(1, me, None, &hit(3, ImpactKind::Bullet), 0), ImpactVerdict::NoTarget);
        assert_eq!(g.check(1, me, Some(None), &hit(2, ImpactKind::Bullet), 0), ImpactVerdict::UnknownPosition);
        assert_eq!(g.check(1, me, Some(Some([0.0; 3])), &hit(1, ImpactKind::Melee), 0), ImpactVerdict::SelfHit);
        assert!(matches!(
            g.check(1, Some([f32::NAN, 0.0, 0.0]), Some(Some([0.0; 3])), &hit(2, ImpactKind::Bullet), 0),
            ImpactVerdict::OutOfReach { .. }
        ));
    }

    #[test]
    fn at_most_thirty_impacts_a_second_per_attacker() {
        let mut g = ImpactGate::default();
        let me = Some([0.0; 3]);
        let them = Some(Some([1.0, 0.0, 0.0]));
        for i in 0..MAX_IMPACTS_PER_SEC as u64 {
            assert_eq!(g.check(1, me, them, &hit(2, ImpactKind::Melee), i * 10), ImpactVerdict::Forward);
        }
        assert_eq!(g.check(1, me, them, &hit(2, ImpactKind::Melee), 400), ImpactVerdict::RateLimited);
        // Another attacker has a window of their own.
        assert_eq!(g.check(3, me, them, &hit(2, ImpactKind::Melee), 400), ImpactVerdict::Forward);
        // A second later the window has room again.
        assert_eq!(g.check(1, me, them, &hit(2, ImpactKind::Melee), 1_005), ImpactVerdict::Forward);
        let mut w = RateWindow::default();
        assert!((0..MAX_EXPLOSIONS_PER_SEC).all(|i| w.take(4, MAX_EXPLOSIONS_PER_SEC, i as u64)));
        assert!(!w.take(4, MAX_EXPLOSIONS_PER_SEC, 10));
        w.forget(4);
        assert!(w.take(4, MAX_EXPLOSIONS_PER_SEC, 11));
    }
}
