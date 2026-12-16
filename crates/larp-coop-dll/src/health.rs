//! Session health meter: tracks teleports/min, stand-in relocations/recreations,
//! secondary protagonist reclaims, zone ownership churn, typical position error
//! (median & p95 via a fixed-size histogram), vehicle collision-gate waits, and
//! peak engine entity counts against the title's hard caps (`100` script vehicles
//! and `600` peds).
//!
//! Pure deterministic Rust with zero OS/engine dependencies and zero per-sample
//! heap allocations, unit-tested on both Linux and Windows.

/// Default periodic health report cadence in milliseconds (2 minutes).
pub const HEALTH_REPORT_EVERY_MS: f64 = 120_000.0;
/// Position-error sampling cadence in milliseconds (2 Hz).
pub const POS_ERROR_SAMPLE_MS: f64 = 500.0;
/// Minimum session duration (ms) before emitting a final summary on clean exit
/// when no events occurred.
pub const MIN_FINAL_REPORT_MS: f64 = 1_000.0;

/// Title hard cap for script/mission vehicles (`< 0x65`, verified in build `1.0.2.1`).
pub const ENGINE_SCRIPT_VEH_CAP: u32 = 100;
/// Title ped capacity guardrail (`600` peds).
pub const ENGINE_PED_CAP: u32 = 600;
/// Warning threshold percentage (80 %) for approaching engine entity ceilings.
pub const POOL_WARN_PCT: u32 = 80;

/// Upper edges (metres) of the fixed-memory distance-error histogram.
/// High resolution near 0..2 m (`0.05..0.5 m` steps), widening smoothly up to `400 m` plus overflow.
const HIST_EDGES_M: [f32; 22] = [
    0.05, 0.10, 0.20, 0.35, 0.50, 0.75, 1.00, 1.50, 2.00, 3.00, 4.00, 6.00, 8.00, 12.0, 16.0, 25.0, 40.0, 60.0, 100.0, 150.0, 250.0,
    400.0,
];
const HIST_BUCKETS: usize = HIST_EDGES_M.len() + 1;

/// Fixed-memory histogram for continuous distance error (metres) over hours of play.
#[derive(Debug, Clone, PartialEq)]
pub struct DistanceHist {
    counts: [u32; HIST_BUCKETS],
    samples: u64,
    sum_m: f64,
    max_m: f32,
}

impl Default for DistanceHist {
    fn default() -> DistanceHist {
        DistanceHist { counts: [0; HIST_BUCKETS], samples: 0, sum_m: 0.0, max_m: 0.0 }
    }
}

impl DistanceHist {
    pub fn record(&mut self, meters: f32) {
        if !meters.is_finite() || meters < 0.0 {
            return;
        }
        let idx = HIST_EDGES_M.iter().position(|&edge| meters <= edge).unwrap_or(HIST_BUCKETS - 1);
        self.counts[idx] = self.counts[idx].saturating_add(1);
        self.samples = self.samples.saturating_add(1);
        self.sum_m += f64::from(meters);
        if meters > self.max_m {
            self.max_m = meters;
        }
    }

    pub fn samples(&self) -> u64 {
        self.samples
    }

    pub fn max_m(&self) -> f32 {
        self.max_m
    }

    pub fn mean_m(&self) -> Option<f32> {
        (self.samples > 0).then(|| (self.sum_m / self.samples as f64) as f32)
    }

    /// Approximate quantile `q` in `[0.0, 1.0]` using linear interpolation inside
    /// the containing bucket (capped at `max_m`).
    pub fn quantile(&self, q: f64) -> Option<f32> {
        if self.samples == 0 {
            return None;
        }
        let target = (q.clamp(0.0, 1.0) * self.samples as f64).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (i, &c) in self.counts.iter().enumerate() {
            if c == 0 {
                continue;
            }
            let prev = seen;
            seen = seen.saturating_add(u64::from(c));
            if seen >= target {
                let lo = if i == 0 { 0.0 } else { HIST_EDGES_M[i - 1] };
                let hi = if i < HIST_EDGES_M.len() {
                    HIST_EDGES_M[i].min(self.max_m.max(lo))
                } else {
                    self.max_m.max(lo)
                };
                let frac = ((target - prev) as f32 / c as f32).clamp(0.0, 1.0);
                return Some((lo + (hi - lo) * frac).min(self.max_m));
            }
        }
        Some(self.max_m)
    }

    pub fn median_m(&self) -> Option<f32> {
        self.quantile(0.50)
    }

    pub fn p95_m(&self) -> Option<f32> {
        self.quantile(0.95)
    }
}

/// Snapshot of live engine entity pool and script-vehicle counts fed into [`SessionHealth`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolSample {
    /// Live script/mission vehicle count checked against [`ENGINE_SCRIPT_VEH_CAP`] (`100`).
    pub script_vehs: Option<u32>,
    /// Live pending async vehicle requests added on top of `script_vehs`.
    pub pending_veh_reqs: Option<u32>,
    /// Live count in the world entity manager's 100-slot pending vehicle creation set.
    pub pending_veh_set: Option<u32>,
    /// Live `(used, capacity)` of the global script entity reference pool.
    pub ref_pool: Option<(u32, u32)>,
    /// Live `(used, capacity)` of the vehicle pool.
    pub veh_pool: Option<(u32, u32)>,
    /// Live `(used, capacity)` of the ped pool.
    pub ped_pool: Option<(u32, u32)>,
    /// Live streaming allocator fragmentation percentage (`0..=100`, or `255` unknown).
    pub alloc_frag_pct: u8,
}

/// Reason a remote stand-in was recreated instead of moved smoothly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecreateReason {
    /// Distance jump `> 25 m` triggered stand-in recreation.
    TeleportGap,
    /// Removed by engine, respawned far, died locally, or character model switched.
    Other,
}

/// Session-wide stability & entity-cap scorecard tracked by `larp_coop.dll`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHealth {
    active: bool,
    started_ms: f64,
    last_report_ms: f64,
    last_pos_sample_ms: f64,

    // Teleports / warps
    pub ped_warps: u32,
    pub stuck_warps: u32,
    pub veh_warps: u32,

    // Relocations / recreations / secondary protagonist tug-of-war
    pub recreate_tp: u32,
    pub recreate_other: u32,
    pub max_tp_gap_m: f32,
    pub secondary_parks: u32,
    pub secondary_reclaims: u32,
    pub secondary_restores: u32,

    // Vehicle collision gate waits & timeouts
    pub veh_col_holds: u32,
    pub veh_col_timeouts: u32,

    // Local view of zone ownership churn
    last_zone: Option<(i16, i16, u8, bool, bool)>,
    pub zone_owner_changes: u32,
    pub zone_role_flips: u32,

    // Position error distributions (metres)
    pub ped_err: DistanceHist,
    pub veh_err: DistanceHist,

    // Engine entity peaks (100 script vehicles / 600 peds guardrails)
    pub script_veh_seen: bool,
    pub script_veh_cur: u32,
    pub script_veh_peak: u32,
    pub pending_veh_req_peak: u32,
    pub pending_veh_set_seen: bool,
    pub pending_veh_set_cur: u32,
    pub pending_veh_set_peak: u32,
    pub ref_pool_cur_pct: u8,
    pub ref_pool_peak_pct: u8,
    pub ref_pool_seen: bool,
    pub veh_pool_cur: u32,
    pub veh_pool_peak: u32,
    pub veh_pool_cap: u32,
    pub ped_pool_cur: u32,
    pub ped_pool_peak: u32,
    pub ped_pool_cap: u32,
    pub alloc_frag_peak: u8,
}

impl Default for SessionHealth {
    fn default() -> SessionHealth {
        SessionHealth {
            active: false,
            started_ms: 0.0,
            last_report_ms: 0.0,
            last_pos_sample_ms: f64::MIN,
            ped_warps: 0,
            stuck_warps: 0,
            veh_warps: 0,
            recreate_tp: 0,
            recreate_other: 0,
            max_tp_gap_m: 0.0,
            secondary_parks: 0,
            secondary_reclaims: 0,
            secondary_restores: 0,
            veh_col_holds: 0,
            veh_col_timeouts: 0,
            last_zone: None,
            zone_owner_changes: 0,
            zone_role_flips: 0,
            ped_err: DistanceHist::default(),
            veh_err: DistanceHist::default(),
            script_veh_seen: false,
            script_veh_cur: 0,
            script_veh_peak: 0,
            pending_veh_req_peak: 0,
            pending_veh_set_seen: false,
            pending_veh_set_cur: 0,
            pending_veh_set_peak: 0,
            ref_pool_cur_pct: 0,
            ref_pool_peak_pct: 0,
            ref_pool_seen: false,
            veh_pool_cur: 0,
            veh_pool_peak: 0,
            veh_pool_cap: 0,
            ped_pool_cur: 0,
            ped_pool_peak: 0,
            ped_pool_cap: 0,
            alloc_frag_peak: 0,
        }
    }
}

impl SessionHealth {
    /// Starts tracking a new connected session if not already active.
    pub fn begin(&mut self, now_ms: f64) {
        if !self.active {
            *self = SessionHealth {
                active: true,
                started_ms: now_ms,
                last_report_ms: now_ms,
                last_pos_sample_ms: f64::MIN,
                ..SessionHealth::default()
            };
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn record_ped_warp(&mut self, gap_m: f32) {
        if !self.active {
            return;
        }
        self.ped_warps = self.ped_warps.saturating_add(1);
        if gap_m.is_finite() && gap_m > self.max_tp_gap_m {
            self.max_tp_gap_m = gap_m;
        }
    }

    pub fn record_stuck_warp(&mut self, gap_m: f32) {
        if !self.active {
            return;
        }
        self.stuck_warps = self.stuck_warps.saturating_add(1);
        if gap_m.is_finite() && gap_m > self.max_tp_gap_m {
            self.max_tp_gap_m = gap_m;
        }
    }

    pub fn record_veh_warp(&mut self, gap_m: f32) {
        if !self.active {
            return;
        }
        self.veh_warps = self.veh_warps.saturating_add(1);
        if gap_m.is_finite() && gap_m > self.max_tp_gap_m {
            self.max_tp_gap_m = gap_m;
        }
    }

    pub fn record_stand_in_recreate(&mut self, reason: RecreateReason, gap_m: Option<f32>) {
        if !self.active {
            return;
        }
        match reason {
            RecreateReason::TeleportGap => self.recreate_tp = self.recreate_tp.saturating_add(1),
            RecreateReason::Other => self.recreate_other = self.recreate_other.saturating_add(1),
        }
        if let Some(g) = gap_m
            && g.is_finite()
            && g > self.max_tp_gap_m
        {
            self.max_tp_gap_m = g;
        }
    }

    pub fn record_secondary_park(&mut self) {
        if self.active {
            self.secondary_parks = self.secondary_parks.saturating_add(1);
        }
    }

    pub fn record_secondary_reclaim(&mut self) {
        if self.active {
            self.secondary_reclaims = self.secondary_reclaims.saturating_add(1);
        }
    }

    pub fn record_secondary_restore(&mut self) {
        if self.active {
            self.secondary_restores = self.secondary_restores.saturating_add(1);
        }
    }

    pub fn record_veh_col_hold(&mut self) {
        if self.active {
            self.veh_col_holds = self.veh_col_holds.saturating_add(1);
        }
    }

    pub fn record_veh_col_timeout(&mut self) {
        if self.active {
            self.veh_col_timeouts = self.veh_col_timeouts.saturating_add(1);
        }
    }

    /// Observes the client's current zone assignment (`owner_id == 0` means unassigned).
    pub fn observe_zone(&mut self, cell_x: i16, cell_y: i16, owner_id: u8, is_owner: bool, solo: bool) {
        if !self.active || owner_id == 0 {
            return;
        }
        let next = (cell_x, cell_y, owner_id, is_owner, solo);
        if let Some(prev) = self.last_zone {
            if prev.2 != owner_id {
                self.zone_owner_changes = self.zone_owner_changes.saturating_add(1);
            }
            if !prev.4 && !solo && prev.3 != is_owner {
                self.zone_role_flips = self.zone_role_flips.saturating_add(1);
            }
        }
        self.last_zone = Some(next);
    }

    /// Returns `true` when position errors should be sampled this tick (`2 Hz`).
    pub fn pos_sample_due(&mut self, now_ms: f64) -> bool {
        if !self.active {
            return false;
        }
        if now_ms - self.last_pos_sample_ms >= POS_ERROR_SAMPLE_MS {
            self.last_pos_sample_ms = now_ms;
            true
        } else {
            false
        }
    }

    pub fn record_ped_error(&mut self, meters: f32) {
        if self.active {
            self.ped_err.record(meters);
        }
    }

    pub fn record_veh_error(&mut self, meters: f32) {
        if self.active {
            self.veh_err.record(meters);
        }
    }

    pub fn observe_pools(&mut self, sample: PoolSample) {
        if !self.active {
            return;
        }
        if let Some(sv) = sample.script_vehs {
            self.script_veh_seen = true;
            self.script_veh_cur = sv;
            self.script_veh_peak = self.script_veh_peak.max(sv);
        }
        if let Some(pend) = sample.pending_veh_reqs {
            self.pending_veh_req_peak = self.pending_veh_req_peak.max(pend);
        }
        if let Some(pend_set) = sample.pending_veh_set {
            self.pending_veh_set_seen = true;
            self.pending_veh_set_cur = pend_set;
            self.pending_veh_set_peak = self.pending_veh_set_peak.max(pend_set);
        }
        if let Some((used, cap)) = sample.ref_pool
            && cap > 0
        {
            self.ref_pool_seen = true;
            let pct = ((u64::from(used) * 100) / u64::from(cap)).min(100) as u8;
            self.ref_pool_cur_pct = pct;
            self.ref_pool_peak_pct = self.ref_pool_peak_pct.max(pct);
        }
        if let Some((used, cap)) = sample.veh_pool {
            self.veh_pool_cur = used;
            self.veh_pool_peak = self.veh_pool_peak.max(used);
            self.veh_pool_cap = cap;
        }
        if let Some((used, cap)) = sample.ped_pool {
            self.ped_pool_cur = used;
            self.ped_pool_peak = self.ped_pool_peak.max(used);
            self.ped_pool_cap = cap;
        }
        if sample.alloc_frag_pct <= 100 {
            self.alloc_frag_peak = self.alloc_frag_peak.max(sample.alloc_frag_pct);
        }
    }

    pub fn total_warps(&self) -> u32 {
        self.ped_warps
            .saturating_add(self.stuck_warps)
            .saturating_add(self.veh_warps)
    }

    pub fn total_relocations(&self) -> u32 {
        self.recreate_tp
            .saturating_add(self.recreate_other)
            .saturating_add(self.secondary_parks)
            .saturating_add(self.secondary_reclaims)
    }

    /// Teleports/warps per minute across the active session duration.
    pub fn tps_per_min(&self, now_ms: f64) -> f64 {
        let mins = ((now_ms - self.started_ms).max(1_000.0)) / 60_000.0;
        f64::from(self.total_warps()) / mins
    }

    /// Returns `true` if any **peak** pool metric crossed its warning threshold during the session.
    pub fn near_entity_ceiling(&self) -> bool {
        let sv_warn = self.script_veh_seen
            && self.script_veh_peak.saturating_mul(100) >= ENGINE_SCRIPT_VEH_CAP.saturating_mul(POOL_WARN_PCT);
        let ped_cap = if self.ped_pool_cap > 0 { self.ped_pool_cap.min(ENGINE_PED_CAP) } else { ENGINE_PED_CAP };
        let ped_warn = self.ped_pool_peak.saturating_mul(100) >= ped_cap.saturating_mul(POOL_WARN_PCT);
        let pend_warn = self.pending_veh_set_seen && self.pending_veh_set_peak >= 60;
        let ref_warn = self.ref_pool_seen && self.ref_pool_peak_pct >= 75;
        sv_warn || ped_warn || pend_warn || ref_warn
    }

    /// Returns `true` if any **current** (live) pool metric is currently at or above its warning
    /// threshold, distinguishing active pool pressure from a recovered historical peak.
    pub fn currently_near_entity_ceiling(&self) -> bool {
        let sv_warn = self.script_veh_seen
            && self.script_veh_cur.saturating_mul(100) >= ENGINE_SCRIPT_VEH_CAP.saturating_mul(POOL_WARN_PCT);
        let ped_cap = if self.ped_pool_cap > 0 { self.ped_pool_cap.min(ENGINE_PED_CAP) } else { ENGINE_PED_CAP };
        let ped_warn = self.ped_pool_cap > 0 && self.ped_pool_cur.saturating_mul(100) >= ped_cap.saturating_mul(POOL_WARN_PCT);
        let pend_warn = self.pending_veh_set_seen && self.pending_veh_set_cur >= 60;
        let ref_warn = self.ref_pool_seen && self.ref_pool_cur_pct >= 75;
        sv_warn || ped_warn || pend_warn || ref_warn
    }

    /// Formats a compact, single-line session health scorecard for `larp-coop.log`.
    pub fn format_report(&self, kind: &str, now_ms: f64) -> String {
        let elapsed_min = ((now_ms - self.started_ms).max(0.0)) / 60_000.0;
        let tpm = self.tps_per_min(now_ms);
        let ped_err = match (self.ped_err.median_m(), self.ped_err.p95_m()) {
            (Some(p50), Some(p95)) => format!("{p50:.2}m/{p95:.2}m(max {:.1}m,n={})", self.ped_err.max_m(), self.ped_err.samples()),
            _ => "-".into(),
        };
        let veh_err = match (self.veh_err.median_m(), self.veh_err.p95_m()) {
            (Some(p50), Some(p95)) => format!("{p50:.2}m/{p95:.2}m(max {:.1}m,n={})", self.veh_err.max_m(), self.veh_err.samples()),
            _ => "-".into(),
        };
        let script_veh_txt = if self.script_veh_seen {
            format!(
                "{}/{}(cur {},+{}req)",
                self.script_veh_peak, ENGINE_SCRIPT_VEH_CAP, self.script_veh_cur, self.pending_veh_req_peak
            )
        } else {
            "n/a".into()
        };
        let veh_pool_txt = if self.veh_pool_cap > 0 {
            format!("{}/{}(cur {})", self.veh_pool_peak, self.veh_pool_cap, self.veh_pool_cur)
        } else {
            "n/a".into()
        };
        let ped_pool_txt = if self.ped_pool_cap > 0 {
            format!("{}/{}(cur {},limit {})", self.ped_pool_peak, self.ped_pool_cap, self.ped_pool_cur, ENGINE_PED_CAP)
        } else {
            "n/a".into()
        };
        let extras = match (self.pending_veh_set_seen, self.ref_pool_seen) {
            (true, true) => format!(
                " pend_veh={}/100 ref_pool={}%(cur {}%)",
                self.pending_veh_set_peak, self.ref_pool_peak_pct, self.ref_pool_cur_pct
            ),
            (true, false) => format!(" pend_veh={}/100", self.pending_veh_set_peak),
            (false, true) => format!(" ref_pool={}%(cur {}%)", self.ref_pool_peak_pct, self.ref_pool_cur_pct),
            (false, false) => String::new(),
        };
        let warn = if self.currently_near_entity_ceiling() {
            " [POOL_WARN]"
        } else if self.near_entity_ceiling() {
            " [POOL_WARN_PEAK]"
        } else {
            ""
        };
        format!(
            "health [{kind} {elapsed_min:.1}m]: tps/min={tpm:.2} (ped={} stuck={} veh={} max_jump={:.1}m) | \
             relocs={} (recreate_tp={} other={} sec_park={} reclaim={} restore={}) | \
             zones={} (role_flips={}) | pos_err ped={ped_err} veh={veh_err} | \
             col_hold={}(to={}) | peaks script_veh={script_veh_txt} veh={veh_pool_txt} ped={ped_pool_txt} frag={}%{extras}{warn}",
            self.ped_warps,
            self.stuck_warps,
            self.veh_warps,
            self.max_tp_gap_m,
            self.total_relocations(),
            self.recreate_tp,
            self.recreate_other,
            self.secondary_parks,
            self.secondary_reclaims,
            self.secondary_restores,
            self.zone_owner_changes,
            self.zone_role_flips,
            self.veh_col_holds,
            self.veh_col_timeouts,
            self.alloc_frag_peak,
        )
    }

    /// Emits a periodic report line if `interval_ms` has elapsed since the previous one.
    pub fn poll_periodic(&mut self, now_ms: f64, interval_ms: f64) -> Option<String> {
        if !self.active || interval_ms <= 0.0 || now_ms - self.last_report_ms < interval_ms {
            return None;
        }
        self.last_report_ms = now_ms;
        Some(self.format_report("periodic", now_ms))
    }

    /// Ends the current session and returns the final report line (if meaningful), resetting state.
    pub fn finish(&mut self, now_ms: f64) -> Option<String> {
        if !self.active {
            return None;
        }
        let elapsed = now_ms - self.started_ms;
        let has_data = elapsed >= MIN_FINAL_REPORT_MS
            || self.total_warps() > 0
            || self.total_relocations() > 0
            || self.zone_owner_changes > 0
            || self.ped_err.samples() > 0
            || self.veh_err.samples() > 0;
        let report = has_data.then(|| self.format_report("final", now_ms));
        *self = SessionHealth::default();
        report
    }
}

/// Parses an optional report interval override in ms (`5_000..=3_600_000 ms`).
pub fn parse_report_interval_ms(raw: Option<&str>) -> f64 {
    raw.and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && (5_000.0..=3_600_000.0).contains(v))
        .unwrap_or(HEALTH_REPORT_EVERY_MS)
}

/// Structured client-side synchronization diagnostics comparing received remote actions
/// against native engine applications, fallbacks, boarding holds, and safety guards.
/// Pure zero-heap counters formatted alongside periodic [`SessionHealth`] reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncDiagnostics {
    pub shots_rx: u32,
    pub shots_native: u32,
    pub shots_tracer: u32,
    pub shots_skipped_unarmed: u32,
    pub reloads_started: u32,
    pub reloads_confirmed: u32,
    pub driveby_aims: u32,
    pub driveby_stops: u32,
    pub driveby_shots: u32,
    pub veh_look_captures: u32,
    pub veh_look_applies: u32,
    pub veh_look_verify_fixes: u32,
    pub veh_visual_applies: u32,
    pub veh_door_ops: u32,
    pub veh_door_holds_deferred: u32,
    pub seat_shuffles: u32,
    pub delete_ledger_dups: u32,
    pub delete_ledger_stale_skips: u32,
    pub hang_events: u32,
    pub max_hang_ms: u64,
}

impl SyncDiagnostics {
    pub fn reset(&mut self) {
        *self = SyncDiagnostics::default();
    }

    pub fn has_activity(&self) -> bool {
        self.shots_rx > 0
            || self.reloads_started > 0
            || self.driveby_aims > 0
            || self.driveby_shots > 0
            || self.veh_look_captures > 0
            || self.veh_look_applies > 0
            || self.veh_visual_applies > 0
            || self.veh_door_ops > 0
            || self.veh_door_holds_deferred > 0
            || self.seat_shuffles > 0
            || self.delete_ledger_dups > 0
            || self.delete_ledger_stale_skips > 0
            || self.hang_events > 0
    }

    /// Formats a concise single-line `sync_diag` report for `larp-coop.log`.
    pub fn format_summary(&self, kind: &str) -> String {
        format!(
            "sync_diag [{kind}]: shots(rx={} nat={} trc={} skip={}) reload(start={} ok={}) \
             driveby(aim={} stop={} shot={}) veh_look(cap={} app={} vfix={}) veh_vis={} \
             doors(op={} hold_def={}) seat_shuf={} del_guard(dup={} stale={}) hang(n={} max={}ms)",
            self.shots_rx,
            self.shots_native,
            self.shots_tracer,
            self.shots_skipped_unarmed,
            self.reloads_started,
            self.reloads_confirmed,
            self.driveby_aims,
            self.driveby_stops,
            self.driveby_shots,
            self.veh_look_captures,
            self.veh_look_applies,
            self.veh_look_verify_fixes,
            self.veh_visual_applies,
            self.veh_door_ops,
            self.veh_door_holds_deferred,
            self.seat_shuffles,
            self.delete_ledger_dups,
            self.delete_ledger_stale_skips,
            self.hang_events,
            self.max_hang_ms,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_computes_accurate_median_p95_and_ignores_invalid() {
        let mut h = DistanceHist::default();
        h.record(f32::NAN);
        h.record(-1.0);
        h.record(f32::INFINITY);
        assert_eq!(h.samples(), 0);
        assert_eq!(h.median_m(), None);

        for _ in 0..50 {
            h.record(0.25);
        }
        for _ in 0..45 {
            h.record(1.2);
        }
        for _ in 0..5 {
            h.record(15.0);
        }
        assert_eq!(h.samples(), 100);
        let p50 = h.median_m().unwrap();
        let p95 = h.p95_m().unwrap();
        assert!((0.20..=0.40).contains(&p50), "p50={p50}");
        assert!((1.00..=1.60).contains(&p95), "p95={p95}");
        assert!((h.max_m() - 15.0).abs() < 1e-3);
        assert!(h.mean_m().unwrap() > 1.0);
    }

    #[test]
    fn session_health_tracks_all_counters_rates_and_peaks() {
        let mut s = SessionHealth::default();
        s.begin(10_000.0);
        s.record_ped_warp(18.5);
        s.record_stuck_warp(4.2);
        s.record_veh_warp(32.0);
        s.record_stand_in_recreate(RecreateReason::TeleportGap, Some(277.2));
        s.record_stand_in_recreate(RecreateReason::Other, None);
        s.record_secondary_park();
        s.record_secondary_reclaim();
        s.record_secondary_restore();
        s.record_veh_col_hold();
        s.record_veh_col_timeout();

        s.observe_zone(-19, -44, 1, true, false);
        s.observe_zone(-18, -44, 3, false, false);
        s.observe_zone(-19, -44, 1, true, false);
        assert_eq!(s.zone_owner_changes, 2);
        assert_eq!(s.zone_role_flips, 2);

        assert!(s.pos_sample_due(10_500.0));
        assert!(!s.pos_sample_due(10_700.0));
        assert!(s.pos_sample_due(11_000.0));
        s.record_ped_error(0.4);
        s.record_veh_error(1.1);

        s.observe_pools(PoolSample {
            script_vehs: Some(82),
            pending_veh_reqs: Some(2),
            pending_veh_set: Some(4),
            ref_pool: Some((150, 1000)),
            veh_pool: Some((44, 256)),
            ped_pool: Some((120, 600)),
            alloc_frag_pct: 19,
        });
        assert!(s.near_entity_ceiling());

        // 2 minutes later -> 3 warps / 2.0 min = 1.50 tps/min.
        let periodic = s.poll_periodic(130_000.0, HEALTH_REPORT_EVERY_MS).expect("periodic due");
        assert!(periodic.contains("tps/min=1.50"));
        assert!(periodic.contains("max_jump=277.2m"));
        assert!(periodic.contains("recreate_tp=1"));
        assert!(periodic.contains("reclaim=1"));
        assert!(periodic.contains("zones=2 (role_flips=2)"));
        assert!(periodic.contains("col_hold=1(to=1)"));
        assert!(periodic.contains("script_veh=82/100"));
        assert!(periodic.contains("pend_veh=4/100"));
        assert!(periodic.contains("ref_pool=15%"));
        assert!(periodic.contains("[POOL_WARN]"));

        // Second poll right after is suppressed until next interval.
        assert!(s.poll_periodic(140_000.0, HEALTH_REPORT_EVERY_MS).is_none());

        let final_line = s.finish(160_000.0).expect("final summary");
        assert!(final_line.contains("health [final 2.5m]"));
        assert!(!s.is_active());
        assert!(s.finish(170_000.0).is_none());
    }

    #[test]
    fn solo_zone_transitions_do_not_count_as_shared_role_flips() {
        let mut s = SessionHealth::default();
        s.begin(0.0);
        s.observe_zone(0, 0, 1, true, true);
        s.observe_zone(1, 0, 2, false, false);
        assert_eq!(s.zone_owner_changes, 1);
        assert_eq!(s.zone_role_flips, 0);
    }

    #[test]
    fn parse_interval_clamps_invalid_values() {
        assert_eq!(parse_report_interval_ms(None), HEALTH_REPORT_EVERY_MS);
        assert_eq!(parse_report_interval_ms(Some("100")), HEALTH_REPORT_EVERY_MS);
        assert_eq!(parse_report_interval_ms(Some("30000")), 30_000.0);
    }

    #[test]
    fn session_health_distinguishes_live_pool_pressure_from_recovered_peak() {
        let mut s = SessionHealth::default();
        s.begin(0.0);
        s.observe_pools(PoolSample {
            script_vehs: Some(7),
            pending_veh_reqs: Some(0),
            pending_veh_set: Some(0),
            ref_pool: Some((570, 1000)),
            veh_pool: Some((371, 700)),
            ped_pool: Some((546, 600)),
            alloc_frag_pct: 4,
        });
        assert!(s.near_entity_ceiling());
        assert!(s.currently_near_entity_ceiling());
        let live_warn = s.format_report("periodic", 120_000.0);
        assert!(live_warn.contains("ped=546/600(cur 546,limit 600)"));
        assert!(live_warn.contains("veh=371/700(cur 371)"));
        assert!(live_warn.contains("ref_pool=57%(cur 57%)"));
        assert!(live_warn.ends_with(" [POOL_WARN]"));

        // Live pools recover below thresholds -> peak stays recorded with [POOL_WARN_PEAK] + live `cur`.
        s.observe_pools(PoolSample {
            script_vehs: Some(11),
            pending_veh_reqs: Some(0),
            pending_veh_set: Some(0),
            ref_pool: Some((320, 1000)),
            veh_pool: Some((180, 700)),
            ped_pool: Some((260, 600)),
            alloc_frag_pct: 4,
        });
        assert!(s.near_entity_ceiling());
        assert!(!s.currently_near_entity_ceiling());
        let recovered = s.format_report("final", 240_000.0);
        assert!(recovered.contains("ped=546/600(cur 260,limit 600)"));
        assert!(recovered.contains("veh=371/700(cur 180)"));
        assert!(recovered.contains("ref_pool=57%(cur 32%)"));
        assert!(recovered.ends_with(" [POOL_WARN_PEAK]"));
    }

    #[test]
    fn sync_diagnostics_formats_structured_summary_and_detects_activity() {
        let mut d = SyncDiagnostics::default();
        assert!(!d.has_activity());
        d.shots_rx = 12;
        d.shots_native = 10;
        d.shots_tracer = 2;
        d.reloads_started = 2;
        d.reloads_confirmed = 2;
        d.driveby_aims = 4;
        d.driveby_stops = 1;
        d.veh_look_applies = 18;
        d.veh_visual_applies = 9;
        d.veh_door_ops = 4;
        d.veh_door_holds_deferred = 3;
        d.seat_shuffles = 2;
        d.delete_ledger_dups = 1;
        assert!(d.has_activity());
        let line = d.format_summary("periodic");
        assert!(line.contains("shots(rx=12 nat=10 trc=2 skip=0)"));
        assert!(line.contains("reload(start=2 ok=2)"));
        assert!(line.contains("veh_vis=9"));
        assert!(line.contains("doors(op=4 hold_def=3)"));
        assert!(line.contains("seat_shuf=2"));
        assert!(line.contains("del_guard(dup=1 stale=0)"));
    }
}
