//! Ped scenarios (smoking, drinking, leaning, sitting, workouts...), as pure logic.
//!
//! In build 1.0.2.1 a cigarette, a coffee, a phone call, a bench or an ATM is a
//! ped scenario: the title spawns and attaches its props (a lit cigarette and
//! its smoke) and plays its loop. The local player's scenario is sampled every
//! [`SAMPLE_EVERY_MS`] (`pflag::SCENARIO` plus its type hash, 0 when it is an
//! unnamed world scenario point), and a remote player's stand-in plays the same
//! one where they stand ([`ScenarioPlayback`]): by hash in place, or the nearest
//! world scenario point to their spot; it leaves it through the title's own exit
//! the moment its player does.

use crate::combat::joaat;
use crate::walk::{Vec3, far};

/// The local player's scenario is looked at this often (ms; cached between looks).
pub const SAMPLE_EVERY_MS: f64 = 200.0;
/// A stand-in starts its player's scenario only this near their spot (m); farther it walks there first.
pub const START_WITHIN_M: f32 = 1.6;
/// A scenario that stopped on the stand-in (refused, interrupted) is started again at most this often (ms).
pub const RETRY_MS: f64 = 1_500.0;
/// A playing scenario is kept while the stand-in is this near its player's spot (m: a bench
/// a little off); farther (its player moved on) it is left so the stand-in can follow.
pub const DRIFT_MAX_M: f32 = 4.0;
/// The nearest world scenario point to its player's spot is looked for within this radius (m).
pub const NEAREST_RADIUS_M: f32 = 2.8;

/// Scenario type names known to this build, probed one by one when the title does not
/// say which scenario point type the local player uses (hashed as the title hashes names).
pub const KNOWN_SCENARIO_NAMES: [&str; 27] = [
    "world_human_smoking",
    "world_human_smoking_pot",
    "world_human_aa_smoke",
    "world_human_smoking_clubhouse",
    "world_human_drinking",
    "world_human_aa_coffee",
    "world_human_drug_dealer",
    "world_human_leaning",
    "world_human_stand_mobile",
    "world_human_stand_impatient",
    "world_human_hang_out_street",
    "world_human_sit_ground",
    "world_human_stupor",
    "world_human_clipboard",
    "world_human_binoculars",
    "world_human_muscle_free_weights",
    "world_human_push_ups",
    "world_human_sit_ups",
    "world_human_chin_ups",
    "world_human_yoga",
    "prop_human_seat_bench",
    "prop_human_seat_chair",
    "prop_human_seat_chair_drink",
    "prop_human_seat_chair_mp_player",
    "prop_human_atm",
    "prop_human_bbq",
    "prop_human_parking_meter",
];

/// [`KNOWN_SCENARIO_NAMES`] hashed.
pub const KNOWN_SCENARIO_HASHES: [u32; 27] = {
    let mut out = [0u32; 27];
    let mut i = 0;
    while i < out.len() {
        out[i] = joaat(KNOWN_SCENARIO_NAMES[i]);
        i += 1;
    }
    out
};

/// The order the known hashes are probed in: the last one found first (a player keeps
/// smoking for a while), then the table's order.
pub fn probe_order(last: u32) -> impl Iterator<Item = u32> {
    let first = KNOWN_SCENARIO_HASHES.contains(&last).then_some(last);
    first.into_iter().chain(KNOWN_SCENARIO_HASHES.into_iter().filter(move |h| Some(*h) != first))
}

/// The local player's scenario, looked at every [`SAMPLE_EVERY_MS`] and cached between looks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalScenario {
    sampled_ms: f64,
    /// `Some(hash)` while a scenario runs (`Some(0)`: an unnamed world scenario point).
    current: Option<u32>,
    /// The last known hash found by probing (probed first next time).
    last_probed: u32,
}

impl Default for LocalScenario {
    fn default() -> LocalScenario {
        LocalScenario { sampled_ms: f64::MIN, current: None, last_probed: 0 }
    }
}

impl LocalScenario {
    /// Whether it is time to look again.
    pub fn due(&self, now: f64) -> bool {
        now - self.sampled_ms >= SAMPLE_EVERY_MS
    }

    /// What was seen at `now` (`None`: no scenario; `Some(hash)`, 0 when unnamed).
    pub fn seen(&mut self, current: Option<u32>, now: f64) {
        self.sampled_ms = now;
        self.current = current;
        if let Some(h) = current
            && KNOWN_SCENARIO_HASHES.contains(&h)
        {
            self.last_probed = h;
        }
    }

    /// Off foot, dead or in a vehicle: no scenario, looked at again at once when back on foot.
    pub fn clear(&mut self) {
        self.current = None;
        self.sampled_ms = f64::MIN;
    }

    pub fn current(&self) -> Option<u32> {
        self.current
    }

    pub fn last_probed(&self) -> u32 {
        self.last_probed
    }
}

/// What a stand-in does about its player's scenario this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioStep {
    /// Nothing to do with scenarios: walk as usual.
    None,
    /// Its player uses one, but the stand-in is not at their spot yet: walk there first.
    Approach,
    /// Start (or start again) `hash` (0: the nearest world scenario point); walking orders wait.
    Start(u32),
    /// The scenario plays: walking orders wait.
    Hold,
    /// Its player left the scenario: the title's normal exit, then walk again.
    Exit,
}

/// What a stand-in's scenario step looks at this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScenarioObs {
    /// Its player's `pflag::SCENARIO`.
    pub using: bool,
    /// Their scenario's hash (0: the nearest world scenario point).
    pub hash: u32,
    /// The stand-in can play one: alive, on foot, not ragdolled, climbing or swinging.
    pub able: bool,
    /// Where the stand-in is, and its player's spot.
    pub here: Vec3,
    pub spot: Vec3,
}

/// One stand-in's scenario: started where its player is, held while it plays,
/// started again when it stopped, left the moment its player leaves theirs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScenarioPlayback {
    /// `Some(hash)` while the stand-in plays one (`Some(0)`: the nearest world point).
    active: Option<u32>,
    try_ms: f64,
}

impl Default for ScenarioPlayback {
    fn default() -> ScenarioPlayback {
        ScenarioPlayback { active: None, try_ms: f64::MIN }
    }
}

impl ScenarioPlayback {
    pub fn reset(&mut self) {
        *self = ScenarioPlayback::default();
    }

    pub fn active(&self) -> Option<u32> {
        self.active
    }

    /// One tick of its player's scenario (`o`); `still_running()` asks the title whether the
    /// stand-in still plays one (asked only when a retry is due).
    pub fn step(&mut self, o: ScenarioObs, now: f64, still_running: impl FnOnce() -> bool) -> ScenarioStep {
        let ScenarioObs { using, hash, able, here, spot } = o;
        if !using || !able {
            return if self.active.take().is_some() { ScenarioStep::Exit } else { ScenarioStep::None };
        }
        let gap = far(here, spot);
        if gap > START_WITHIN_M {
            return match self.active {
                Some(a) if a == hash && gap <= DRIFT_MAX_M => ScenarioStep::Hold,
                Some(_) => {
                    self.active = None;
                    ScenarioStep::Exit
                }
                None => ScenarioStep::Approach,
            };
        }
        let changed = self.active != Some(hash);
        if changed || (now - self.try_ms >= RETRY_MS && !still_running()) {
            self.try_ms = now;
            self.active = Some(hash);
            return ScenarioStep::Start(hash);
        }
        ScenarioStep::Hold
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_known_scenarios_hash_as_the_title_hashes_names() {
        assert_eq!(KNOWN_SCENARIO_HASHES.len(), KNOWN_SCENARIO_NAMES.len());
        assert_eq!(KNOWN_SCENARIO_HASHES[0], joaat("WORLD_HUMAN_SMOKING"), "case is ignored");
        assert_eq!(joaat("world_human_Clipboard"), joaat("world_human_clipboard"));
        assert_eq!(joaat("prop_human_seat_chair_MP_player"), joaat("prop_human_seat_chair_mp_player"));
        let mut seen = KNOWN_SCENARIO_HASHES.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), KNOWN_SCENARIO_HASHES.len(), "no two names share a hash");
        assert!(KNOWN_SCENARIO_HASHES.iter().all(|h| *h != 0));
        // The last one found is probed first, every other once after it.
        let smoking = joaat("world_human_smoking_pot");
        let order: Vec<u32> = probe_order(smoking).collect();
        assert_eq!(order.len(), KNOWN_SCENARIO_HASHES.len());
        assert_eq!(order[0], smoking);
        assert_eq!(order.iter().filter(|h| **h == smoking).count(), 1);
        assert_eq!(probe_order(0).collect::<Vec<_>>(), KNOWN_SCENARIO_HASHES.to_vec(), "unknown: table order");
    }

    #[test]
    fn the_local_scenario_is_looked_at_every_200_ms_and_cached() {
        let mut l = LocalScenario::default();
        assert!(l.due(0.0));
        let coffee = joaat("world_human_aa_coffee");
        l.seen(Some(coffee), 1_000.0);
        assert!(!l.due(1_100.0), "cached in between: no cost per tick");
        assert!(l.due(1_000.0 + SAMPLE_EVERY_MS));
        assert_eq!(l.current(), Some(coffee));
        assert_eq!(l.last_probed(), coffee);
        l.seen(Some(0), 1_200.0);
        assert_eq!(l.current(), Some(0), "an unnamed world point");
        assert_eq!(l.last_probed(), coffee, "kept for the next probe");
        l.clear();
        assert_eq!(l.current(), None);
        assert!(l.due(1_250.0), "looked at again at once");
    }

    #[test]
    fn a_stand_in_walks_to_its_players_spot_starts_holds_retries_and_exits() {
        let smoke = joaat("world_human_smoking");
        let spot = [10.0, 10.0, 1.0];
        let mut p = ScenarioPlayback::default();
        let never = || panic!("asked only when a retry is due");
        // Nothing going on.
        assert_eq!(p.step(ScenarioObs { using: false, hash: 0, able: true, here: spot, spot }, 0.0, never), ScenarioStep::None);
        // Its player smokes 5 m away: walk there first.
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: [10.0, 5.0, 1.0], spot }, 100.0, never), ScenarioStep::Approach);
        // At the spot: started once, then held without asking the title every tick.
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: [10.0, 9.0, 1.0], spot }, 200.0, never), ScenarioStep::Start(smoke));
        assert_eq!(p.active(), Some(smoke));
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot }, 300.0, never), ScenarioStep::Hold);
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot }, 200.0 + RETRY_MS, || true), ScenarioStep::Hold, "still plays");
        // It stopped on the stand-in: started again, at most once per RETRY_MS.
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot }, 250.0 + RETRY_MS, || false), ScenarioStep::Start(smoke));
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot }, 300.0 + RETRY_MS, never), ScenarioStep::Hold);
        // Its player switched to drinking: started at once.
        let drink = joaat("world_human_drinking");
        assert_eq!(p.step(ScenarioObs { using: true, hash: drink, able: true, here: spot, spot }, 400.0 + RETRY_MS, never), ScenarioStep::Start(drink));
        // Its player stopped: the normal exit, once.
        assert_eq!(p.step(ScenarioObs { using: false, hash: 0, able: true, here: spot, spot }, 5_000.0, never), ScenarioStep::Exit);
        assert_eq!(p.step(ScenarioObs { using: false, hash: 0, able: true, here: spot, spot }, 5_100.0, never), ScenarioStep::None);
        // An unnamed world point (hash 0) is a scenario too: the nearest one to the spot.
        assert_eq!(p.step(ScenarioObs { using: true, hash: 0, able: true, here: spot, spot }, 6_000.0, never), ScenarioStep::Start(0));
        // The stand-in cannot (ragdolled, seated, swinging): it leaves the scenario.
        assert_eq!(p.step(ScenarioObs { using: true, hash: 0, able: false, here: spot, spot }, 6_100.0, never), ScenarioStep::Exit);
        // A playing scenario drifted from (a bench a little off): held, never walked out of.
        let mut p = ScenarioPlayback::default();
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot }, 0.0, never), ScenarioStep::Start(smoke));
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: [10.0, 12.0, 1.0], spot }, 100.0, never), ScenarioStep::Hold);
        // Its player walked off to a new scenario elsewhere: leave this one, then walk there.
        assert_eq!(p.step(ScenarioObs { using: true, hash: drink, able: true, here: [10.0, 12.0, 1.0], spot: [30.0, 10.0, 1.0] }, 200.0, never), ScenarioStep::Exit);
        assert_eq!(p.step(ScenarioObs { using: true, hash: drink, able: true, here: [10.0, 12.0, 1.0], spot: [30.0, 10.0, 1.0] }, 300.0, never), ScenarioStep::Approach);
        // The same scenario, but its player is far from the stand-in now (moved, warped): left to follow.
        let mut p = ScenarioPlayback::default();
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot }, 0.0, never), ScenarioStep::Start(smoke));
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot: [10.0, 20.0, 1.0] }, 100.0, never), ScenarioStep::Exit);
        assert_eq!(p.step(ScenarioObs { using: true, hash: smoke, able: true, here: spot, spot: [10.0, 20.0, 1.0] }, 200.0, never), ScenarioStep::Approach);
    }
}
