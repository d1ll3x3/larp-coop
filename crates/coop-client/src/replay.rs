//! Real Full-Pop Owner Capture -> Deferred Mirror Playback QA driver.
//!
//! Safety & contract guarantees:
//! - Strictly one temporary bot on its own `--ipc` (`peer`); reads `--host-ipc` strictly READ-ONLY.
//! - Stage 1 (`capture`): Primary bot joins WITHOUT claiming `sim_owner`, standing quietly beside
//!   the live Secondary game so the real engine remains `Owner` and emits its genuine
//!   `LocalPopSnapshot`.
//! - Fail-closed validation gate: NEVER claims `ACTION_CLAIM_SIM_OWNER(1)` unless capture passes
//!   ALL checks (frame count, non-empty real peds+vehs, valid `pop_epoch`, fresh capture age,
//!   same cell & zero spatial drift within anchor radius, deduplicated identities, clean host
//!   pool headroom).
//! - Stage 2 (`playback`): Claims `sim_owner` via RAII `Lease` (auto-released on exit, error,
//!   signal, or watchdog), replays exact captured identities/models/poses with fresh `age_ms=0`
//!   and live `zone.pop_epoch` at `0 m` spatial offset, and records `95%`/`100%` convergence,
//!   per-ID counts, moving-vs-parked split, and police metrics.
//! - Stage 3 (`drain`): After releasing `sim_owner`, observes `Mirror -> Owner/Solo` recovery and
//!   tracks post-exit `script_veh_used` drain.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use coop_ipc::{
    AttachState, Ipc, LocalPopSnapshot, LocalSnapshot, MAX_POP_PEDS, MAX_POP_VEHS, PopPedSlot,
    PopVehSlot, RemotePopSnapshot,
};
use coop_proto::{PRIMARY_MODEL_KEY, PopPedKind, PopVehKind, pflag, pop_pflag};

/// Speed threshold (m/s) distinguishing moving traffic from stationary parked vehicles.
const MOVING_VEH_SPEED_MPS: f32 = 0.4;

/// Configuration for `coop-client bridge --ipc <peer> full-pop-replay`.
#[derive(Debug, Clone)]
pub struct ReplayArgs {
    pub host_ipc: PathBuf,
    pub capture_secs: u64,
    pub playback_secs: u64,
    pub drain_secs: u64,
    pub force_stale_ms: u64,
    /// Opt-in only (`LARP_COOP_REPLAY_LOOP=1`): replay the trace again after its end. Every new
    /// pass publishes a new entity generation, so a loop is an explicit despawn + birth and never
    /// a silent teleport of the same identity. Off by default: playback stops at the trace end.
    pub loop_trace: bool,
}

/// Which captured frame the playback publishes at a given playback time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayCursor {
    /// Publish `frames[idx]`; `pass` is 0 for the first run through the trace.
    Frame { idx: usize, pass: u32 },
    /// The trace is over and looping is off: stop publishing.
    End,
}

/// Selects the newest captured frame whose offset is not after the playback time (never a future
/// frame). Without `loop_trace` the cursor ends after the last frame instead of wrapping to the
/// first one, which would teleport every moving identity back to where the capture began.
pub fn select_play_frame(frames: &[CapturedFrame], elapsed_ms: u32, loop_trace: bool) -> PlayCursor {
    let Some(last) = frames.last() else { return PlayCursor::End };
    let first_off = frames[0].offset_ms;
    let span = last.offset_ms.saturating_sub(first_off);
    // One frame period after the last frame keeps the last pose on screen for a natural duration.
    let period = if frames.len() > 1 { (span / (frames.len() as u32 - 1)).max(1) } else { 1 };
    let cycle = span.saturating_add(period);
    let (pass, rel) = if elapsed_ms < cycle {
        (0, elapsed_ms)
    } else if loop_trace {
        (elapsed_ms / cycle, elapsed_ms % cycle)
    } else {
        return PlayCursor::End;
    };
    let target = first_off.saturating_add(rel);
    let idx = frames.partition_point(|f| f.offset_ms <= target).saturating_sub(1);
    PlayCursor::Frame { idx, pass }
}

/// Generation published for a captured identity in loop pass `pass` (pass 0 keeps the captured
/// generation; later passes are distinct non-zero generations).
pub fn pass_generation(captured: u16, pass: u32) -> u16 {
    if pass == 0 {
        return captured;
    }
    let g = captured.wrapping_add((pass as u16).wrapping_mul(0x2000)).wrapping_add(pass as u16);
    if g == 0 || g == captured { captured.wrapping_add(1).max(1) } else { g }
}

/// Seam metrics of a captured trace: identities present in both the first and the last frame and
/// how many of them are more than `min_m` apart between the two (what a wrap would inject).
pub fn trace_seam(frames: &[CapturedFrame], min_m: f32) -> (usize, usize, f32) {
    let (Some(first), Some(last)) = (frames.first(), frames.last()) else { return (0, 0, 0.0) };
    let mut common = 0;
    let mut far = 0;
    let mut max_m = 0.0f32;
    for a in last.vehs.iter().filter(|v| v.active != 0 && v.net_id != 0) {
        if let Some(b) = first.vehs.iter().find(|b| b.active != 0 && b.net_id == a.net_id && b.entity_gen == a.entity_gen) {
            common += 1;
            let d = dist3(a.pos, b.pos);
            max_m = max_m.max(d);
            if d > min_m {
                far += 1;
            }
        }
    }
    (common, far, max_m)
}

/// Pure validation limits for deferred Full-Pop capture -> playback.
#[derive(Debug, Clone, Copy)]
pub struct ReplayContract {
    pub min_frames: usize,
    pub min_peds: usize,
    pub min_vehs: usize,
    pub max_capture_age_ms: u64,
    pub max_anchor_drift_m: f32,
    pub player_overlap_min_m: f32,
    pub pre_claim_max_ped_pool_pct: u8,
    pub pre_claim_max_veh_pool_pct: u8,
    pub pre_claim_max_frag_pct: u8,
    pub pre_claim_max_script_veh: u16,
    pub abort_ped_pool_pct: u8,
    pub abort_veh_pool_pct: u8,
    pub abort_script_veh: u16,
}

impl Default for ReplayContract {
    fn default() -> Self {
        Self {
            min_frames: 10,
            min_peds: 1,
            min_vehs: 1,
            max_capture_age_ms: 25_000,
            max_anchor_drift_m: 15.0,
            player_overlap_min_m: 0.75,
            pre_claim_max_ped_pool_pct: 74,
            pre_claim_max_veh_pool_pct: 74,
            pre_claim_max_frag_pct: 49,
            pre_claim_max_script_veh: 79,
            abort_ped_pool_pct: 90,
            abort_veh_pool_pct: 90,
            abort_script_veh: 95,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub offset_ms: u32,
    pub pop_epoch: u32,
    pub cell: [i16; 2],
    pub anchor_pos: [f32; 3],
    pub peds: Vec<PopPedSlot>,
    pub vehs: Vec<PopVehSlot>,
}

#[derive(Debug, Default, Clone)]
pub struct SanitizeStats {
    pub dropped_invalid_peds: usize,
    pub dropped_dup_peds: usize,
    pub dropped_overlap_peds: usize,
    pub stripped_combat_flags: usize,
    pub dropped_shared_veh_occupants: usize,
    pub dropped_invalid_vehs: usize,
    pub dropped_dup_vehs: usize,
    pub dropped_overlap_vehs: usize,
}

#[derive(Debug, Clone)]
pub struct HostHeadroom {
    pub attached: bool,
    pub local_valid: bool,
    pub pos: [f32; 3],
    pub cell: [i16; 2],
    pub flags: u16,
    pub party_wanted: u8,
    pub ped_pool_pct: u8,
    pub veh_pool_pct: u8,
    pub alloc_frag_pct: u8,
    pub script_veh_used: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    TooFewFrames { got: usize, need: usize },
    CaptureTooOld { age_ms: u64, max_ms: u64 },
    InvalidEpoch,
    EmptyPopulation { max_peds: usize, max_vehs: usize },
    HostNotSafe(String),
    CellChanged { captured: [i16; 2], live: [i16; 2] },
    SpatialDrift { drift_m_x10: u32, max_m_x10: u32 },
    HeadroomExceeded(String),
}

/// Pure, deterministic Mirror ramp & per-ID convergence sample.
#[derive(Debug, Clone, Copy, Default)]
pub struct MirrorSample {
    pub elapsed_ms: u32,
    pub vehs_mat: u16,
    pub peds_mat: u16,
    pub script_veh_used: u16,
    pub unique_veh_ids: usize,
    pub dup_veh_ids: usize,
    pub unique_ped_ids: usize,
    pub dup_ped_ids: usize,
    pub moving_vehs: usize,
    pub parked_vehs: usize,
    pub police_vehs: usize,
    pub police_peds: usize,
}

/// Summary of `first` / `95%` / `100%` convergence milestones, per-IDs, and drain.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConvergenceSummary {
    pub peak_mat_vehs: u16,
    pub peak_mat_peds: u16,
    pub first_veh_ms: Option<u32>,
    pub veh_95pct_ms: Option<u32>,
    pub veh_100pct_ms: Option<u32>,
    pub first_ped_ms: Option<u32>,
    pub ped_95pct_ms: Option<u32>,
    pub ped_100pct_ms: Option<u32>,
    pub peak_unique_veh_ids: usize,
    pub peak_unique_ped_ids: usize,
    pub dup_veh_ids_max: usize,
    pub dup_ped_ids_max: usize,
    pub peak_moving_vehs: usize,
    pub peak_parked_vehs: usize,
    pub peak_police_vehs: usize,
    pub peak_police_peds: usize,
    pub peak_script_veh_mirror: u16,
}

/// Accumulates Mirror-phase samples and computes exact `95%` / `100%` milestones from
/// the first Mirror observation (zero floating-point threshold ambiguity).
#[derive(Debug, Default)]
pub struct ConvergenceTracker {
    samples: Vec<MirrorSample>,
}

impl ConvergenceTracker {
    pub fn record(&mut self, sample: MirrorSample) {
        self.samples.push(sample);
    }

    pub fn summarize(&self) -> ConvergenceSummary {
        let Some(first) = self.samples.first() else {
            return ConvergenceSummary::default();
        };
        let t0 = first.elapsed_ms;
        let peak_mat_vehs = self.samples.iter().map(|s| s.vehs_mat).max().unwrap_or(0);
        let peak_mat_peds = self.samples.iter().map(|s| s.peds_mat).max().unwrap_or(0);

        let mut out = ConvergenceSummary {
            peak_mat_vehs,
            peak_mat_peds,
            peak_unique_veh_ids: self.samples.iter().map(|s| s.unique_veh_ids).max().unwrap_or(0),
            peak_unique_ped_ids: self.samples.iter().map(|s| s.unique_ped_ids).max().unwrap_or(0),
            dup_veh_ids_max: self.samples.iter().map(|s| s.dup_veh_ids).max().unwrap_or(0),
            dup_ped_ids_max: self.samples.iter().map(|s| s.dup_ped_ids).max().unwrap_or(0),
            peak_moving_vehs: self.samples.iter().map(|s| s.moving_vehs).max().unwrap_or(0),
            peak_parked_vehs: self.samples.iter().map(|s| s.parked_vehs).max().unwrap_or(0),
            peak_police_vehs: self.samples.iter().map(|s| s.police_vehs).max().unwrap_or(0),
            peak_police_peds: self.samples.iter().map(|s| s.police_peds).max().unwrap_or(0),
            peak_script_veh_mirror: self.samples.iter().map(|s| s.script_veh_used).max().unwrap_or(0),
            ..ConvergenceSummary::default()
        };

        for s in &self.samples {
            let rel = s.elapsed_ms.saturating_sub(t0);
            if peak_mat_vehs > 0 {
                if out.first_veh_ms.is_none() && s.vehs_mat >= 1 {
                    out.first_veh_ms = Some(rel);
                }
                if out.veh_95pct_ms.is_none()
                    && u32::from(s.vehs_mat) * 100 >= u32::from(peak_mat_vehs) * 95
                {
                    out.veh_95pct_ms = Some(rel);
                }
                if out.veh_100pct_ms.is_none() && s.vehs_mat >= peak_mat_vehs {
                    out.veh_100pct_ms = Some(rel);
                }
            }
            if peak_mat_peds > 0 {
                if out.first_ped_ms.is_none() && s.peds_mat >= 1 {
                    out.first_ped_ms = Some(rel);
                }
                if out.ped_95pct_ms.is_none()
                    && u32::from(s.peds_mat) * 100 >= u32::from(peak_mat_peds) * 95
                {
                    out.ped_95pct_ms = Some(rel);
                }
                if out.ped_100pct_ms.is_none() && s.peds_mat >= peak_mat_peds {
                    out.ped_100pct_ms = Some(rel);
                }
            }
        }
        out
    }
}

/// Formats captured frames as a `larp-sync-trace` v1 text (vehicles only: id, generation,
/// position, velocity).
pub fn capture_trace_text(frames: &[CapturedFrame]) -> String {
    let mut s = String::from(coop_proto::sync_eval::TRACE_HEADER);
    s.push('\n');
    for f in frames {
        let rows: Vec<coop_proto::sync_eval::TraceRow> = f
            .vehs
            .iter()
            .filter(|v| v.active != 0 && v.net_id != 0)
            .map(|v| (u32::from(v.net_id), u32::from(v.entity_gen), v.pos, v.vel))
            .collect();
        let line = coop_proto::sync_eval::trace_line(f64::from(f.offset_ms), &rows);
        // The capturing player's position (where the mirror stands during playback), for
        // offline distance-dependent analysis. Placed before `v` so v1 parsers ignore it.
        let a = f.anchor_pos;
        let me = format!(",\"me\":[{:.3},{:.3},{:.3}],\"v\":[", a[0], a[1], a[2]);
        s.push_str(&line.replacen(",\"v\":[", &me, 1));
        s.push('\n');
    }
    s
}

/// Phase events for a visible test HUD (`LARP_COOP_REPLAY_PHASE_FILE`): one JSON line per real
/// stage transition of this driver, stamped with this process's monotonic clock. No secrets,
/// addresses or paths are written.
pub struct PhaseLog {
    file: Option<std::fs::File>,
    t0: Instant,
}

/// One phase line (`extra` is a list of already-encoded `"key":value` pairs).
pub fn phase_line(phase: &str, mono_ms: u128, extra: &[String]) -> String {
    let mut s = format!("{{\"phase\":{},\"mono_ms\":{mono_ms}", json_escape(phase));
    for e in extra {
        s.push(',');
        s.push_str(e);
    }
    s.push('}');
    s
}

impl PhaseLog {
    pub fn from_env() -> PhaseLog {
        let file = std::env::var_os("LARP_COOP_REPLAY_PHASE_FILE")
            .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        PhaseLog { file, t0: Instant::now() }
    }

    pub fn emit(&mut self, phase: &str, extra: &[String]) {
        use std::io::Write as _;
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{}", phase_line(phase, self.t0.elapsed().as_millis(), extra));
            let _ = f.flush();
        }
    }
}

/// Header of a saved full capture (every published slot field, nothing derived).
pub const CAPTURE_FILE_HEADER: &str = "larp-replay-capture v1";

/// Serializes captured frames field by field so a later playback can publish exactly the same
/// slots (identities, models, looks, poses, seats) without inventing anything.
pub fn capture_file_text(frames: &[CapturedFrame]) -> String {
    use std::fmt::Write as _;
    let mut s = String::from(CAPTURE_FILE_HEADER);
    s.push('\n');
    for f in frames {
        let a = f.anchor_pos;
        let _ = writeln!(
            s,
            "F {} {} {} {} {} {} {} {} {}",
            f.offset_ms, f.pop_epoch, f.cell[0], f.cell[1], a[0], a[1], a[2], f.vehs.len(), f.peds.len()
        );
        for v in &f.vehs {
            let _ = writeln!(
                s,
                "V {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                v.active, v.kind, v.veh_kind, v.steer_i8, v.net_id, v.entity_gen, v.flags, v.priority_tier, v.pop_type,
                v.look_hash, v.model_hash, v.pos[0], v.pos[1], v.pos[2], v.vel[0], v.vel[1], v.vel[2], v.rot[0], v.rot[1],
                v.rot[2], v.age_ms
            );
        }
        for p in &f.peds {
            let _ = writeln!(
                s,
                "P {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                p.active, p.kind, p.seat, p.priority_tier, p.net_id, p.entity_gen, p.flags, p.health, p.veh_net_id, p.weapon,
                p.variation_hash, p.model_hash, p.pos[0], p.pos[1], p.pos[2], p.vel[0], p.vel[1], p.vel[2], p.heading, p.age_ms
            );
        }
    }
    s
}

/// Parses [`capture_file_text`] output. Any malformed, non-finite or truncated record is an error:
/// a capture is replayed exactly or not at all.
pub fn parse_capture_file(text: &str) -> Result<Vec<CapturedFrame>> {
    fn f<T: std::str::FromStr>(it: &mut std::str::SplitWhitespace<'_>, line: usize) -> Result<T> {
        it.next()
            .and_then(|x| x.parse::<T>().ok())
            .with_context(|| format!("capture line {line}: missing or malformed field"))
    }
    fn fin(v: [f32; 3], line: usize) -> Result<[f32; 3]> {
        if v.iter().all(|c| c.is_finite()) { Ok(v) } else { bail!("capture line {line}: non-finite value") }
    }
    let mut lines = text.lines().enumerate();
    match lines.next() {
        Some((_, h)) if h.trim() == CAPTURE_FILE_HEADER => {}
        _ => bail!("not a {CAPTURE_FILE_HEADER} file"),
    }
    let mut frames: Vec<CapturedFrame> = Vec::new();
    let mut want = (0usize, 0usize);
    for (i, raw) in lines {
        let n = i + 1;
        let mut it = raw.split_whitespace();
        match it.next() {
            None => continue,
            Some("F") => {
                if let Some(last) = frames.last()
                    && (last.vehs.len(), last.peds.len()) != want
                {
                    bail!("capture line {n}: previous frame truncated");
                }
                let offset_ms: u32 = f(&mut it, n)?;
                if frames.last().is_some_and(|l| l.offset_ms > offset_ms) {
                    bail!("capture line {n}: offsets go backwards");
                }
                let pop_epoch = f(&mut it, n)?;
                let cell = [f(&mut it, n)?, f(&mut it, n)?];
                let anchor_pos = fin([f(&mut it, n)?, f(&mut it, n)?, f(&mut it, n)?], n)?;
                want = (f(&mut it, n)?, f(&mut it, n)?);
                frames.push(CapturedFrame { offset_ms, pop_epoch, cell, anchor_pos, peds: Vec::new(), vehs: Vec::new() });
            }
            Some("V") => {
                let fr = frames.last_mut().with_context(|| format!("capture line {n}: vehicle before any frame"))?;
                let mut v = PopVehSlot {
                    active: f(&mut it, n)?,
                    kind: f(&mut it, n)?,
                    veh_kind: f(&mut it, n)?,
                    steer_i8: f(&mut it, n)?,
                    net_id: f(&mut it, n)?,
                    entity_gen: f(&mut it, n)?,
                    flags: f(&mut it, n)?,
                    priority_tier: f(&mut it, n)?,
                    pop_type: f(&mut it, n)?,
                    look_hash: f(&mut it, n)?,
                    model_hash: f(&mut it, n)?,
                    ..PopVehSlot::default()
                };
                v.pos = fin([f(&mut it, n)?, f(&mut it, n)?, f(&mut it, n)?], n)?;
                v.vel = fin([f(&mut it, n)?, f(&mut it, n)?, f(&mut it, n)?], n)?;
                v.rot = fin([f(&mut it, n)?, f(&mut it, n)?, f(&mut it, n)?], n)?;
                v.age_ms = f(&mut it, n)?;
                fr.vehs.push(v);
            }
            Some("P") => {
                let fr = frames.last_mut().with_context(|| format!("capture line {n}: ped before any frame"))?;
                let mut p = PopPedSlot {
                    active: f(&mut it, n)?,
                    kind: f(&mut it, n)?,
                    seat: f(&mut it, n)?,
                    priority_tier: f(&mut it, n)?,
                    net_id: f(&mut it, n)?,
                    entity_gen: f(&mut it, n)?,
                    flags: f(&mut it, n)?,
                    health: f(&mut it, n)?,
                    veh_net_id: f(&mut it, n)?,
                    weapon: f(&mut it, n)?,
                    variation_hash: f(&mut it, n)?,
                    model_hash: f(&mut it, n)?,
                    ..PopPedSlot::default()
                };
                p.pos = fin([f(&mut it, n)?, f(&mut it, n)?, f(&mut it, n)?], n)?;
                p.vel = fin([f(&mut it, n)?, f(&mut it, n)?, f(&mut it, n)?], n)?;
                p.heading = f(&mut it, n)?;
                if !p.heading.is_finite() {
                    bail!("capture line {n}: non-finite heading");
                }
                p.age_ms = f(&mut it, n)?;
                fr.peds.push(p);
            }
            Some(tag) => bail!("capture line {n}: unknown record {tag:?}"),
        }
        if it.next().is_some() {
            bail!("capture line {n}: extra fields");
        }
    }
    if let Some(last) = frames.last()
        && (last.vehs.len(), last.peds.len()) != want
    {
        bail!("capture: last frame truncated");
    }
    Ok(frames)
}

fn write_capture_trace(path: &Path, frames: &[CapturedFrame]) -> Result<usize> {
    std::fs::write(path, capture_trace_text(frames)).with_context(|| format!("writing {}", path.display()))?;
    Ok(frames.len())
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn speed_mps(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn opt_ms_to_secs_json(ms: Option<u32>) -> String {
    match ms {
        Some(v) => format!("{:.2}", f64::from(v) / 1000.0),
        None => "null".to_owned(),
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Pure, deterministic sanitization of a captured `LocalPopSnapshot` frame.
/// Preserves real entity identities and world positions with zero spatial offset while preventing
/// duplicate IDs, non-finite coords, player overlap, combat aggro, or dangling shared-vehicle seats.
pub fn sanitize_frame(
    raw: &LocalPopSnapshot,
    offset_ms: u32,
    cell: [i16; 2],
    anchor_pos: [f32; 3],
    player_overlap_min_m: f32,
    stats: &mut SanitizeStats,
) -> CapturedFrame {
    let mut seen_vehs = HashSet::new();
    let mut vehs = Vec::new();
    let vc = usize::from(raw.veh_count).min(MAX_POP_VEHS);
    for slot in &raw.vehs[..vc] {
        if slot.active == 0
            || slot.net_id == 0
            || slot.model_hash == 0
            || !slot.pos.iter().chain(&slot.vel).chain(&slot.rot).all(|c| c.is_finite())
        {
            stats.dropped_invalid_vehs += 1;
            continue;
        }
        if !seen_vehs.insert(slot.net_id) {
            stats.dropped_dup_vehs += 1;
            continue;
        }
        if dist3(slot.pos, anchor_pos) < player_overlap_min_m {
            stats.dropped_overlap_vehs += 1;
            continue;
        }
        let mut clean = *slot;
        clean.age_ms = 0;
        vehs.push(clean);
    }

    let mut seen_peds = HashSet::new();
    let mut peds = Vec::new();
    let pc = usize::from(raw.ped_count).min(MAX_POP_PEDS);
    for slot in &raw.peds[..pc] {
        if slot.active == 0
            || slot.net_id == 0
            || slot.model_hash == 0
            || !slot.pos.iter().chain(&slot.vel).all(|c| c.is_finite())
            || !slot.heading.is_finite()
        {
            stats.dropped_invalid_peds += 1;
            continue;
        }
        if !seen_peds.insert(slot.net_id) {
            stats.dropped_dup_peds += 1;
            continue;
        }
        if dist3(slot.pos, anchor_pos) < player_overlap_min_m {
            stats.dropped_overlap_peds += 1;
            continue;
        }
        let mut clean = *slot;
        clean.age_ms = 0;
        if clean.flags & pop_pflag::COMBAT != 0 {
            clean.flags &= !pop_pflag::COMBAT;
            stats.stripped_combat_flags += 1;
        }
        if clean.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
            stats.dropped_shared_veh_occupants += 1;
            continue;
        }
        // Preserve real PopVeh seat links only if that parent vehicle exists in this frame.
        if clean.veh_net_id != 0 {
            let parent_u16 = u16::try_from(clean.veh_net_id).ok();
            if parent_u16.is_none_or(|id| !seen_vehs.contains(&id)) {
                clean.veh_net_id = 0;
                clean.seat = 0;
            }
        }
        peds.push(clean);
    }

    CapturedFrame {
        offset_ms,
        pop_epoch: raw.pop_epoch,
        cell,
        anchor_pos,
        peds,
        vehs,
    }
}

/// Pure, deterministic fail-closed validation gate that MUST pass before `ACTION_CLAIM_SIM_OWNER(1)`.
pub fn validate_before_claim(
    frames: &[CapturedFrame],
    capture_age_ms: u64,
    host: &HostHeadroom,
    contract: &ReplayContract,
) -> std::result::Result<(usize, usize), ValidationError> {
    if frames.len() < contract.min_frames {
        return Err(ValidationError::TooFewFrames {
            got: frames.len(),
            need: contract.min_frames,
        });
    }
    if capture_age_ms > contract.max_capture_age_ms {
        return Err(ValidationError::CaptureTooOld {
            age_ms: capture_age_ms,
            max_ms: contract.max_capture_age_ms,
        });
    }
    if frames.iter().any(|f| f.pop_epoch == 0) {
        return Err(ValidationError::InvalidEpoch);
    }
    let max_peds = frames.iter().map(|f| f.peds.len()).max().unwrap_or(0);
    let max_vehs = frames.iter().map(|f| f.vehs.len()).max().unwrap_or(0);
    if max_peds < contract.min_peds || max_vehs < contract.min_vehs {
        return Err(ValidationError::EmptyPopulation { max_peds, max_vehs });
    }
    if !host.attached || !host.local_valid {
        return Err(ValidationError::HostNotSafe("host not attached/valid".into()));
    }
    if host.flags & (pflag::IN_MISSION | pflag::IN_CUTSCENE | pflag::PAUSED) != 0 {
        return Err(ValidationError::HostNotSafe("host in mission/cutscene/pause".into()));
    }
    if host.party_wanted != 0 {
        return Err(ValidationError::HostNotSafe(format!("party_wanted={}", host.party_wanted)));
    }
    let last = frames.last().unwrap();
    if last.cell != host.cell {
        return Err(ValidationError::CellChanged {
            captured: last.cell,
            live: host.cell,
        });
    }
    let drift = dist3(last.anchor_pos, host.pos);
    if !drift.is_finite() || drift > contract.max_anchor_drift_m {
        return Err(ValidationError::SpatialDrift {
            drift_m_x10: (drift * 10.0) as u32,
            max_m_x10: (contract.max_anchor_drift_m * 10.0) as u32,
        });
    }
    if host.ped_pool_pct != 255 && host.ped_pool_pct > contract.pre_claim_max_ped_pool_pct {
        return Err(ValidationError::HeadroomExceeded(format!(
            "ped_pool_pct={} > {}",
            host.ped_pool_pct, contract.pre_claim_max_ped_pool_pct
        )));
    }
    if host.veh_pool_pct != 255 && host.veh_pool_pct > contract.pre_claim_max_veh_pool_pct {
        return Err(ValidationError::HeadroomExceeded(format!(
            "veh_pool_pct={} > {}",
            host.veh_pool_pct, contract.pre_claim_max_veh_pool_pct
        )));
    }
    if host.alloc_frag_pct != 255 && host.alloc_frag_pct > contract.pre_claim_max_frag_pct {
        return Err(ValidationError::HeadroomExceeded(format!(
            "alloc_frag_pct={} > {}",
            host.alloc_frag_pct, contract.pre_claim_max_frag_pct
        )));
    }
    if host.script_veh_used > contract.pre_claim_max_script_veh {
        return Err(ValidationError::HeadroomExceeded(format!(
            "script_veh_used={} > {}",
            host.script_veh_used, contract.pre_claim_max_script_veh
        )));
    }
    Ok((max_peds, max_vehs))
}

/// Fills a reusable heap-backed `LocalPopSnapshot` with exact captured frame data, fresh `age_ms=0`,
/// monotonic `scan_seq`, and live `pop_epoch`.
pub fn populate_replay_snapshot(
    dst: &mut LocalPopSnapshot,
    frame: &CapturedFrame,
    live_pop_epoch: u32,
    scan_seq: u32,
) {
    dst.clear_in_place();
    dst.pop_epoch = live_pop_epoch.max(1);
    dst.scan_seq = scan_seq.max(1);
    let pc = frame.peds.len().min(MAX_POP_PEDS);
    for (i, slot) in frame.peds[..pc].iter().enumerate() {
        let mut s = *slot;
        s.age_ms = 0;
        dst.peds[i] = s;
    }
    dst.ped_count = pc as u16;
    let vc = frame.vehs.len().min(MAX_POP_VEHS);
    for (i, slot) in frame.vehs[..vc].iter().enumerate() {
        let mut s = *slot;
        s.age_ms = 0;
        dst.vehs[i] = s;
    }
    dst.veh_count = vc as u16;
}

struct Lease<'a> {
    ipc: &'a Ipc,
    claimed_sim_owner: bool,
}

impl<'a> Lease<'a> {
    fn claim(ipc: &'a Ipc) -> Result<Self> {
        let h = ipc.header_raw();
        let st = ipc.header().attach_state;
        if !matches!(st, AttachState::None | AttachState::Stopped) {
            bail!("refusing occupied peer IPC ({st:?})");
        }
        h.game_pid
            .compare_exchange(0, std::process::id(), Ordering::AcqRel, Ordering::Acquire)
            .map_err(|pid| anyhow::anyhow!("peer IPC already owned by pid {pid}"))?;
        Ok(Self {
            ipc,
            claimed_sim_owner: false,
        })
    }

    fn claim_sim_owner(&mut self) {
        self.claimed_sim_owner = true;
        self.ipc
            .submit_activity_cmd(coop_proto::activity::ACTION_CLAIM_SIM_OWNER, 0, 1);
    }

    fn release_sim_owner(&mut self) {
        if self.claimed_sim_owner {
            self.claimed_sim_owner = false;
            self.ipc.write_pop_local(&LocalPopSnapshot::boxed_default());
            self.ipc
                .submit_activity_cmd(coop_proto::activity::ACTION_CLAIM_SIM_OWNER, 0, 0);
        }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let h = self.ipc.header_raw();
        if h.game_pid.load(Ordering::Acquire) == std::process::id() {
            self.release_sim_owner();
            self.ipc.write_local(&LocalSnapshot::default());
            h.attach_state.store(AttachState::Stopped as u8, Ordering::Release);
            h.game_pid.store(0, Ordering::Release);
        }
    }
}

fn read_host_headroom(host: &Ipc, remote_buf: &mut RemotePopSnapshot) -> Result<HostHeadroom> {
    let hh = host.header();
    let loc = host.read_local().context("host local snapshot unreadable")?;
    let cell = if host.read_pop_remote_into(remote_buf) {
        [remote_buf.zone.cell_x, remote_buf.zone.cell_y]
    } else {
        [0, 0]
    };
    Ok(HostHeadroom {
        attached: hh.attach_state == AttachState::Attached,
        local_valid: loc.valid != 0 && loc.pos.iter().all(|c| c.is_finite()),
        pos: loc.pos,
        cell,
        flags: loc.flags,
        party_wanted: hh.party_wanted,
        ped_pool_pct: hh.ped_pool_pct,
        veh_pool_pct: hh.veh_pool_pct,
        alloc_frag_pct: hh.alloc_frag_pct,
        script_veh_used: hh.script_veh_used,
    })
}

/// Runs the two-stage real Owner capture -> fail-closed validation -> Mirror playback -> drain
/// verification workflow, printing a single structured JSON summary line to stdout.
pub fn run_full_pop_replay(peer_path: &Path, args: &ReplayArgs, stop: &AtomicBool) -> Result<()> {
    if peer_path.canonicalize().context("canonicalizing peer IPC")?
        == args.host_ipc.canonicalize().context("canonicalizing host IPC")?
    {
        bail!("peer and host IPC must differ");
    }

    let peer = Ipc::open_existing(peer_path).with_context(|| format!("opening peer IPC {}", peer_path.display()))?;
    let host = Ipc::open_existing(&args.host_ipc)
        .with_context(|| format!("opening host IPC {}", args.host_ipc.display()))?;
    let mut lease = Lease::claim(&peer)?;
    let contract = ReplayContract::default();

    let mut host_pop_buf = LocalPopSnapshot::boxed_default();
    let mut peer_remote_buf = RemotePopSnapshot::boxed_default();
    let mut host_remote_buf = RemotePopSnapshot::boxed_default();
    let mut replay_pop_buf = LocalPopSnapshot::boxed_default();

    let h0 = read_host_headroom(&host, &mut host_remote_buf)?;
    if !h0.attached || !h0.local_valid {
        bail!("host not attached/valid at start");
    }
    let mut phases = PhaseLog::from_env();
    let baseline_script_veh = h0.script_veh_used;
    let bot_stand_pos = [h0.pos[0] + 4.5, h0.pos[1] + 2.0, h0.pos[2]];
    let mut sanitize_stats = SanitizeStats::default();
    let mut frames: Vec<CapturedFrame> = Vec::new();

    // ---- STAGE 1: Real Owner Capture (Primary bot WITHOUT sim_owner) ----
    let cap_start = Instant::now();
    let cap_dur = Duration::from_secs(args.capture_secs);
    let mut last_scan_seq: u32 = 0;
    let mut cap_wire_max_peds: usize = 0;
    let mut cap_wire_max_vehs: usize = 0;
    let mut last_host_hb = host.header().game_heartbeat;
    let mut last_host_hb_t = Instant::now();

    // Paired runs: play a saved capture instead of capturing live traffic. The bot still stands
    // beside the host for the capture window (attach, heartbeat), but publishes nothing captured.
    let loaded = match std::env::var_os("LARP_COOP_REPLAY_LOAD") {
        Some(p) => {
            let text = std::fs::read_to_string(&p).with_context(|| format!("reading capture {}", Path::new(&p).display()))?;
            let f = parse_capture_file(&text)?;
            eprintln!("replay: loaded {} captured frames from file (live capture skipped)", f.len());
            Some(f)
        }
        None => None,
    };
    let cap_dur = if loaded.is_some() { Duration::from_secs(3) } else { cap_dur };
    phases.emit(
        if loaded.is_some() { "preparing" } else { "capturing" },
        &[format!("\"secs\":{}", cap_dur.as_secs())],
    );
    while cap_start.elapsed() < cap_dur {
        if stop.load(Ordering::Relaxed) {
            bail!("interrupted by signal during capture (before sim_owner claim)");
        }
        let elapsed_ms = cap_start.elapsed().as_millis() as u32;
        let phdr = peer.header_raw();
        phdr.game_heartbeat.fetch_add(1, Ordering::Release);
        phdr.attach_state.store(AttachState::Attached as u8, Ordering::Release);
        // SAFETY: `Lease` grants exclusive game-side ownership of `peer`'s client->game ring.
        while unsafe { peer.client_to_game().pop() }.is_some() {}

        let local = LocalSnapshot {
            valid: 1,
            role: 1, // Primary bot, WITHOUT sim_owner!
            engine_ok: 1,
            natives_found: 299,
            natives_total: 299,
            time_ms: elapsed_ms.max(1),
            health: 200,
            max_health: 200,
            model_key: PRIMARY_MODEL_KEY,
            pos: bot_stand_pos,
            heading: 0.0,
            wanted_level: 0,
            wanted_epoch: 0, // NEVER emits WantedReport!
            ..LocalSnapshot::default()
        };
        peer.write_local(&local);

        let hh = host.header();
        if hh.attach_state != AttachState::Attached {
            bail!("host detached during capture");
        }
        if hh.game_heartbeat != last_host_hb {
            last_host_hb = hh.game_heartbeat;
            last_host_hb_t = Instant::now();
        } else if last_host_hb_t.elapsed() > Duration::from_secs(4) {
            bail!("host heartbeat froze during capture");
        }

        // Read host's genuine Owner LocalPopSnapshot (read-only!)
        if loaded.is_none()
            && let Ok(hr) = read_host_headroom(&host, &mut host_remote_buf)
            && host.read_pop_local_into(&mut host_pop_buf)
            && host_pop_buf.pop_epoch != 0
            && (host_pop_buf.scan_seq != last_scan_seq || frames.is_empty())
        {
            last_scan_seq = host_pop_buf.scan_seq;
            let clean = sanitize_frame(
                &host_pop_buf,
                elapsed_ms,
                hr.cell,
                hr.pos,
                contract.player_overlap_min_m,
                &mut sanitize_stats,
            );
            frames.push(clean);
        }
        // Also observe capture-direction wire arrival on bot's RemotePopSnapshot
        if peer.read_pop_remote_into(&mut peer_remote_buf) {
            cap_wire_max_peds = cap_wire_max_peds.max(usize::from(peer_remote_buf.zone.ped_count));
            cap_wire_max_vehs = cap_wire_max_vehs.max(usize::from(peer_remote_buf.zone.veh_count));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let from_file = loaded.is_some();
    if let Some(f) = loaded {
        frames = f;
    } else if let Some(path) = std::env::var_os("LARP_COOP_REPLAY_SAVE") {
        match std::fs::write(&path, capture_file_text(&frames)) {
            Ok(()) => eprintln!("replay: saved {} captured frames", frames.len()),
            Err(e) => eprintln!("replay: capture not saved: {e}"),
        }
    }

    // Sync v3 S2: optional trace of the captured owner vehicles for offline comparison.
    if let Some(path) = std::env::var_os("LARP_COOP_REPLAY_TRACE_OUT") {
        match write_capture_trace(Path::new(&path), &frames) {
            Ok(n) => eprintln!("replay: wrote {n} trace frames"),
            Err(e) => eprintln!("replay: trace not written: {e:#}"),
        }
    }

    // ---- FAIL-CLOSED VALIDATION GATE (BEFORE EVER CLAIMING sim_owner!) ----
    let capture_age_ms = args.force_stale_ms;
    let pre_claim_host = read_host_headroom(&host, &mut host_remote_buf)?;
    let (cap_max_peds, cap_max_vehs) =
        match validate_before_claim(&frames, capture_age_ms, &pre_claim_host, &contract) {
            Ok(v) => v,
            Err(err) => {
                let reason = format!("{err:?}");
                println!(
                    "{{\"status\":\"REJECTED_BEFORE_CLAIM\",\"sim_owner_claimed\":false,\"reason\":{},\"captured_frames\":{},\"cap_wire_max_peds\":{cap_wire_max_peds},\"cap_wire_max_vehs\":{cap_wire_max_vehs}}}",
                    json_escape(&reason),
                    frames.len()
                );
                phases.emit("rejected", &[format!("\"reason\":{}", json_escape(&reason))]);
                bail!("validation failed closed before sim_owner claim: {reason}");
            }
        };

    // ---- STAGE 2: Claim sim_owner & Deferred Mirror Playback (Zero Spatial Offset) ----
    phases.emit("claiming", &[]);
    lease.claim_sim_owner();
    let claim_t0 = Instant::now();
    let mut live_play_epoch: u32 = 0;
    while claim_t0.elapsed() < Duration::from_secs(5) {
        if stop.load(Ordering::Relaxed) {
            bail!("interrupted by signal while awaiting sim_owner grant");
        }
        peer.header_raw().game_heartbeat.fetch_add(1, Ordering::Release);
        if peer.read_pop_remote_into(&mut peer_remote_buf)
            && peer_remote_buf.zone.is_owner != 0
            && peer_remote_buf.zone.solo == 0
            && peer_remote_buf.zone.pop_epoch != 0
        {
            live_play_epoch = peer_remote_buf.zone.pop_epoch;
            break;
        }
        std::thread::sleep(Duration::from_millis(33));
    }
    if live_play_epoch == 0 {
        bail!("server did not grant sim_owner zone ownership within 5s");
    }

    let play_start = Instant::now();
    phases.emit(
        "playback",
        &[format!("\"span_ms\":{}", frames.last().map_or(0, |f| f.offset_ms.saturating_sub(frames[0].offset_ms)))],
    );
    let play_dur = Duration::from_secs(args.playback_secs);
    let trace_span_ms = frames.last().map_or(1, |f| f.offset_ms.max(1));
    let (seam_common, seam_far, seam_max_m) = trace_seam(&frames, 40.0);
    let mut trace_end_ms: Option<u32> = None;
    let mut max_pass: u32 = 0;
    let mut scan_seq: u32 = 0;
    let mut host_mirror_saw_non_owner = false;
    let mut host_mirror_max_remote_peds: usize = 0;
    let mut host_mirror_max_remote_vehs: usize = 0;
    let mut matched_peds_spatial: usize = 0;
    let mut matched_vehs_spatial: usize = 0;
    let mut max_matched_ped_err_mm: u32 = 0;
    let mut max_matched_veh_err_mm: u32 = 0;
    let mut tracker = ConvergenceTracker::default();
    let mut sample_veh_ids: Vec<u16> = Vec::new();
    let mut sample_ped_ids: Vec<u16> = Vec::new();
    let mut seen_veh_id_set: HashSet<u16> = HashSet::new();
    let mut seen_ped_id_set: HashSet<u16> = HashSet::new();

    let mut abort_reason: Option<String> = None;
    while play_start.elapsed() < play_dur {
        if stop.load(Ordering::Relaxed) {
            abort_reason = Some("interrupted_by_signal".into());
            break;
        }
        let elapsed_ms = play_start.elapsed().as_millis() as u32;
        let phdr = peer.header_raw();
        phdr.game_heartbeat.fetch_add(1, Ordering::Release);
        phdr.attach_state.store(AttachState::Attached as u8, Ordering::Release);
        // SAFETY: `Lease` grants exclusive game-side ownership of `peer`'s client->game ring.
        while unsafe { peer.client_to_game().pop() }.is_some() {}

        if peer.read_pop_remote_into(&mut peer_remote_buf) && peer_remote_buf.zone.pop_epoch != 0 {
            live_play_epoch = peer_remote_buf.zone.pop_epoch;
        }

        // Strict live watchdogs on host!
        let hr = read_host_headroom(&host, &mut host_remote_buf)?;
        let hh = host.header();
        if !hr.attached || !hr.local_valid {
            abort_reason = Some("host_detached_during_playback".into());
            break;
        }
        if hh.game_heartbeat != last_host_hb {
            last_host_hb = hh.game_heartbeat;
            last_host_hb_t = Instant::now();
        } else if last_host_hb_t.elapsed() > Duration::from_secs(4) {
            abort_reason = Some("host_heartbeat_froze".into());
            break;
        }
        if hr.flags & (pflag::IN_MISSION | pflag::IN_CUTSCENE | pflag::PAUSED) != 0 {
            abort_reason = Some("host_entered_mission_cutscene_pause".into());
            break;
        }
        if hr.party_wanted != 0 {
            abort_reason = Some(format!("host_wanted_elevated={}", hr.party_wanted));
            break;
        }
        if (hr.ped_pool_pct != 255 && hr.ped_pool_pct >= contract.abort_ped_pool_pct)
            || (hr.veh_pool_pct != 255 && hr.veh_pool_pct >= contract.abort_veh_pool_pct)
            || hr.script_veh_used >= contract.abort_script_veh
        {
            abort_reason = Some("host_pool_emergency_cutoff".into());
            break;
        }

        // Select real-time frame (1:1 cadence, never a future frame, no implicit wrap)
        let (idx, pass) = match select_play_frame(&frames, elapsed_ms, args.loop_trace) {
            PlayCursor::Frame { idx, pass } => (idx, pass),
            PlayCursor::End => {
                trace_end_ms = Some(elapsed_ms);
                break;
            }
        };
        max_pass = max_pass.max(pass);
        let frame = &frames[idx];

        scan_seq = scan_seq.wrapping_add(1).max(1);
        populate_replay_snapshot(&mut replay_pop_buf, frame, live_play_epoch, scan_seq);
        if pass > 0 {
            let vc = usize::from(replay_pop_buf.veh_count).min(MAX_POP_VEHS);
            for v in &mut replay_pop_buf.vehs[..vc] {
                v.entity_gen = pass_generation(v.entity_gen, pass);
            }
            let pc = usize::from(replay_pop_buf.ped_count).min(MAX_POP_PEDS);
            for p in &mut replay_pop_buf.peds[..pc] {
                p.entity_gen = pass_generation(p.entity_gen, pass);
            }
        }
        peer.write_pop_local(&replay_pop_buf);

        let local = LocalSnapshot {
            valid: 1,
            role: 1,
            engine_ok: 1,
            natives_found: 299,
            natives_total: 299,
            time_ms: (args.capture_secs as u32 * 1000).saturating_add(elapsed_ms).max(1),
            health: 200,
            max_health: 200,
            model_key: PRIMARY_MODEL_KEY,
            pos: bot_stand_pos,
            heading: 0.0,
            wanted_level: 0,
            wanted_epoch: 0,
            ..LocalSnapshot::default()
        };
        peer.write_local(&local);

        // Observe host Mirror IPC telemetry (read-only!)
        let mut is_mirror_tick = false;
        let mut unique_v = 0usize;
        let mut dup_v = 0usize;
        let mut unique_p = 0usize;
        let mut dup_p = 0usize;
        let mut moving_v = 0usize;
        let mut parked_v = 0usize;
        let mut police_v = 0usize;
        let mut police_p = 0usize;

        if host.read_pop_remote_into(&mut host_remote_buf) {
            if host_remote_buf.zone.is_owner == 0 && host_remote_buf.zone.solo == 0 {
                host_mirror_saw_non_owner = true;
                is_mirror_tick = true;
            }
            let rpc = usize::from(host_remote_buf.zone.ped_count).min(MAX_POP_PEDS);
            let rvc = usize::from(host_remote_buf.zone.veh_count).min(MAX_POP_VEHS);
            host_mirror_max_remote_peds = host_mirror_max_remote_peds.max(rpc);
            host_mirror_max_remote_vehs = host_mirror_max_remote_vehs.max(rvc);

            seen_ped_id_set.clear();
            let mut mp = 0usize;
            let mut ped_err_this_tick: u32 = 0;
            for p in &host_remote_buf.peds[..rpc] {
                if p.active != 0 && p.net_id != 0 {
                    if !seen_ped_id_set.insert(p.net_id) {
                        dup_p += 1;
                    }
                    if p.kind == PopPedKind::Police as u8 {
                        police_p += 1;
                    }
                }
                if let Some(best_d) = frame
                    .peds
                    .iter()
                    .filter(|orig| {
                        orig.model_hash == p.model_hash
                            && orig.variation_hash == p.variation_hash
                            && orig.kind == p.kind
                    })
                    .map(|orig| dist3(orig.pos, p.pos))
                    .reduce(f32::min)
                    && best_d <= 2.5
                {
                    mp += 1;
                    ped_err_this_tick = ped_err_this_tick.max((best_d * 1000.0) as u32);
                }
            }
            unique_p = seen_ped_id_set.len();
            if unique_p > sample_ped_ids.len() && sample_ped_ids.len() < 10 {
                let mut ids: Vec<u16> = seen_ped_id_set.iter().copied().collect();
                ids.sort_unstable();
                ids.truncate(10);
                sample_ped_ids = ids;
            }

            seen_veh_id_set.clear();
            let mut mv = 0usize;
            let mut veh_err_this_tick: u32 = 0;
            for v in &host_remote_buf.vehs[..rvc] {
                if v.active != 0 && v.net_id != 0 {
                    if !seen_veh_id_set.insert(v.net_id) {
                        dup_v += 1;
                    }
                    if speed_mps(v.vel) >= MOVING_VEH_SPEED_MPS {
                        moving_v += 1;
                    } else {
                        parked_v += 1;
                    }
                    if v.kind == PopVehKind::Police as u8 {
                        police_v += 1;
                    }
                }
                if let Some(best_d) = frame
                    .vehs
                    .iter()
                    .filter(|orig| {
                        orig.model_hash == v.model_hash
                            && orig.look_hash == v.look_hash
                            && orig.kind == v.kind
                    })
                    .map(|orig| dist3(orig.pos, v.pos))
                    .reduce(f32::min)
                    && best_d <= 3.5
                {
                    mv += 1;
                    veh_err_this_tick = veh_err_this_tick.max((best_d * 1000.0) as u32);
                }
            }
            unique_v = seen_veh_id_set.len();
            if unique_v > sample_veh_ids.len() && sample_veh_ids.len() < 10 {
                let mut ids: Vec<u16> = seen_veh_id_set.iter().copied().collect();
                ids.sort_unstable();
                ids.truncate(10);
                sample_veh_ids = ids;
            }

            if mp > matched_peds_spatial {
                matched_peds_spatial = mp;
                max_matched_ped_err_mm = ped_err_this_tick;
            }
            if mv > matched_vehs_spatial {
                matched_vehs_spatial = mv;
                max_matched_veh_err_mm = veh_err_this_tick;
            }
        }

        let (mat_peds, mat_vehs) = if host.read_pop_local_into(&mut host_pop_buf) {
            (
                host_pop_buf.telemetry.peds_materialized.max(hh.world_pop_peds_live),
                host_pop_buf.telemetry.vehs_materialized.max(hh.world_pop_vehs_live),
            )
        } else {
            (hh.world_pop_peds_live, hh.world_pop_vehs_live)
        };
        if is_mirror_tick {
            tracker.record(MirrorSample {
                elapsed_ms,
                vehs_mat: mat_vehs,
                peds_mat: mat_peds,
                script_veh_used: hh.script_veh_used,
                unique_veh_ids: unique_v,
                dup_veh_ids: dup_v,
                unique_ped_ids: unique_p,
                dup_ped_ids: dup_p,
                moving_vehs: moving_v,
                parked_vehs: parked_v,
                police_vehs: police_v,
                police_peds: police_p,
            });
        }

        std::thread::sleep(Duration::from_millis(50));
    }

    // ---- STAGE 3: Release sim_owner cleanly & observe post-exit ownership + script_veh drain ----
    phases.emit(
        "playback_end",
        &[format!(
            "\"reason\":{}",
            json_escape(abort_reason.as_deref().unwrap_or(if trace_end_ms.is_some() { "trace_end" } else { "duration" }))
        )],
    );
    lease.release_sim_owner();
    let rel_t0 = Instant::now();
    let drain_window = Duration::from_secs(args.drain_secs.max(3));
    phases.emit("recovering", &[format!("\"secs\":{}", drain_window.as_secs())]);
    let mut host_regained_owner = false;
    let mut post_exit_script_veh_min: u16 = host.header().script_veh_used;
    let mut post_exit_script_veh_last: u16 = post_exit_script_veh_min;

    while rel_t0.elapsed() < drain_window {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        peer.header_raw().game_heartbeat.fetch_add(1, Ordering::Release);
        let hh = host.header();
        post_exit_script_veh_last = hh.script_veh_used;
        post_exit_script_veh_min = post_exit_script_veh_min.min(hh.script_veh_used);
        if host.read_pop_remote_into(&mut host_remote_buf)
            && (host_remote_buf.zone.is_owner != 0 || host_remote_buf.zone.solo != 0)
        {
            host_regained_owner = true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let conv = tracker.summarize();
    let drained = conv.peak_script_veh_mirror.saturating_sub(post_exit_script_veh_last);
    let status = if abort_reason.is_none() { "PASS" } else { "ABORTED_BY_WATCHDOG" };
    phases.emit(
        "done",
        &[format!("\"status\":{}", json_escape(status)), format!("\"host_regained_owner\":{host_regained_owner}")],
    );
    println!(
        "{{\"status\":\"{status}\",\"sim_owner_claimed\":true,\"abort_reason\":{},\"captured_frames\":{},\"cap_max_peds\":{cap_max_peds},\"cap_max_vehs\":{cap_max_vehs},\"cap_wire_max_peds\":{cap_wire_max_peds},\"cap_wire_max_vehs\":{cap_wire_max_vehs},\"host_mirror_saw_non_owner\":{host_mirror_saw_non_owner},\"host_mirror_max_remote_peds\":{host_mirror_max_remote_peds},\"host_mirror_max_remote_vehs\":{host_mirror_max_remote_vehs},\"matched_peds_exact_model_pos\":{matched_peds_spatial},\"matched_vehs_exact_model_pos\":{matched_vehs_spatial},\"max_matched_ped_err_mm\":{max_matched_ped_err_mm},\"max_matched_veh_err_mm\":{max_matched_veh_err_mm},\"host_max_mat_peds\":{},\"host_max_mat_vehs\":{},\"first_veh_s\":{},\"veh_95pct_s\":{},\"veh_100pct_s\":{},\"first_ped_s\":{},\"ped_95pct_s\":{},\"ped_100pct_s\":{},\"peak_unique_veh_ids\":{},\"peak_unique_ped_ids\":{},\"dup_veh_ids_max\":{},\"dup_ped_ids_max\":{},\"peak_moving_vehs\":{},\"peak_parked_vehs\":{},\"peak_police_vehs\":{},\"peak_police_peds\":{},\"sample_veh_ids\":{sample_veh_ids:?},\"sample_ped_ids\":{sample_ped_ids:?},\"baseline_script_veh_used\":{baseline_script_veh},\"peak_script_veh_mirror\":{},\"post_exit_script_veh_min\":{post_exit_script_veh_min},\"post_exit_script_veh_last\":{post_exit_script_veh_last},\"post_exit_script_veh_drained\":{drained},\"host_regained_owner\":{host_regained_owner},\"trace_span_ms\":{trace_span_ms},\"capture_from_file\":{from_file},\"loop_trace\":{},\"loop_passes\":{},\"trace_end_ms\":{},\"seam_common_ids\":{seam_common},\"seam_jumps_gt40m\":{seam_far},\"seam_max_m\":{seam_max_m:.1},\"dropped_invalid_peds\":{},\"dropped_dup_peds\":{},\"dropped_overlap_peds\":{},\"stripped_combat_flags\":{},\"dropped_shared_veh_occupants\":{},\"dropped_invalid_vehs\":{},\"dropped_dup_vehs\":{},\"dropped_overlap_vehs\":{}}}",
        abort_reason.as_ref().map_or("null".to_owned(), |r| json_escape(r)),
        frames.len(),
        conv.peak_mat_peds,
        conv.peak_mat_vehs,
        opt_ms_to_secs_json(conv.first_veh_ms),
        opt_ms_to_secs_json(conv.veh_95pct_ms),
        opt_ms_to_secs_json(conv.veh_100pct_ms),
        opt_ms_to_secs_json(conv.first_ped_ms),
        opt_ms_to_secs_json(conv.ped_95pct_ms),
        opt_ms_to_secs_json(conv.ped_100pct_ms),
        conv.peak_unique_veh_ids,
        conv.peak_unique_ped_ids,
        conv.dup_veh_ids_max,
        conv.dup_ped_ids_max,
        conv.peak_moving_vehs,
        conv.peak_parked_vehs,
        conv.peak_police_vehs,
        conv.peak_police_peds,
        conv.peak_script_veh_mirror,
        args.loop_trace,
        max_pass,
        trace_end_ms.map_or("null".to_owned(), |t| t.to_string()),
        sanitize_stats.dropped_invalid_peds,
        sanitize_stats.dropped_dup_peds,
        sanitize_stats.dropped_overlap_peds,
        sanitize_stats.stripped_combat_flags,
        sanitize_stats.dropped_shared_veh_occupants,
        sanitize_stats.dropped_invalid_vehs,
        sanitize_stats.dropped_dup_vehs,
        sanitize_stats.dropped_overlap_vehs,
    );
    if let Some(r) = abort_reason {
        bail!("{r}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_host(pos: [f32; 3], cell: [i16; 2]) -> HostHeadroom {
        HostHeadroom {
            attached: true,
            local_valid: true,
            pos,
            cell,
            flags: 0,
            party_wanted: 0,
            ped_pool_pct: 40,
            veh_pool_pct: 35,
            alloc_frag_pct: 4,
            script_veh_used: 8,
        }
    }

    fn make_frame(off: u32, epoch: u32, pos: [f32; 3], cell: [i16; 2], n_peds: u16, n_vehs: u16) -> CapturedFrame {
        let mut raw = LocalPopSnapshot::boxed_default();
        raw.pop_epoch = epoch;
        for i in 0..n_vehs {
            raw.vehs[usize::from(i)] = PopVehSlot {
                active: 1,
                net_id: i + 1,
                entity_gen: 1,
                model_hash: 0x1111_0000 + u64::from(i),
                pos: [pos[0] + 10.0 + f32::from(i), pos[1], pos[2]],
                ..PopVehSlot::default()
            };
        }
        raw.veh_count = n_vehs;
        for i in 0..n_peds {
            raw.peds[usize::from(i)] = PopPedSlot {
                active: 1,
                net_id: i + 1,
                entity_gen: 1,
                model_hash: 0x2222_0000 + u64::from(i),
                pos: [pos[0] + 5.0 + f32::from(i % 20), pos[1] + 2.0, pos[2]],
                ..PopPedSlot::default()
            };
        }
        raw.ped_count = n_peds;
        let mut st = SanitizeStats::default();
        sanitize_frame(&raw, off, cell, pos, 0.75, &mut st)
    }

    fn moving_frames(n: u32, period: u32) -> Vec<CapturedFrame> {
        (0..n)
            .map(|k| {
                let mut f = make_frame(k * period, 3, [0.0; 3], [0, 0], 0, 2);
                for v in &mut f.vehs {
                    v.pos[1] += 10.0 * (k * period) as f32 / 1000.0; // 10 m/s
                }
                f
            })
            .collect()
    }

    #[test]
    fn playback_ends_at_the_trace_end_instead_of_wrapping() {
        let frames = moving_frames(301, 100); // 30 s trace
        assert_eq!(select_play_frame(&frames, 0, false), PlayCursor::Frame { idx: 0, pass: 0 });
        assert_eq!(select_play_frame(&frames, 29_999, false), PlayCursor::Frame { idx: 299, pass: 0 });
        assert_eq!(select_play_frame(&frames, 30_050, false), PlayCursor::Frame { idx: 300, pass: 0 });
        // Old behaviour (`elapsed % span`) published frame 0 here: a 300 m jump for every car.
        assert_eq!(select_play_frame(&frames, 30_100, false), PlayCursor::End);
        assert_eq!(select_play_frame(&frames, 60_000, false), PlayCursor::End);
    }

    #[test]
    fn playback_never_publishes_a_future_frame() {
        let frames = moving_frames(11, 100);
        for t in 0..1_100u32 {
            if let PlayCursor::Frame { idx, .. } = select_play_frame(&frames, t, false) {
                assert!(frames[idx].offset_ms <= t, "t={t} idx={idx}");
                assert!(idx + 1 == frames.len() || frames[idx + 1].offset_ms > t);
            }
        }
    }

    #[test]
    fn explicit_loop_publishes_a_new_generation_each_pass() {
        let frames = moving_frames(301, 100);
        let PlayCursor::Frame { idx, pass } = select_play_frame(&frames, 31_000, true) else { panic!() };
        assert_eq!((idx, pass), (9, 1));
        for g in [1u16, 7, 0xffff] {
            let g1 = pass_generation(g, 1);
            let g2 = pass_generation(g, 2);
            assert!(g1 != 0 && g2 != 0 && g1 != g && g2 != g1, "g={g} g1={g1} g2={g2}");
        }
        assert_eq!(pass_generation(5, 0), 5);
    }

    #[test]
    fn trace_seam_counts_what_a_wrap_would_teleport() {
        let frames = moving_frames(301, 100);
        let (common, far, max_m) = trace_seam(&frames, 40.0);
        assert_eq!((common, far), (2, 2));
        assert!((max_m - 300.0).abs() < 0.5, "{max_m}");
        let short = moving_frames(31, 100); // 3 s, 30 m
        assert_eq!(trace_seam(&short, 40.0).1, 0);
    }

    #[test]
    fn capture_trace_carries_the_capturing_player_position() {
        let frames = vec![make_frame(0, 3, [1.0, 2.0, 3.0], [0, 0], 0, 3)];
        let text = capture_trace_text(&frames);
        assert!(text.contains("\"me\":[1.000,2.000,3.000],\"v\":["), "{text}");
        assert!(coop_proto::sync_eval::parse_trace(&text).is_ok());
    }

    #[test]
    fn phase_lines_are_single_line_json_without_paths() {
        let l = phase_line("rejected", 1234, &[format!("\"reason\":{}", json_escape("CellChanged \"x\"\nnext"))]);
        assert_eq!(l, "{\"phase\":\"rejected\",\"mono_ms\":1234,\"reason\":\"CellChanged \\\"x\\\"\\nnext\"}");
        assert!(!l.contains('\n'));
        assert_eq!(phase_line("playback", 5, &["\"span_ms\":59970".into()]), "{\"phase\":\"playback\",\"mono_ms\":5,\"span_ms\":59970}");
    }

    #[test]
    fn saved_capture_round_trips_every_published_field() {
        let mut frames = moving_frames(5, 100);
        frames[2].peds.push(PopPedSlot {
            active: 1,
            kind: 2,
            seat: -1,
            net_id: 77,
            entity_gen: 3,
            veh_net_id: 1,
            model_hash: u64::MAX - 5,
            pos: [1.25, -2.5, 3.0e-3],
            heading: 1.234_567_9,
            age_ms: 12,
            ..PopPedSlot::default()
        });
        frames[1].vehs[0].steer_i8 = -17;
        frames[1].vehs[0].rot = [0.1, -0.2, 5.917_3];
        frames[1].vehs[0].look_hash = 0xdead_beef;
        let text = capture_file_text(&frames);
        let back = parse_capture_file(&text).expect("parse");
        assert_eq!(back.len(), frames.len());
        for (a, b) in frames.iter().zip(&back) {
            assert_eq!((a.offset_ms, a.pop_epoch, a.cell, a.anchor_pos), (b.offset_ms, b.pop_epoch, b.cell, b.anchor_pos));
            assert_eq!(a.vehs, b.vehs);
            assert_eq!(a.peds, b.peds);
        }
    }

    #[test]
    fn saved_capture_rejects_truncated_or_invented_records() {
        let frames = moving_frames(3, 100);
        let text = capture_file_text(&frames);
        let cut: String = text.lines().take(text.lines().count() - 1).map(|l| format!("{l}\n")).collect();
        assert!(parse_capture_file(&cut).is_err(), "truncated last frame");
        assert!(parse_capture_file(&text.replacen("V 1 ", "V 1 9 ", 1)).is_err(), "extra field");
        assert!(parse_capture_file(&text.replacen("F 0 ", "F 0 x ", 1)).is_err(), "malformed");
        assert!(parse_capture_file("larp-sync-trace v1\n").is_err(), "wrong format");
        let nan = text.replacen(" 0 0 0 2 0\n", " NaN 0 0 2 0\n", 1);
        if nan != text {
            assert!(parse_capture_file(&nan).is_err(), "non-finite");
        }
    }

    #[test]
    fn capture_trace_round_trips_through_the_evaluator_parser() {
        let frames = vec![make_frame(0, 3, [0.0; 3], [0, 0], 0, 3), make_frame(100, 3, [0.0; 3], [0, 0], 0, 3)];
        let text = capture_trace_text(&frames);
        let tr = coop_proto::sync_eval::parse_trace(&text).expect("parse");
        let active = frames[0].vehs.iter().filter(|v| v.active != 0 && v.net_id != 0).count();
        assert_eq!(tr.tracks.len(), active);
        assert!(tr.tracks.iter().all(|t| t.samples.len() == 2));
    }

    #[test]
    fn sanitize_deduplicates_strips_combat_and_blocks_player_overlap() {
        let mut raw = LocalPopSnapshot::boxed_default();
        raw.pop_epoch = 3;
        raw.veh_count = 2;
        raw.vehs[0] = PopVehSlot { active: 1, net_id: 7, model_hash: 0xaa, pos: [10.0, 0.0, 0.0], ..PopVehSlot::default() };
        raw.vehs[1] = PopVehSlot { active: 1, net_id: 7, model_hash: 0xaa, pos: [12.0, 0.0, 0.0], ..PopVehSlot::default() };
        raw.ped_count = 4;
        raw.peds[0] = PopPedSlot {
            active: 1,
            net_id: 1,
            model_hash: 0xbb,
            flags: pop_pflag::COMBAT,
            veh_net_id: 7,
            seat: -1,
            pos: [10.0, 0.0, 0.0],
            ..PopPedSlot::default()
        };
        raw.peds[1] = PopPedSlot { active: 1, net_id: 1, model_hash: 0xbb, pos: [15.0, 0.0, 0.0], ..PopPedSlot::default() };
        raw.peds[2] = PopPedSlot { active: 1, net_id: 2, model_hash: 0xbb, pos: [0.1, 0.1, 0.0], ..PopPedSlot::default() };
        raw.peds[3] = PopPedSlot {
            active: 1,
            net_id: 3,
            model_hash: 0xbb,
            flags: pop_pflag::PARENT_SHARED_VEH,
            veh_net_id: 99,
            pos: [12.0, 0.0, 0.0],
            ..PopPedSlot::default()
        };

        let mut st = SanitizeStats::default();
        let clean = sanitize_frame(&raw, 100, [12, 17], [0.0, 0.0, 0.0], 0.75, &mut st);
        assert_eq!(clean.vehs.len(), 1);
        assert_eq!(clean.peds.len(), 1);
        assert_eq!(clean.peds[0].flags & pop_pflag::COMBAT, 0);
        assert_eq!(clean.peds[0].veh_net_id, 7);
        assert_eq!(st.dropped_dup_vehs, 1);
        assert_eq!(st.dropped_dup_peds, 1);
        assert_eq!(st.dropped_overlap_peds, 1);
        assert_eq!(st.stripped_combat_flags, 1);
        assert_eq!(st.dropped_shared_veh_occupants, 1);
    }

    #[test]
    fn fail_closed_gate_rejects_empty_stale_drift_and_headroom() {
        let c = ReplayContract::default();
        let h = sample_host([100.0, 200.0, 3.0], [12, 17]);
        let frames: Vec<_> = (0..12).map(|i| make_frame(i * 50, 2, [100.0, 200.0, 3.0], [12, 17], 180, 28)).collect();
        assert_eq!(validate_before_claim(&frames, 500, &h, &c), Ok((180, 28)));
        // Too few frames
        assert!(matches!(validate_before_claim(&frames[..5], 500, &h, &c), Err(ValidationError::TooFewFrames { .. })));
        // Empty capture
        let empty: Vec<_> = (0..12).map(|i| make_frame(i * 50, 2, [100.0, 200.0, 3.0], [12, 17], 0, 0)).collect();
        assert!(matches!(validate_before_claim(&empty, 500, &h, &c), Err(ValidationError::EmptyPopulation { .. })));
        // Stale capture
        assert!(matches!(validate_before_claim(&frames, 30_000, &h, &c), Err(ValidationError::CaptureTooOld { .. })));
        // Spatial drift > 15 m
        let drifted = sample_host([125.0, 200.0, 3.0], [12, 17]);
        assert!(matches!(validate_before_claim(&frames, 500, &drifted, &c), Err(ValidationError::SpatialDrift { .. })));
        // Cell change
        let moved_cell = sample_host([100.0, 200.0, 3.0], [13, 17]);
        assert!(matches!(validate_before_claim(&frames, 500, &moved_cell, &c), Err(ValidationError::CellChanged { .. })));
        // Pool headroom exceeded
        let mut high_pool = h.clone();
        high_pool.ped_pool_pct = 78;
        assert!(matches!(validate_before_claim(&frames, 500, &high_pool, &c), Err(ValidationError::HeadroomExceeded(_))));
    }

    #[test]
    fn convergence_tracker_computes_exact_first_95pct_and_100pct_milestones() {
        let mut t = ConvergenceTracker::default();
        // Mirror starts at t=1000 ms with 0 materialized, ramps to 60 vehs / 100 peds.
        t.record(MirrorSample { elapsed_ms: 1_000, vehs_mat: 0, peds_mat: 0, script_veh_used: 4, ..MirrorSample::default() });
        t.record(MirrorSample { elapsed_ms: 1_500, vehs_mat: 10, peds_mat: 20, script_veh_used: 14, unique_veh_ids: 10, moving_vehs: 6, parked_vehs: 4, police_vehs: 2, ..MirrorSample::default() });
        t.record(MirrorSample { elapsed_ms: 4_200, vehs_mat: 57, peds_mat: 95, script_veh_used: 60, unique_veh_ids: 57, unique_ped_ids: 95, moving_vehs: 14, parked_vehs: 43, police_vehs: 4, police_peds: 6, ..MirrorSample::default() });
        t.record(MirrorSample { elapsed_ms: 5_000, vehs_mat: 60, peds_mat: 100, script_veh_used: 64, unique_veh_ids: 60, unique_ped_ids: 100, moving_vehs: 14, parked_vehs: 46, police_vehs: 4, police_peds: 6, ..MirrorSample::default() });

        let s = t.summarize();
        assert_eq!(s.peak_mat_vehs, 60);
        assert_eq!(s.peak_mat_peds, 100);
        assert_eq!(s.first_veh_ms, Some(500));
        assert_eq!(s.veh_95pct_ms, Some(3_200)); // 57/60 == 95.0%
        assert_eq!(s.veh_100pct_ms, Some(4_000));
        assert_eq!(s.first_ped_ms, Some(500));
        assert_eq!(s.ped_95pct_ms, Some(3_200)); // 95/100 == 95.0%
        assert_eq!(s.ped_100pct_ms, Some(4_000));
        assert_eq!(s.peak_script_veh_mirror, 64);
        assert_eq!(s.dup_veh_ids_max, 0);
        assert_eq!(s.peak_police_vehs, 4);
    }
}
