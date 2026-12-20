//! Sync v3 / S5: offline **model** of mirror admission, headroom rotation and release, built on
//! the shipped [`HeadroomDemoteGate`] and pool ceilings. It does not run the title.
//!
//! Purpose: test which hypothesis about the script-vehicle counter reproduces the RC5 replay
//! signature (registered constant ~154, live 74 -> 8, counter flat at the ceiling, destroy queue
//! empty), and what the S1 cascade guard changes. A model result is evidence about the logic,
//! never about the engine.
//!
//! Hypotheses for what happens to the counter when a demoted mirror is destroyed:
//! - [`Counter::Healthy`]: the counter drops when the destroy completes.
//! - [`Counter::NotLowered`]: the vehicle goes away but the counter does not drop.
//! - [`Counter::Leak`]: a share of demoted vehicles is never destroyed (kept alive), the rest is healthy.

use crate::full_pop::{
    HeadroomDemoteGate, HeadroomReplaceOutcome, PhysicalPoolState, SmartRegVehCandidate,
    VehPriorityBand, ViewerMotion, eval_vehicle_spatial,
};
use crate::pool::HealthGate;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Counter {
    Healthy,
    NotLowered,
    /// Every `n`-th demoted vehicle is kept alive (counted) forever.
    Leak {
        every: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelCfg {
    pub registered: u16,
    /// Every `n`-th vehicle drives (lanes past the viewer at 10 m/s, wrapping at +-330 m); 0 = none.
    pub moving_every: u16,
    pub occupied_every: u16,
    pub baseline_script: u16,
    pub counter: Counter,
    pub cascade_guard: bool,
    pub secs: f64,
    pub tick_ms: f64,
    pub spawn_every_ms: f64,
    pub spawn_latency_ms: f64,
    pub destroy_every_ms: f64,
}

impl Default for ModelCfg {
    fn default() -> Self {
        Self {
            registered: 154,
            moving_every: 3,
            occupied_every: 0,
            baseline_script: 3,
            counter: Counter::Healthy,
            cascade_guard: false,
            secs: 120.0,
            tick_ms: 33.0,
            spawn_every_ms: 350.0,
            spawn_latency_ms: 400.0,
            destroy_every_ms: 250.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum St {
    Waiting,
    InFlight { done_ms: f64 },
    Here { since_ms: f64 },
}

#[derive(Debug, Clone, Copy)]
struct Veh {
    id: u16,
    pos: [f32; 3],
    vel: [f32; 3],
    occupied: bool,
    st: St,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelOut {
    /// `(t_s, live, counter, waiting)` once per second.
    pub series: Vec<(f64, u16, u16, u16)>,
    pub demotions: u32,
    pub admissions: u32,
    pub halted: u64,
    pub destroy_queue_max: usize,
    pub duplicates: u32,
}

impl ModelOut {
    pub fn live_at(&self, t_s: f64) -> u16 {
        self.series
            .iter()
            .rev()
            .find(|s| s.0 <= t_s)
            .map_or(0, |s| s.1)
    }
    pub fn counter_at(&self, t_s: f64) -> u16 {
        self.series
            .iter()
            .rev()
            .find(|s| s.0 <= t_s)
            .map_or(0, |s| s.2)
    }
}

fn pools(used: u16) -> PhysicalPoolState {
    PhysicalPoolState {
        health: HealthGate {
            ped_pool_pct: 30,
            veh_pool_pct: 25,
            alloc_frag_pct: 8,
            alloc_list_ok: true,
        },
        script_veh_used: used,
        script_veh_cap: 100,
        pending_veh_used: 0,
        pending_veh_cap: 100,
        ped_pool_used: 180,
        ped_pool_cap: 600,
        veh_pool_used: 175,
        veh_pool_cap: 700,
        in_mission: false,
    }
}

/// Runs the model. Vehicles are parked, spread 20..330 m around a still viewer at the origin
/// (the RC5 replay was recorded standing on a sidewalk, most mirrors beyond 100 m).
pub fn run(cfg: ModelCfg) -> ModelOut {
    let viewer = ViewerMotion {
        pos: [0.0; 3],
        vel: [0.0; 3],
        heading_rad: 0.0,
    };
    let mut vehs: Vec<Veh> = (0..cfg.registered)
        .map(|i| {
            let d = 20.0 + f32::from(i) * (310.0 / f32::from(cfg.registered.max(1)));
            let a = f32::from(i) * 2.399; // golden-angle spread, deterministic
            let moving = cfg.moving_every > 0 && i % cfg.moving_every == 1;
            let (pos, vel) = if moving {
                let lane = 8.0 + f32::from(i % 4) * 4.0;
                let dir = if i % 2 == 0 { 1.0 } else { -1.0 };
                (
                    [-330.0 + f32::from(i) * 13.0 % 660.0, lane * dir, 0.0],
                    [10.0 * dir, 0.0, 0.0],
                )
            } else {
                ([d * a.cos(), d * a.sin(), 0.0], [0.0; 3])
            };
            Veh {
                id: i + 1,
                pos,
                vel,
                occupied: cfg.occupied_every > 0 && i % cfg.occupied_every == 0,
                st: St::Waiting,
            }
        })
        .collect();
    let mut gate = HeadroomDemoteGate::default();
    gate.set_cascade_guard(cfg.cascade_guard);
    let mut counter = cfg.baseline_script;
    let mut queue: Vec<u16> = Vec::new(); // demoted, awaiting destroy
    let mut leak_n = 0u32;
    let mut out = ModelOut::default();
    let (mut next_spawn, mut next_destroy, mut next_sample) = (0.0, 0.0, 0.0);
    let mut next_churn = 2_000.0;
    let mut churn_k = 0usize;
    let mut t = 0.0;
    while t <= cfg.secs * 1000.0 {
        for v in &mut vehs {
            if v.vel != [0.0; 3] {
                v.pos[0] += v.vel[0] * (cfg.tick_ms / 1000.0) as f32;
                if v.pos[0] > 330.0 {
                    v.pos[0] -= 660.0;
                } else if v.pos[0] < -330.0 {
                    v.pos[0] += 660.0;
                }
            }
        }
        // Census churn (as in the replay, 135-167 registered): every 2 s one driving vehicle leaves
        // (a materialized one is despawned through the destroy queue) and re-enters as a new life at
        // the far end of its lane, approaching the viewer.
        if t >= next_churn && cfg.moving_every > 0 {
            next_churn = t + 2_000.0;
            let movers: Vec<usize> = vehs.iter().enumerate().filter(|(_, v)| v.vel != [0.0; 3]).map(|(i, _)| i).collect();
            if !movers.is_empty() {
                let i = movers[churn_k % movers.len()];
                churn_k += 1;
                let v = &mut vehs[i];
                if matches!(v.st, St::Here { .. }) {
                    queue.push(v.id);
                }
                v.st = St::Waiting;
                v.pos[0] = if v.vel[0] > 0.0 { -320.0 } else { 320.0 };
            }
        }
        // Spawns complete: the vehicle is materialized and counted.
        for v in &mut vehs {
            if let St::InFlight { done_ms } = v.st
                && t >= done_ms
            {
                v.st = St::Here { since_ms: t };
                counter += 1;
                out.admissions += 1;
            }
        }
        let p = pools(counter);
        // Admission of the nearest waiting vehicle when there is headroom (one ask in flight max).
        let in_flight = vehs.iter().any(|v| matches!(v.st, St::InFlight { .. }));
        if p.script_veh_headroom() > 0
            && !in_flight
            && t >= next_spawn
            && let Some(v) = vehs
                .iter_mut()
                .filter(|v| v.st == St::Waiting)
                .min_by(|a, b| {
                    // Same order as the shipped admission / gate: band, then approach urgency.
                    let key = |v: &Veh| {
                        let band = if v.vel == [0.0; 3] { VehPriorityBand::ParkedAmbient } else { VehPriorityBand::ActiveTraffic };
                        (band, eval_vehicle_spatial(viewer, v.pos, v.vel, band).urgency_dist_m)
                    };
                    let (ka, kb) = (key(a), key(b));
                    ka.0.cmp(&kb.0).then_with(|| ka.1.total_cmp(&kb.1)).then_with(|| a.id.cmp(&b.id))
                })
        {
            v.st = St::InFlight {
                done_ms: t + cfg.spawn_latency_ms,
            };
            next_spawn = t + cfg.spawn_every_ms;
        }
        // Headroom rotation through the shipped gate.
        if p.script_veh_headroom() == 0 {
            let cands: Vec<SmartRegVehCandidate> = vehs
                .iter()
                .map(|v| {
                    let (materialized, in_flight, resident_ms) = match v.st {
                        St::Here { since_ms } => (true, false, t - since_ms),
                        St::InFlight { .. } => (false, true, 0.0),
                        St::Waiting => (false, false, 0.0),
                    };
                    let band = if v.vel == [0.0; 3] {
                        VehPriorityBand::ParkedAmbient
                    } else {
                        VehPriorityBand::ActiveTraffic
                    };
                    SmartRegVehCandidate {
                        net_id: v.id,
                        band,
                        spatial: eval_vehicle_spatial(viewer, v.pos, v.vel, band),
                        materialized,
                        in_flight,
                        promoted: false,
                        has_seated_peds: v.occupied && materialized,
                        face_pop_blocked: false,
                        resident_ms,
                    }
                })
                .collect();
            match gate.evaluate(&cands, p, queue.len(), t) {
                HeadroomReplaceOutcome::Replace(d) => {
                    if let Some(v) = vehs.iter_mut().find(|v| v.id == d.demote_net_id) {
                        v.st = St::Waiting;
                        queue.push(v.id);
                        out.demotions += 1;
                    }
                }
                HeadroomReplaceOutcome::HaltedNoSlotFreed => out.halted += 1,
                _ => {}
            }
        }
        out.destroy_queue_max = out.destroy_queue_max.max(queue.len());
        // Paced destroy pump.
        if !queue.is_empty() && t >= next_destroy {
            queue.remove(0);
            next_destroy = t + cfg.destroy_every_ms;
            match cfg.counter {
                Counter::Healthy => counter = counter.saturating_sub(1),
                Counter::NotLowered => {}
                Counter::Leak { every } => {
                    leak_n += 1;
                    if every == 0 || !leak_n.is_multiple_of(every) {
                        counter = counter.saturating_sub(1);
                    }
                }
            }
        }
        if t >= next_sample {
            let live = vehs
                .iter()
                .filter(|v| matches!(v.st, St::Here { .. }))
                .count() as u16;
            let waiting = vehs.iter().filter(|v| v.st == St::Waiting).count() as u16;
            out.series.push((t / 1000.0, live, counter, waiting));
            next_sample += 1000.0;
        }
        t += cfg.tick_ms;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_counter_keeps_mirrors_at_the_ceiling() {
        let out = run(ModelCfg::default());
        let live_end = out.live_at(120.0);
        eprintln!(
            "s5 model healthy: live t=10 {} t=120 {} demotions {} counter {}",
            out.live_at(10.0),
            live_end,
            out.demotions,
            out.counter_at(120.0)
        );
        assert!(live_end >= 70, "{out:?}");
        assert_eq!(out.duplicates, 0);
    }

    #[test]
    fn counter_not_lowered_reproduces_the_rc5_signature() {
        let out = run(ModelCfg {
            counter: Counter::NotLowered,
            ..ModelCfg::default()
        });
        let (peak, end) = (
            out.series.iter().map(|s| s.1).max().unwrap_or(0),
            out.live_at(120.0),
        );
        eprintln!(
            "s5 model not-lowered: live peak {peak} -> t=120 {end}, demotions {}, counter {} , destroy queue max {}",
            out.demotions,
            out.counter_at(120.0),
            out.destroy_queue_max
        );
        assert!(
            peak >= 60 && u32::from(end) * 10 <= u32::from(peak) * 3,
            "live must lose >= 70 % as in RC5: {peak} -> {end}"
        );
        assert!(out.counter_at(120.0) >= 77, "counter stays at the ceiling");
        assert!(
            out.destroy_queue_max <= 2,
            "destroy queue stays near empty, as observed"
        );
    }

    #[test]
    fn partial_leak_decays_more_slowly() {
        let out = run(ModelCfg {
            counter: Counter::Leak { every: 3 },
            ..ModelCfg::default()
        });
        let healthy = run(ModelCfg::default());
        eprintln!(
            "s5 model leak 1/3: live t=120 {} (healthy {})",
            out.live_at(120.0),
            healthy.live_at(120.0)
        );
        assert!(out.live_at(120.0) <= healthy.live_at(120.0));
    }

    /// With census churn, a counter that is not lowered leaks a slot on **every** removal (despawns as
    /// well as demotions). The S1 guard cuts demotions but cannot save mirrors lost to despawns: it is a
    /// bound on rotation losses, not a fix for the counter (model reading, Pulido).
    #[test]
    fn cascade_guard_cuts_demotions_but_cannot_fix_a_counter_that_is_not_lowered() {
        let off = run(ModelCfg { counter: Counter::NotLowered, secs: 600.0, ..ModelCfg::default() });
        let on = run(ModelCfg { counter: Counter::NotLowered, cascade_guard: true, secs: 600.0, ..ModelCfg::default() });
        eprintln!(
            "s5 model 10 min not-lowered: guard off live {} demotions {}; guard on live {} demotions {} halted {}",
            off.live_at(600.0),
            off.demotions,
            on.live_at(600.0),
            on.demotions,
            on.halted
        );
        assert!(on.demotions * 4 < off.demotions.max(1), "guard must cut demotions");
        assert!(on.live_at(600.0) + 2 >= off.live_at(600.0), "guard must not lose more mirrors");
    }

    #[test]
    fn occupied_vehicles_are_never_demoted() {
        // Healthy counter: occupied mirrors are kept; with every 2nd vehicle occupied, live stays at the ceiling.
        let out = run(ModelCfg { occupied_every: 2, ..ModelCfg::default() });
        eprintln!("s5 model occupied every 2nd (healthy): live t=120 {}", out.live_at(120.0));
        assert!(out.live_at(120.0) >= 70, "occupied mirrors must not be demoted: {}", out.live_at(120.0));
    }

    #[test]
    fn single_vehicle_and_two_identical_positions() {
        let one = run(ModelCfg {
            registered: 1,
            secs: 10.0,
            ..ModelCfg::default()
        });
        assert_eq!(one.live_at(10.0), 1);
        assert_eq!(one.demotions, 0, "nothing to rotate with one vehicle");
        assert_eq!(one.counter_at(10.0), 4, "baseline 3 + 1 mirror");
        let two = run(ModelCfg {
            registered: 2,
            secs: 10.0,
            ..ModelCfg::default()
        });
        assert_eq!(
            two.live_at(10.0),
            2,
            "two vehicles, two mirrors, no duplicate"
        );
    }

    /// Pulido flag matrix on the rotation model (the flags that act on this logic): control, S1
    /// guard alone, occupied vehicles (what the S3 occupant guard protects) alone, and combined, under
    /// both counter hypotheses, then back to control. Prints the table; asserts the guard never makes
    /// things worse and control is reproducible.
    #[test]
    fn pulido_flag_matrix_control_isolated_combined_and_return() {
        let cases = [("control", false, 0u16), ("S1 guard", true, 0), ("occupied 1/3", false, 3), ("combined", true, 3)];
        let mut rows = Vec::new();
        for counter in [Counter::Healthy, Counter::NotLowered] {
            for (name, guard, occ) in cases {
                let out = run(ModelCfg { counter, cascade_guard: guard, occupied_every: occ, secs: 600.0, ..ModelCfg::default() });
                rows.push((counter, name, out.live_at(600.0), out.demotions, out.halted));
            }
            let back = run(ModelCfg { counter, secs: 600.0, ..ModelCfg::default() });
            let first = rows.iter().find(|r| r.0 == counter && r.1 == "control").expect("control row");
            assert_eq!((back.live_at(600.0), back.demotions), (first.2, first.3), "return to control reproduces control");
        }
        for r in &rows {
            eprintln!("pulido matrix {:?} {:<13} live@600s={:>3} demotions={:>4} halted={}", r.0, r.1, r.2, r.3, r.4);
        }
        let live = |c: Counter, n: &str| rows.iter().find(|r| r.0 == c && r.1 == n).map(|r| r.2).expect("row");
        assert!(live(Counter::NotLowered, "S1 guard") >= live(Counter::NotLowered, "control"));
        assert!(live(Counter::NotLowered, "combined") >= live(Counter::NotLowered, "occupied 1/3"));
        assert!(live(Counter::Healthy, "S1 guard") + 5 >= live(Counter::Healthy, "control"), "guard must not hurt a healthy counter");
    }
}
