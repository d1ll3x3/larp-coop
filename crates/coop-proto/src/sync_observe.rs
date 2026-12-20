//! Sync v3 / S6: observation-only comparison of world-vehicle display strategies inside the bridge,
//! next to the shipped RC5 output, on the **same arrival history per life**.
//!
//! The bridge has no sender time for world vehicles (wire unchanged), so the candidates run on a
//! smoothed arrival timeline ([`crate::sync_eval::smooth_arrivals`]):
//! - A' = interpolation 100 ms behind on that timeline;
//! - B' = A' with 20 ms delay, bounded extrapolation (200 ms) and a decaying correction (150 ms).
//!
//! Nothing here is written to the game. Per life (net id + generation) the history is cut and the
//! candidates restart on a generation change, a gap above [`CUT_GAP_MS`], a jump above
//! [`CUT_JUMP_M`], or an explicit cession (owner/role change). There is no truth in a live session,
//! so the metrics are: how far behind the newest arrival each output is (lag), frame steps above
//! [`crate::sync_eval::WARP_M`] (jumps) per vehicle-minute, and the divergence of A'/B' from RC5.

use std::collections::{BTreeMap, VecDeque};

use crate::sync_eval::{Sample, State, Strategy, WARP_M, display, smooth_arrivals};

pub const CUT_GAP_MS: f64 = 1_000.0;
pub const CUT_JUMP_M: f32 = 25.0;
const HISTORY: usize = 24;
const KEEP: usize = 4_096;

const A: Strategy = Strategy::InterpA { delay_ms: 100.0 };
const B: Strategy = Strategy::BlendB { delay_ms: 20.0, max_extra_ms: 200.0, tau_ms: 150.0, snap_m: 8.0 };
/// The RC5 bridge renders world vehicles this far behind arrival (`POP_INTERP_DELAY_MS`).
pub const RC5_DELAY_MS: f64 = 100.0;

#[derive(Default)]
struct Life {
    generation: u16,
    arrivals: VecDeque<(f64, Sample)>,
    b_state: State,
    a_state: State,
    /// State of the B' estimate used for the real output (kept apart from the observed one).
    apply_state: State,
    last: [Option<[f32; 3]>; 3],
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub steps: u64,
    pub veh_ms: f64,
    /// Frame steps above `WARP_M` for RC5, A', B'.
    pub jumps: [u64; 3],
    /// Lag behind the newest arrival (ms) for RC5, A', B'.
    pub lag_ms: [Vec<f64>; 3],
    /// |A' - RC5| and |B' - RC5| (m).
    pub div_m: [Vec<f64>; 2],
    pub cuts_generation: u64,
    pub cuts_gap: u64,
    pub cuts_jump: u64,
    pub cuts_cession: u64,
}

fn push_bounded(v: &mut Vec<f64>, x: f64) {
    if v.len() >= KEEP {
        v.remove(0);
    }
    v.push(x);
}

fn pct(v: &[f64], p: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    Some(s[((s.len() - 1) as f64 * p).round() as usize])
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[derive(Default)]
pub struct Observer {
    lives: BTreeMap<u16, Life>,
    pub stats: Stats,
}

impl Observer {
    /// One received world-vehicle state (arrival time `now_ms`).
    pub fn push(&mut self, net_id: u16, generation: u16, pos: [f32; 3], vel: [f32; 3], now_ms: f64) {
        let life = self.lives.entry(net_id).or_default();
        let mut cut = false;
        if !life.arrivals.is_empty() && generation != 0 && life.generation != 0 && generation != life.generation {
            self.stats.cuts_generation += 1;
            cut = true;
        } else if let Some(&(t, s)) = life.arrivals.back() {
            if now_ms - t > CUT_GAP_MS {
                self.stats.cuts_gap += 1;
                cut = true;
            } else if dist(s.pos, pos) > CUT_JUMP_M {
                self.stats.cuts_jump += 1;
                cut = true;
            }
        }
        if cut {
            *life = Life::default();
        }
        life.generation = generation;
        if life.arrivals.back().is_some_and(|&(t, _)| now_ms <= t) {
            return; // same or older arrival instant: keep the first
        }
        life.arrivals.push_back((now_ms, Sample { t_ms: now_ms, pos, vel }));
        if life.arrivals.len() > HISTORY {
            life.arrivals.pop_front();
        }
    }

    /// Ownership or role changed for this vehicle: restart its candidates.
    pub fn cede(&mut self, net_id: u16) {
        if self.lives.remove(&net_id).is_some() {
            self.stats.cuts_cession += 1;
        }
    }

    /// Drops lives of vehicles the bridge no longer tracks.
    pub fn retain(&mut self, mut keep: impl FnMut(u16) -> bool) {
        self.lives.retain(|&id, _| keep(id));
    }

    /// B' position for this vehicle at `now_ms` from its current life, or `None` when the life is
    /// unknown or has too little history (callers then keep the RC5 value). Uses its own state, so
    /// it can drive the real output while [`Self::observe`] keeps measuring.
    pub fn estimate_b(&mut self, net_id: u16, now_ms: f64) -> Option<[f32; 3]> {
        let life = self.lives.get_mut(&net_id)?;
        if life.arrivals.len() < 2 {
            return None;
        }
        let arrivals: Vec<f64> = life.arrivals.iter().map(|(a, _)| *a).collect();
        let stamps = smooth_arrivals(&arrivals);
        let buf: Vec<Sample> = life.arrivals.iter().zip(&stamps).map(|((_, s), &t)| Sample { t_ms: t, ..*s }).collect();
        let out = display(B, &mut life.apply_state, &buf, now_ms)?;
        out.iter().all(|c| c.is_finite()).then_some(out)
    }

    /// One write tick: `rc5` is what the bridge writes now for this vehicle.
    pub fn observe(&mut self, net_id: u16, rc5: [f32; 3], now_ms: f64, frame_ms: f64) {
        let Some(life) = self.lives.get_mut(&net_id) else { return };
        let Some(&(newest_arrival, _)) = life.arrivals.back() else { return };
        let arrivals: Vec<f64> = life.arrivals.iter().map(|(a, _)| *a).collect();
        let stamps = smooth_arrivals(&arrivals);
        let buf: Vec<Sample> = life.arrivals.iter().zip(&stamps).map(|((_, s), &t)| Sample { t_ms: t, ..*s }).collect();
        let newest_stamp = *stamps.last().expect("non-empty");
        let a = display(A, &mut life.a_state, &buf, now_ms);
        let b = display(B, &mut life.b_state, &buf, now_ms);
        let outs = [Some(rc5), a, b];
        self.stats.steps += 1;
        self.stats.veh_ms += frame_ms;
        let lags = [
            now_ms - RC5_DELAY_MS - newest_arrival,
            now_ms - 100.0 - newest_stamp,
            now_ms - 20.0 - newest_stamp,
        ];
        for k in 0..3 {
            if let Some(o) = outs[k] {
                if let Some(prev) = life.last[k]
                    && dist(prev, o) > WARP_M
                {
                    self.stats.jumps[k] += 1;
                }
                push_bounded(&mut self.stats.lag_ms[k], -lags[k]);
            }
            life.last[k] = outs[k];
        }
        if let Some(a) = a {
            push_bounded(&mut self.stats.div_m[0], f64::from(dist(a, rc5)));
        }
        if let Some(b) = b {
            push_bounded(&mut self.stats.div_m[1], f64::from(dist(b, rc5)));
        }
    }

    /// Summary line (negative lag = behind the newest arrival; positive = extrapolating ahead).
    pub fn line(&self, at_ms: f64) -> String {
        let f = |v: Option<f64>| v.map_or_else(|| "-".to_owned(), |x| format!("{x:.0}"));
        let m = |v: Option<f64>| v.map_or_else(|| "-".to_owned(), |x| format!("{x:.2}"));
        let per_min = |n: u64| if self.stats.veh_ms > 0.0 { n as f64 / (self.stats.veh_ms / 60_000.0) } else { 0.0 };
        let s = &self.stats;
        format!(
            "sync_s6 observe t={:.1} lives={} steps={} lead_ms p50/p95 rc5={}/{} a={}/{} b={}/{} jumps/veh-min rc5={:.1} a={:.1} b={:.1} div_m p50/p95 a={}/{} b={}/{} cuts(gen={} gap={} jump={} cession={})",
            at_ms / 1000.0,
            self.lives.len(),
            s.steps,
            f(pct(&s.lag_ms[0], 0.5)),
            f(pct(&s.lag_ms[0], 0.95)),
            f(pct(&s.lag_ms[1], 0.5)),
            f(pct(&s.lag_ms[1], 0.95)),
            f(pct(&s.lag_ms[2], 0.5)),
            f(pct(&s.lag_ms[2], 0.95)),
            per_min(s.jumps[0]),
            per_min(s.jumps[1]),
            per_min(s.jumps[2]),
            m(pct(&s.div_m[0], 0.5)),
            m(pct(&s.div_m[0], 0.95)),
            m(pct(&s.div_m[1], 0.5)),
            m(pct(&s.div_m[1], 0.95)),
            s.cuts_generation,
            s.cuts_gap,
            s.cuts_jump,
            s.cuts_cession
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(o: &mut Observer, id: u16, generation: u16, from_ms: f64, n: usize, x0: f32) -> f64 {
        let mut t = from_ms;
        for k in 0..n {
            let x = x0 + 10.0 * (k as f32) * 0.066;
            o.push(id, generation, [x, 0.0, 0.0], [10.0, 0.0, 0.0], t);
            t += 66.0 + if k % 3 == 0 { 15.0 } else { 0.0 };
        }
        t
    }

    #[test]
    fn candidates_follow_the_same_history_without_jumps() {
        let mut o = Observer::default();
        let end = feed(&mut o, 7, 1, 1_000.0, 60, 0.0);
        let mut t = 1_500.0;
        while t < end {
            // A stand-in for the RC5 output: position 100 ms behind on arrival time.
            let x = 10.0 * ((t - 100.0 - 1_000.0) / 1_000.0).max(0.0) as f32;
            o.observe(7, [x, 0.0, 0.0], t, 16.7);
            t += 16.7;
        }
        assert!(o.stats.steps > 100);
        assert_eq!(o.stats.jumps, [0, 0, 0], "{}", o.line(t));
        let line = o.line(t);
        assert!(line.contains("sync_s6 observe") && line.contains("cuts(gen=0 gap=0 jump=0 cession=0)"), "{line}");
    }

    #[test]
    fn cuts_on_generation_gap_jump_and_cession() {
        let mut o = Observer::default();
        feed(&mut o, 1, 1, 0.0, 5, 0.0);
        o.push(1, 2, [3.0, 0.0, 0.0], [0.0; 3], 400.0); // generation change
        o.push(1, 2, [3.1, 0.0, 0.0], [0.0; 3], 2_000.0); // gap
        o.push(1, 2, [90.0, 0.0, 0.0], [0.0; 3], 2_066.0); // jump
        o.cede(1);
        o.cede(1); // nothing left to cede
        assert_eq!((o.stats.cuts_generation, o.stats.cuts_gap, o.stats.cuts_jump, o.stats.cuts_cession), (1, 1, 1, 1));
        o.observe(1, [0.0; 3], 3_000.0, 16.7); // unknown life after cession: ignored
        assert_eq!(o.stats.steps, 0);
    }

    #[test]
    fn retain_drops_untracked_lives() {
        let mut o = Observer::default();
        feed(&mut o, 1, 1, 0.0, 3, 0.0);
        feed(&mut o, 2, 1, 0.0, 3, 0.0);
        o.retain(|id| id == 2);
        assert!(o.line(0.0).contains("lives=1"));
    }

    #[test]
    fn estimate_b_needs_history_restarts_on_cut_and_tracks_motion() {
        let mut o = Observer::default();
        assert!(o.estimate_b(3, 0.0).is_none());
        o.push(3, 1, [0.0; 3], [10.0, 0.0, 0.0], 0.0);
        assert!(o.estimate_b(3, 10.0).is_none(), "one sample is not enough");
        let end = feed(&mut o, 3, 1, 66.0, 30, 0.66);
        let p = o.estimate_b(3, end).expect("estimate");
        assert!(p[0] > 10.0 && p[0].is_finite());
        // A generation change cuts the life: back to "no estimate" until history rebuilds.
        o.push(3, 2, [500.0, 0.0, 0.0], [0.0; 3], end + 66.0);
        assert!(o.estimate_b(3, end + 70.0).is_none());
    }
}
