//! Sync v3 / S2: offline comparison of remote-vehicle display strategies on one trace.
//!
//! Pure and deterministic (seeded network model). Every candidate sees exactly the same
//! samples, arrival times and render frames, so differences come from the strategy alone.
//!
//! - Truth: the owner's own samples (position + velocity), cubic Hermite between them.
//!   This is the best ground truth a recorded trace has; it is an approximation of the
//!   real path between samples.
//! - Network: each sample sent at its own time (optionally decimated to `send_ms`), lost with
//!   probability `loss`, delivered after `one_way_ms + U(0, jitter_ms)` (so reordering happens).
//! - Render: frames at `fps`; each candidate returns the displayed position per frame.
//! - Metrics: error against the truth **at the render time** (so lag counts as error),
//!   median / p95, non-physical jerk events per vehicle-minute (|a| above
//!   [`JERK_LIMIT_MPS2`]) and frame jumps above [`WARP_M`].
//!
//! Candidates:
//! - [`Strategy::Rc5Model`]: a model of the RC5 pipeline (interpolation 100 ms behind,
//!   sampled every 16 ms in whole ms by the bridge, held by the game and extrapolated at most
//!   25 ms, game work at most every 10 ms). A model, not the shipped code.
//! - [`Strategy::InterpA`]: interpolation on one session timeline, evaluated every frame.
//! - [`Strategy::BlendB`]: A plus bounded extrapolation and a decaying correction offset.
//! - [`Strategy::DelayedC`]: long fixed-delay interpolation.

/// One owner sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub t_ms: f64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
}

/// One continuous life of one entity, sorted by time. A net id that disappears and comes
/// back, changes generation, or has a time gap above [`MAX_GAP_MS`] starts a new segment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Track {
    pub id: u32,
    pub generation: u32,
    pub segment: u32,
    pub samples: Vec<Sample>,
}

/// Longest gap (ms) between two samples of one segment.
pub const MAX_GAP_MS: f64 = 1_000.0;
/// Trace times must lie in `0..=MAX_TRACE_MS` (24 h).
pub const MAX_TRACE_MS: f64 = 86_400_000.0;
/// Positions beyond this (m) on any axis are rejected.
pub const MAX_COORD_M: f64 = 100_000.0;
/// Longest render loop per track (frames), a guard against malformed input.
pub const MAX_FRAMES_PER_TRACK: f64 = 10_000_000.0;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Trace {
    pub tracks: Vec<Track>,
}

/// Acceleration above this (m/s^2) between consecutive frames counts as a high-acceleration frame.
pub const JERK_LIMIT_MPS2: f32 = 40.0;
/// A frame-to-frame jump above this (m) counts as a warp.
pub const WARP_M: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetModel {
    pub one_way_ms: f64,
    pub jitter_ms: f64,
    pub loss: f64,
    /// Minimum spacing between sent samples (0 = every sample).
    pub send_ms: f64,
    pub seed: u64,
    /// Every `burst_every_ms` (0 = never), all samples sent during `burst_len_ms` are lost.
    pub burst_every_ms: f64,
    pub burst_len_ms: f64,
}

impl Default for NetModel {
    fn default() -> Self {
        Self { one_way_ms: 60.0, jitter_ms: 18.0, loss: 0.02, send_ms: 0.0, seed: 1, burst_every_ms: 0.0, burst_len_ms: 0.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Strategy {
    /// RC5 pipeline model with samples stamped by **sender** time (idealized).
    Rc5Model,
    InterpA { delay_ms: f64 },
    BlendB { delay_ms: f64, max_extra_ms: f64, tau_ms: f64, snap_m: f32 },
    DelayedC { delay_ms: f64 },
    /// RC5 pipeline as shipped for world vehicles: samples stamped with their **arrival** time
    /// (the bridge has no sender time for them; wire unchanged).
    Rc5Arrival,
    /// A on a smoothed arrival timeline (no sender time needed).
    ArrivalA { delay_ms: f64 },
    /// B on a smoothed arrival timeline.
    ArrivalB { delay_ms: f64, max_extra_ms: f64, tau_ms: f64, snap_m: f32 },
}

/// Which clock stamps the samples a strategy interpolates on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeline {
    Sender,
    Arrival,
    SmoothedArrival,
}

impl Strategy {
    pub fn timeline(&self) -> Timeline {
        match self {
            Self::Rc5Arrival => Timeline::Arrival,
            Self::ArrivalA { .. } | Self::ArrivalB { .. } => Timeline::SmoothedArrival,
            _ => Timeline::Sender,
        }
    }

    /// The display rule, independent of the timeline.
    fn rule(self) -> Strategy {
        match self {
            Self::Rc5Arrival => Self::Rc5Model,
            Self::ArrivalA { delay_ms } => Self::InterpA { delay_ms },
            Self::ArrivalB { delay_ms, max_extra_ms, tau_ms, snap_m } => Self::BlendB { delay_ms, max_extra_ms, tau_ms, snap_m },
            other => other,
        }
    }
}

/// Smooths arrival times into a near-uniform timeline: predicts the next stamp from the median
/// recent spacing (counting lost samples by how many spacings fit), moves 10 % toward the actual
/// arrival, never later than the arrival and always increasing.
pub fn smooth_arrivals(arrivals: &[f64]) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::with_capacity(arrivals.len());
    let mut gaps: Vec<f64> = Vec::new();
    for (k, &a) in arrivals.iter().enumerate() {
        if k == 0 {
            out.push(a);
            continue;
        }
        let gap = a - arrivals[k - 1];
        if gap > 0.0 {
            gaps.push(gap);
            if gaps.len() > 16 {
                gaps.remove(0);
            }
        }
        let mut sorted = gaps.clone();
        sorted.sort_by(f64::total_cmp);
        let m = sorted.get(sorted.len() / 2).copied().unwrap_or(gap).max(1.0);
        let prev = out[k - 1];
        let n = ((a - prev) / m).round().max(1.0);
        let predicted = prev + n * m;
        let t = (predicted + 0.1 * (a - predicted)).min(a).max(prev + 1.0);
        out.push(t);
    }
    out
}

impl Strategy {
    pub fn name(&self) -> String {
        match *self {
            Self::Rc5Model => "RC5 model".to_owned(),
            Self::InterpA { delay_ms } => format!("A interp {delay_ms:.0} ms"),
            Self::BlendB { delay_ms, max_extra_ms, tau_ms, .. } => {
                format!("B blend {delay_ms:.0} ms, extra<={max_extra_ms:.0}, tau {tau_ms:.0}")
            }
            Self::DelayedC { delay_ms } => format!("C delayed {delay_ms:.0} ms"),
            Self::Rc5Arrival => "RC5 model, arrival stamps".to_owned(),
            Self::ArrivalA { delay_ms } => format!("A' smoothed arrival {delay_ms:.0} ms"),
            Self::ArrivalB { delay_ms, max_extra_ms, tau_ms, .. } => {
                format!("B' smoothed arrival {delay_ms:.0} ms, extra<={max_extra_ms:.0}, tau {tau_ms:.0}")
            }
        }
    }

    /// The default comparison set.
    pub fn standard_set() -> Vec<Self> {
        vec![
            Self::Rc5Model,
            Self::InterpA { delay_ms: 100.0 },
            Self::InterpA { delay_ms: 60.0 },
            Self::BlendB { delay_ms: 20.0, max_extra_ms: 200.0, tau_ms: 150.0, snap_m: 8.0 },
            Self::BlendB { delay_ms: 60.0, max_extra_ms: 200.0, tau_ms: 300.0, snap_m: 8.0 },
            Self::DelayedC { delay_ms: 200.0 },
            Self::Rc5Arrival,
            Self::ArrivalA { delay_ms: 100.0 },
            Self::ArrivalB { delay_ms: 20.0, max_extra_ms: 200.0, tau_ms: 150.0, snap_m: 8.0 },
        ]
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Score {
    pub frames: usize,
    pub err_median_m: f32,
    pub err_p95_m: f32,
    /// Frames whose frame-to-frame acceleration exceeds [`JERK_LIMIT_MPS2`], per vehicle-minute.
    /// A numeric proxy only: not a measure of perceived stutter.
    pub accel_frames_per_veh_min: f32,
    pub warps: usize,
    /// Largest displayed step between two frames (m).
    pub max_step_m: f32,
}

// ---------------------------------------------------------------- math

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: [f32; 3], k: f32) -> [f32; 3] {
    [a[0] * k, a[1] * k, a[2] * k]
}
fn len(a: [f32; 3]) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

/// Cubic Hermite position between two samples at time `t_ms` (clamped inside).
pub fn hermite(a: &Sample, b: &Sample, t_ms: f64) -> [f32; 3] {
    let span = ((b.t_ms - a.t_ms) / 1000.0) as f32;
    if span <= 1e-6 {
        return b.pos;
    }
    let u = (((t_ms - a.t_ms) / (b.t_ms - a.t_ms)) as f32).clamp(0.0, 1.0);
    let (u2, u3) = (u * u, u * u * u);
    let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
    let h10 = u3 - 2.0 * u2 + u;
    let h01 = -2.0 * u3 + 3.0 * u2;
    let h11 = u3 - u2;
    add(
        add(scale(a.pos, h00), scale(a.vel, h10 * span)),
        add(scale(b.pos, h01), scale(b.vel, h11 * span)),
    )
}

/// Position from samples sorted by time: Hermite inside, velocity extrapolation past the
/// newest for at most `max_extra_ms` (then held), `None` before the oldest.
fn sample_at(buf: &[Sample], t_ms: f64, max_extra_ms: f64) -> Option<[f32; 3]> {
    let first = buf.first()?;
    if t_ms < first.t_ms {
        return None;
    }
    let last = buf.last()?;
    if t_ms >= last.t_ms {
        let dt = ((t_ms - last.t_ms).min(max_extra_ms) / 1000.0) as f32;
        return Some(add(last.pos, scale(last.vel, dt)));
    }
    let i = buf.partition_point(|s| s.t_ms <= t_ms);
    Some(hermite(&buf[i - 1], &buf[i], t_ms))
}

/// Truth at `t_ms` (no extrapolation outside the trace).
pub fn truth_at(track: &Track, t_ms: f64) -> Option<[f32; 3]> {
    let last = track.samples.last()?;
    if t_ms > last.t_ms {
        return None;
    }
    sample_at(&track.samples, t_ms, 0.0)
}

// ---------------------------------------------------------------- network

struct Rng(u64);
impl Rng {
    fn next_f64(&mut self) -> f64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `(arrival time, sample)` sorted by arrival.
pub fn deliver(track: &Track, net: NetModel) -> Vec<(f64, Sample)> {
    let mut rng = Rng(net.seed ^ ((u64::from(track.id) << 32 | u64::from(track.segment)).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1);
    let mut out = Vec::with_capacity(track.samples.len());
    let mut last_sent = f64::NEG_INFINITY;
    for s in &track.samples {
        if s.t_ms - last_sent < net.send_ms - 1e-6 {
            continue;
        }
        last_sent = s.t_ms;
        let in_burst = net.burst_every_ms > 0.0 && (s.t_ms % net.burst_every_ms) < net.burst_len_ms;
        let lost = rng.next_f64() < net.loss || in_burst;
        let jitter = rng.next_f64() * net.jitter_ms;
        if !lost {
            out.push((s.t_ms + net.one_way_ms + jitter, *s));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

// ---------------------------------------------------------------- strategies

#[derive(Default)]
pub(crate) struct State {
    // RC5 model
    next_write_ms: f64,
    ipc: Option<(f64, [f32; 3], [f32; 3])>,
    last_dll_ms: f64,
    shown: Option<[f32; 3]>,
    // Blend B
    newest_t: f64,
    offset: [f32; 3],
    offset_at: f64,
    /// Last few samples as of the previous frame, to evaluate the old estimate at the same time.
    prev_tail: Vec<Sample>,
}

fn newest_vel(buf: &[Sample]) -> [f32; 3] {
    buf.last().map_or([0.0; 3], |s| s.vel)
}

pub(crate) fn display(strategy: Strategy, st: &mut State, buf: &[Sample], t: f64) -> Option<[f32; 3]> {
    match strategy.rule() {
        Strategy::InterpA { delay_ms } => sample_at(buf, t - delay_ms, 250.0),
        Strategy::DelayedC { delay_ms } => sample_at(buf, t - delay_ms, 250.0),
        Strategy::Rc5Model => {
            const BRIDGE_TICK_MS: f64 = 16.0;
            const DELAY_MS: f64 = 100.0;
            const INTRA_MAX_MS: f64 = 25.0;
            const DLL_PACE_MS: f64 = 10.0;
            if t >= st.next_write_ms {
                let tw = t.floor();
                if let Some(p) = sample_at(buf, tw - DELAY_MS, 240.0) {
                    st.ipc = Some((tw, p, newest_vel(buf)));
                }
                st.next_write_ms = t + BRIDGE_TICK_MS;
            }
            if st.shown.is_none() || t - st.last_dll_ms >= DLL_PACE_MS {
                st.last_dll_ms = t;
                st.shown = st.ipc.map(|(at, p, v)| add(p, scale(v, ((t - at).min(INTRA_MAX_MS) / 1000.0) as f32)));
            }
            st.shown
        }
        Strategy::BlendB { delay_ms, max_extra_ms, tau_ms, snap_m } => {
            let est = sample_at(buf, t - delay_ms, max_extra_ms)?;
            let newest = buf.last()?.t_ms;
            if newest != st.newest_t {
                // New information: what the old estimate would show *now* stays on screen and the
                // difference to the new estimate decays (continuity at the same instant).
                let old_shown = sample_at(&st.prev_tail, t - delay_ms, max_extra_ms)
                    .map(|old| add(old, scale(st.offset, decay(t - st.offset_at, tau_ms))));
                st.offset = match old_shown {
                    Some(o) if len(sub(o, est)) < snap_m => sub(o, est),
                    _ => [0.0; 3],
                };
                st.offset_at = t;
                st.newest_t = newest;
            }
            st.prev_tail.clear();
            st.prev_tail.extend_from_slice(&buf[buf.len().saturating_sub(4)..]);
            let shown = add(est, scale(st.offset, decay(t - st.offset_at, tau_ms)));
            st.shown = Some(shown);
            Some(shown)
        }
        Strategy::Rc5Arrival | Strategy::ArrivalA { .. } | Strategy::ArrivalB { .. } => unreachable!("rule() maps timeline variants"),
    }
}

fn decay(dt_ms: f64, tau_ms: f64) -> f32 {
    if tau_ms <= 0.0 { 0.0 } else { (-(dt_ms.max(0.0)) / tau_ms).exp() as f32 }
}

// ---------------------------------------------------------------- run

/// Scores one strategy over the whole trace.
pub fn evaluate(trace: &Trace, strategy: Strategy, net: NetModel, fps: f64) -> Score {
    let frame_ms = 1000.0 / if fps.is_finite() { fps.clamp(1.0, 1000.0) } else { 60.0 };
    let mut errs: Vec<f32> = Vec::new();
    let mut jerks = 0usize;
    let mut warps = 0usize;
    let mut max_step = 0.0f32;
    let mut veh_ms = 0.0f64;
    for track in &trace.tracks {
        let (Some(first), Some(last)) = (track.samples.first(), track.samples.last()) else { continue };
        if !(first.t_ms.is_finite() && last.t_ms.is_finite()) || (last.t_ms - first.t_ms) / frame_ms > MAX_FRAMES_PER_TRACK {
            continue;
        }
        let mut arrivals = deliver(track, net);
        // Re-stamp samples with the clock this strategy interpolates on (truth stays sender time).
        match strategy.timeline() {
            Timeline::Sender => {}
            Timeline::Arrival => {
                for (a, smp) in &mut arrivals {
                    smp.t_ms = *a;
                }
            }
            Timeline::SmoothedArrival => {
                let stamps = smooth_arrivals(&arrivals.iter().map(|(a, _)| *a).collect::<Vec<_>>());
                for ((_, smp), st) in arrivals.iter_mut().zip(stamps) {
                    smp.t_ms = st;
                }
            }
        }
        let mut buf: Vec<Sample> = Vec::new();
        let mut next = 0usize;
        let mut st = State::default();
        let mut prev: Option<[f32; 3]> = None;
        let mut prev_v: Option<[f32; 3]> = None;
        let mut t = first.t_ms;
        while t <= last.t_ms {
            while next < arrivals.len() && arrivals[next].0 <= t {
                let s = arrivals[next].1;
                let at = buf.partition_point(|x| x.t_ms < s.t_ms);
                if buf.get(at).is_none_or(|x| x.t_ms != s.t_ms) {
                    buf.insert(at, s);
                }
                next += 1;
            }
            if let (Some(shown), Some(truth)) = (display(strategy, &mut st, &buf, t), truth_at(track, t)) {
                errs.push(len(sub(shown, truth)));
                veh_ms += frame_ms;
                if let Some(p) = prev {
                    let step = len(sub(shown, p));
                    max_step = max_step.max(step);
                    if step > WARP_M {
                        warps += 1;
                    }
                    let v = scale(sub(shown, p), (1000.0 / frame_ms) as f32);
                    if let Some(pv) = prev_v
                        && len(sub(v, pv)) * (1000.0 / frame_ms) as f32 > JERK_LIMIT_MPS2
                    {
                        jerks += 1;
                    }
                    prev_v = Some(v);
                }
                prev = Some(shown);
            } else {
                prev = None;
                prev_v = None;
            }
            t += frame_ms;
        }
    }
    errs.sort_by(f32::total_cmp);
    let pct = |p: f64| errs.get(((errs.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0.0);
    Score {
        frames: errs.len(),
        err_median_m: pct(0.5),
        err_p95_m: pct(0.95),
        accel_frames_per_veh_min: if veh_ms > 0.0 { (jerks as f64 / (veh_ms / 60_000.0)) as f32 } else { 0.0 },
        warps,
        max_step_m: max_step,
    }
}

/// Markdown table for a strategy set.
pub fn report(trace: &Trace, strategies: &[Strategy], net: NetModel, fps: f64) -> String {
    let mut s = format!(
        "net: one-way {:.0} ms, jitter {:.0} ms, loss {:.1} %, send >= {:.0} ms, seed {}; {fps:.0} fps; {} tracks\n\n",
        net.one_way_ms,
        net.jitter_ms,
        net.loss * 100.0,
        net.send_ms,
        net.seed,
        trace.tracks.len()
    );
    s.push_str(
        "| strategy | frames | error median (m) | error p95 (m) | frames |a|>40 m/s2 per veh-min | warps |\n|---|---:|---:|---:|---:|---:|\n",
    );
    for st in strategies {
        let r = evaluate(trace, *st, net, fps);
        s.push_str(&format!(
            "| {} | {} | {:.3} | {:.3} | {:.1} | {} |\n",
            st.name(),
            r.frames,
            r.err_median_m,
            r.err_p95_m,
            r.accel_frames_per_veh_min,
            r.warps
        ));
    }
    s
}

// ---------------------------------------------------------------- trace I/O

/// Trace header line written first in every trace file.
pub const TRACE_HEADER: &str = "{\"format\":\"larp-sync-trace\",\"version\":1}";

/// One trace row: `(net id, generation, position, velocity)`.
pub type TraceRow = (u32, u32, [f32; 3], [f32; 3]);

/// One trace line: `{"t_ms":T,"v":[[id,gen,x,y,z,vx,vy,vz],...]}`.
pub fn trace_line(t_ms: f64, rows: &[TraceRow]) -> String {
    let mut s = format!("{{\"t_ms\":{t_ms:.1},\"v\":[");
    for (i, (id, generation, p, v)) in rows.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "[{id},{generation},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3}]",
            p[0], p[1], p[2], v[0], v[1], v[2]
        ));
    }
    s.push_str("]}");
    s
}

fn number_after(line: &str, key: &str) -> Option<f64> {
    let i = line.find(key)? + key.len();
    let rest = &line[i..];
    let end = rest.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+'))).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Parses a trace written with [`TRACE_HEADER`] + [`trace_line`], splitting each net id into
/// segments (absent in a frame then back, generation change, or gap above [`MAX_GAP_MS`]).
/// Rejects non-finite or out-of-range times and positions, and times that go backwards.
pub fn parse_trace(text: &str) -> Result<Trace, String> {
    use std::collections::BTreeMap;
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    match lines.next() {
        Some(h) if h.trim() == TRACE_HEADER => {}
        _ => return Err("missing larp-sync-trace v1 header".to_owned()),
    }
    // net id -> (index of the frame it was last seen in, generation, open segment)
    let mut open: BTreeMap<u32, (usize, u32, Track)> = BTreeMap::new();
    let mut done: Vec<Track> = Vec::new();
    let mut next_segment = 0u32;
    let mut prev_t = f64::NEG_INFINITY;
    for (frame, line) in lines.enumerate() {
        let n = frame + 2;
        let t = number_after(line, "\"t_ms\":").ok_or_else(|| format!("line {n}: no t_ms"))?;
        if !t.is_finite() || !(0.0..=MAX_TRACE_MS).contains(&t) {
            return Err(format!("line {n}: t_ms out of range"));
        }
        if t < prev_t {
            return Err(format!("line {n}: t_ms goes backwards"));
        }
        prev_t = t;
        let Some(vi) = line.find("\"v\":[") else { return Err(format!("line {n}: no v")) };
        let body = &line[vi + 5..];
        for row in body.split('[').skip(1) {
            let row = row.split(']').next().unwrap_or("");
            let nums: Vec<f64> = row.split(',').filter_map(|x| x.trim().parse().ok()).collect();
            if nums.len() != 8 {
                return Err(format!("line {n}: row with {} numbers", nums.len()));
            }
            if nums.iter().any(|x| !x.is_finite()) || nums[2..5].iter().any(|x| x.abs() > MAX_COORD_M) {
                return Err(format!("line {n}: non-finite or out-of-range value"));
            }
            let id = nums[0] as u32;
            let generation = nums[1] as u32;
            let f = |i: usize| nums[i] as f32;
            let sample = Sample { t_ms: t, pos: [f(2), f(3), f(4)], vel: [f(5), f(6), f(7)] };
            let continues = open.get(&id).is_some_and(|(seen, g, tr)| {
                *seen + 1 == frame
                    && *g == generation
                    && tr.samples.last().is_some_and(|l| t - l.t_ms <= MAX_GAP_MS && t > l.t_ms)
            });
            if continues {
                let e = open.get_mut(&id).expect("checked");
                e.0 = frame;
                e.2.samples.push(sample);
            } else {
                if let Some((_, _, tr)) = open.remove(&id) {
                    done.push(tr);
                }
                open.insert(id, (frame, generation, Track { id, generation, segment: next_segment, samples: vec![sample] }));
                next_segment += 1;
            }
        }
    }
    done.extend(open.into_values().map(|(_, _, tr)| tr));
    done.retain(|tr| tr.samples.len() >= 2);
    done.sort_by_key(|tr| tr.segment);
    Ok(Trace { tracks: done })
}

// ---------------------------------------------------------------- synthetic traces

/// Named single-track scenarios: braking to a stop and restarting, a tight curve, a ramp
/// (25 % up to a 12 m deck and down), and an overpass (up 8 m over 60 m, along the deck, down again).
pub fn scenarios(step_ms: f64, secs: f64) -> Vec<(&'static str, Trace)> {
    let base = synthetic(step_ms, secs);
    let n = (secs * 1000.0 / step_ms) as usize;
    let profile = |z_of: &dyn Fn(f32) -> (f32, f32)| -> Track {
        // 12 m/s along x (continuous, no teleport); the z profile repeats every 300 m of travel.
        let samples = (0..=n)
            .map(|k| {
                let t = k as f64 * step_ms;
                let x = (12.0 * t / 1000.0) as f32;
                let (z, dzdx) = z_of(x % 300.0);
                Sample { t_ms: t, pos: [x, 20.0, z], vel: [12.0, 0.0, 12.0 * dzdx] }
            })
            .collect();
        Track { id: 10, generation: 1, segment: 0, samples }
    };
    // Steep 25 % ramps up to a 12 m deck and back down (continuous profile).
    let ramp = profile(&|x: f32| {
        if x < 40.0 {
            (0.0, 0.0)
        } else if x < 88.0 {
            ((x - 40.0) * 0.25, 0.25)
        } else if x < 200.0 {
            (12.0, 0.0)
        } else if x < 248.0 {
            (12.0 - (x - 200.0) * 0.25, -0.25)
        } else {
            (0.0, 0.0)
        }
    });
    let bridge = profile(&|x: f32| {
        if x < 100.0 {
            (0.0, 0.0)
        } else if x < 160.0 {
            ((x - 100.0) * (8.0 / 60.0), 8.0 / 60.0)
        } else if x < 200.0 {
            (8.0, 0.0)
        } else if x < 260.0 {
            (8.0 - (x - 200.0) * (8.0 / 60.0), -8.0 / 60.0)
        } else {
            (0.0, 0.0)
        }
    });
    let line = |id: u32, f: &dyn Fn(f64) -> ([f32; 3], [f32; 3])| -> Track {
        let samples = (0..=n)
            .map(|k| {
                let t = k as f64 * step_ms;
                let (pos, vel) = f(t / 1000.0);
                Sample { t_ms: t, pos, vel }
            })
            .collect();
        Track { id, generation: 1, segment: 0, samples }
    };
    // Stop-and-reverse: 8 s cycle — 3 s forward 6 m/s, brake 1 s, 3 s reverse 4 m/s, 1 s still.
    let reverse = line(20, &|t: f64| {
        let cyc = 8.0;
        let k = (t / cyc).floor();
        let u = t - k * cyc;
        let base_x = k * (18.0 + 3.0 - 12.0);
        let (x, v) = if u < 3.0 {
            (6.0 * u, 6.0)
        } else if u < 4.0 {
            let d = u - 3.0;
            (18.0 + 6.0 * d - 3.0 * d * d, 6.0 - 6.0 * d)
        } else if u < 7.0 {
            (21.0 - 4.0 * (u - 4.0), -4.0)
        } else {
            (9.0, 0.0)
        };
        ([(base_x + x) as f32, 30.0, 0.0], [v as f32, 0.0, 0.0])
    });
    // High-speed entry: 40 m/s straight.
    let fast = line(21, &|t: f64| ([(40.0 * t) as f32, 40.0, 0.0], [40.0, 0.0, 0.0]));
    // Crossing: two identical cars on perpendicular lanes, both at the junction at t = 5 s
    // (continuous paths, no teleport).
    let cross_a = line(22, &|t: f64| ([(12.0 * (t - 5.0)) as f32, 0.0, 0.0], [12.0, 0.0, 0.0]));
    let cross_b = line(23, &|t: f64| ([0.0, (12.0 * (t - 5.0)) as f32, 0.0], [0.0, 12.0, 0.0]));
    vec![
        ("braking", Trace { tracks: vec![base.tracks[2].clone()] }),
        ("reverse", Trace { tracks: vec![reverse] }),
        ("high-speed", Trace { tracks: vec![fast] }),
        ("curve", Trace { tracks: vec![base.tracks[1].clone()] }),
        ("ramp", Trace { tracks: vec![ramp] }),
        ("bridge", Trace { tracks: vec![bridge] }),
        ("crossing x2", Trace { tracks: vec![cross_a, cross_b] }),
    ]
}

/// Markdown report per scenario and frame rate for one strategy set.
pub fn scenario_report(strategies: &[Strategy], net: NetModel, fps_list: &[f64]) -> String {
    let mut s = format!(
        "net: one-way {:.0} ms, jitter {:.0} ms, loss {:.1} %, bursts {:.0} ms every {:.0} ms, seed {}\n\n| scenario | fps | strategy | error median (m) | error p95 (m) | frames |a|>40 m/s2 per veh-min | warps | max step (m) |\n|---|---:|---|---:|---:|---:|---:|---:|\n",
        net.one_way_ms,
        net.jitter_ms,
        net.loss * 100.0,
        net.burst_len_ms,
        net.burst_every_ms,
        net.seed
    );
    for (name, tr) in scenarios(66.0, 60.0) {
        for &fps in fps_list {
            for st in strategies {
                let r = evaluate(&tr, *st, net, fps);
                s.push_str(&format!(
                    "| {name} | {fps:.0} | {} | {:.3} | {:.3} | {:.1} | {} | {:.2} |\n",
                    st.name(),
                    r.err_median_m,
                    r.err_p95_m,
                    r.accel_frames_per_veh_min,
                    r.warps,
                    r.max_step_m
                ));
            }
        }
    }
    s
}

/// Synthetic set (straight, curve, brake-stop-go), sampled every `step_ms` for `secs`.
pub fn synthetic(step_ms: f64, secs: f64) -> Trace {
    let mut tracks = Vec::new();
    let n = (secs * 1000.0 / step_ms) as usize;
    // Straight 15 m/s.
    tracks.push(Track {
        id: 1,
        generation: 1,
        segment: 0,
        samples: (0..=n)
            .map(|k| {
                let t = k as f64 * step_ms;
                let x = (15.0 * t / 1000.0) as f32;
                Sample { t_ms: t, pos: [x, 0.0, 0.0], vel: [15.0, 0.0, 0.0] }
            })
            .collect(),
    });
    // Circle radius 30 m at 12 m/s.
    tracks.push(Track {
        id: 2,
        generation: 1,
        segment: 1,
        samples: (0..=n)
            .map(|k| {
                let t = k as f64 * step_ms;
                let w = 12.0 / 30.0;
                let a = (w * t / 1000.0) as f32;
                Sample {
                    t_ms: t,
                    pos: [30.0 * a.cos(), 30.0 * a.sin(), 0.0],
                    vel: [-12.0 * a.sin(), 12.0 * a.cos(), 0.0],
                }
            })
            .collect(),
    });
    // 20 m/s, brake at 5 m/s^2 to a stop, wait 3 s, accelerate at 3 m/s^2, repeating.
    let mut samples = Vec::new();
    let (mut x, mut v, mut phase_t, mut phase) = (0.0f64, 20.0f64, 0.0f64, 0u8);
    for k in 0..=n {
        let t = k as f64 * step_ms;
        samples.push(Sample { t_ms: t, pos: [x as f32, 10.0, 0.0], vel: [v as f32, 0.0, 0.0] });
        let dt = step_ms / 1000.0;
        phase_t += dt;
        let acc = match phase {
            0 if phase_t > 2.0 => {
                phase = 1;
                phase_t = 0.0;
                0.0
            }
            1 => -5.0,
            2 if phase_t > 3.0 => {
                phase = 3;
                phase_t = 0.0;
                0.0
            }
            3 => 3.0,
            _ => 0.0,
        };
        let nv = (v + acc * dt).max(0.0);
        if phase == 1 && nv == 0.0 {
            phase = 2;
            phase_t = 0.0;
        }
        if phase == 3 && nv >= 20.0 {
            phase = 0;
            phase_t = 0.0;
        }
        x += (v + nv.min(20.0)) * 0.5 * dt;
        v = nv.min(20.0);
    }
    tracks.push(Track { id: 3, generation: 1, segment: 2, samples });
    Trace { tracks }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perfect() -> NetModel {
        NetModel { one_way_ms: 0.0, jitter_ms: 0.0, loss: 0.0, send_ms: 0.0, seed: 1, ..NetModel::default() }
    }

    #[test]
    fn hermite_matches_endpoints_and_straight_motion() {
        let a = Sample { t_ms: 0.0, pos: [0.0; 3], vel: [10.0, 0.0, 0.0] };
        let b = Sample { t_ms: 1000.0, pos: [10.0, 0.0, 0.0], vel: [10.0, 0.0, 0.0] };
        assert_eq!(hermite(&a, &b, 0.0), a.pos);
        assert_eq!(hermite(&a, &b, 1000.0), b.pos);
        assert!((hermite(&a, &b, 500.0)[0] - 5.0).abs() < 1e-4);
    }

    #[test]
    fn delivery_is_deterministic_and_drops_by_loss() {
        let tr = synthetic(66.0, 10.0);
        let net = NetModel { loss: 0.5, ..NetModel::default() };
        let a = deliver(&tr.tracks[0], net);
        let b = deliver(&tr.tracks[0], net);
        assert_eq!(a, b);
        let ratio = a.len() as f64 / tr.tracks[0].samples.len() as f64;
        assert!((0.35..0.65).contains(&ratio), "{ratio}");
        assert!(a.windows(2).all(|w| w[0].0 <= w[1].0), "sorted by arrival");
    }

    #[test]
    fn zero_delay_interp_on_perfect_network_tracks_truth() {
        let tr = synthetic(66.0, 10.0);
        let r = evaluate(&tr, Strategy::InterpA { delay_ms: 0.0 }, perfect(), 60.0);
        assert!(r.frames > 1000);
        assert!(r.err_median_m < 0.05, "{r:?}");
        assert_eq!(r.warps, 0);
    }

    #[test]
    fn delay_shows_up_as_lag_error() {
        let tr = Trace { tracks: vec![synthetic(66.0, 10.0).tracks[0].clone()] }; // straight 15 m/s
        let r = evaluate(&tr, Strategy::DelayedC { delay_ms: 200.0 }, perfect(), 60.0);
        assert!((r.err_median_m - 3.0).abs() < 0.1, "15 m/s x 200 ms = 3 m, got {r:?}");
    }

    #[test]
    fn standard_set_runs_on_a_lossy_link_without_warps_on_smooth_paths() {
        let tr = synthetic(66.0, 30.0);
        let net = NetModel::default();
        for st in Strategy::standard_set() {
            let r = evaluate(&tr, st, net, 60.0);
            assert!(r.frames > 4000, "{} {r:?}", st.name());
            assert_eq!(r.warps, 0, "{} {r:?}", st.name());
        }
        let rep = report(&tr, &Strategy::standard_set(), net, 60.0);
        assert!(rep.contains("RC5 model") && rep.contains("B blend"));
    }

    fn row(id: u32, generation: u32, x: f32) -> TraceRow {
        (id, generation, [x, 0.0, 0.0], [1.0, 0.0, 0.0])
    }

    fn text(frames: &[(f64, Vec<TraceRow>)]) -> String {
        let mut t = String::from(TRACE_HEADER);
        t.push('\n');
        for (ms, rows) in frames {
            t.push_str(&trace_line(*ms, rows));
            t.push('\n');
        }
        t
    }

    #[test]
    fn trace_round_trip() {
        let tr = parse_trace(&text(&[
            (0.0, vec![row(7, 1, 1.0), row(8, 1, 0.0)]),
            (100.0, vec![row(7, 1, 1.1)]),
        ]))
        .expect("parse");
        assert_eq!(tr.tracks.len(), 1, "single-sample segments are dropped");
        assert_eq!((tr.tracks[0].id, tr.tracks[0].samples.len()), (7, 2));
        assert!((tr.tracks[0].samples[1].pos[0] - 1.1).abs() < 1e-6);
        assert!(parse_trace("{}\n").is_err());
    }

    #[test]
    fn reused_id_disappearance_gap_and_generation_split_segments() {
        let tr = parse_trace(&text(&[
            (0.0, vec![row(5, 1, 0.0)]),
            (100.0, vec![row(5, 1, 0.1)]),
            (200.0, vec![]),                  // gone for a frame
            (300.0, vec![row(5, 1, 50.0)]),   // reused id: new segment, never interpolated with the old life
            (400.0, vec![row(5, 1, 50.1)]),
            (500.0, vec![row(5, 2, 90.0)]),   // generation change
            (600.0, vec![row(5, 2, 90.1)]),
            (5_000.0, vec![row(5, 2, 95.0)]), // long gap
            (5_100.0, vec![row(5, 2, 95.1)]),
        ]))
        .expect("parse");
        let lens: Vec<usize> = tr.tracks.iter().map(|t| t.samples.len()).collect();
        assert_eq!(lens, vec![2, 2, 2, 2], "{tr:?}");
        assert!(tr.tracks.windows(2).all(|w| w[0].segment < w[1].segment));
        assert_eq!(tr.tracks[2].generation, 2);
    }

    #[test]
    fn rejects_bad_times_and_values() {
        let bad_t = format!("{TRACE_HEADER}\n{{\"t_ms\":1e300,\"v\":[]}}\n");
        assert!(parse_trace(&bad_t).is_err());
        let back = text(&[(100.0, vec![row(1, 1, 0.0)]), (50.0, vec![row(1, 1, 0.0)])]);
        assert!(parse_trace(&back).is_err());
        let far = text(&[(0.0, vec![(1, 1, [1e9, 0.0, 0.0], [0.0; 3])])]);
        assert!(parse_trace(&far).is_err());
        let nan = format!("{TRACE_HEADER}\n{{\"t_ms\":0.0,\"v\":[[1,1,NaN,0,0,0,0,0]]}}\n");
        assert!(parse_trace(&nan).is_err());
        // A huge but valid span is skipped by the frame guard instead of looping.
        let tr = Trace {
            tracks: vec![Track {
                id: 1,
                generation: 1,
                segment: 0,
                samples: vec![
                    Sample { t_ms: 0.0, pos: [0.0; 3], vel: [0.0; 3] },
                    Sample { t_ms: 1e12, pos: [0.0; 3], vel: [0.0; 3] },
                ],
            }],
        };
        assert_eq!(evaluate(&tr, Strategy::InterpA { delay_ms: 0.0 }, perfect(), 60.0).frames, 0);
    }

    #[test]
    fn smoothed_arrivals_are_monotone_never_late_and_flatten_jitter() {
        let send: Vec<f64> = (0..200).map(|k| f64::from(k) * 66.0).collect();
        let mut x = 7u64;
        let arr: Vec<f64> = send
            .iter()
            .map(|t| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                t + 60.0 + (x % 18) as f64
            })
            .collect();
        let sm = smooth_arrivals(&arr);
        assert!(sm.windows(2).all(|w| w[1] > w[0]));
        assert!(sm.iter().zip(&arr).all(|(s, a)| s <= a));
        let spread = |v: &[f64]| {
            let g: Vec<f64> = v.windows(2).map(|w| w[1] - w[0]).collect();
            g.iter().cloned().fold(f64::MIN, f64::max) - g.iter().cloned().fold(f64::MAX, f64::min)
        };
        assert!(spread(&sm[20..]) < spread(&arr[20..]) / 2.0, "smoothed spacing must vary far less than arrival spacing");
    }

    #[test]
    fn arrival_stamps_add_error_on_jittery_links_and_scenarios_run() {
        let tr = Trace { tracks: vec![synthetic(66.0, 30.0).tracks[1].clone()] };
        let net = NetModel { one_way_ms: 60.0, jitter_ms: 40.0, loss: 0.02, send_ms: 0.0, seed: 3, ..NetModel::default() };
        let sender = evaluate(&tr, Strategy::Rc5Model, net, 60.0);
        let arrival = evaluate(&tr, Strategy::Rc5Arrival, net, 60.0);
        assert!(arrival.err_median_m > sender.err_median_m, "arrival stamping adds the one-way delay and jitter: {sender:?} vs {arrival:?}");
        let rep = scenario_report(&[Strategy::Rc5Arrival, Strategy::ArrivalA { delay_ms: 100.0 }], NetModel::default(), &[30.0]);
        for name in ["braking", "curve", "ramp", "bridge"] {
            assert!(rep.contains(&format!("| {name} | 30 |")), "{rep}");
        }
    }
}
