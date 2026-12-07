//! Hard crash shields for long co-op sessions, as pure logic.
//!
//! - [`ModelBudget`]: caps simultaneous in-flight `RequestModel` streaming
//!   loads across the entire DLL ([`MAX_INFLIGHT_MODELS`]) to prevent block
//!   allocator free-list corruption under concurrent streaming.
//! - [`pool_allows_spawn`] / [`pool_fill_pct`]: reads live `used / capacity`
//!   from the title's person and vehicle pools and refuses new mirror spawns
//!   at or above [`POOL_CEILING_PCT`]%.
//! - [`RateGate`]: enforces global minimum intervals between mirrored person
//!   spawns ([`PED_SPAWN_MIN_MS`]), mirrored vehicle spawns
//!   ([`VEH_SPAWN_MIN_MS`]), and mirrored person AI retasks
//!   ([`PED_RETASK_MIN_MS`]).
//! - [`mirrors_paused`]: suspends ambient mirror creation and streaming during
//!   story missions, cutscenes, or character switches.

/// Maximum concurrent in-flight `RequestModel` loads across the entire DLL.
pub const MAX_INFLIGHT_MODELS: usize = 2;
/// Refuse new mirrored entity spawns when a pool reaches this fill percentage.
pub const POOL_CEILING_PCT: u32 = 80;
/// Global minimum interval between mirrored person spawns (ms).
pub const PED_SPAWN_MIN_MS: f64 = 200.0;
/// Global minimum interval between mirrored vehicle spawns (ms).
pub const VEH_SPAWN_MIN_MS: f64 = 300.0;
/// Minimum cooldown between AI retask calls on a mirrored person (ms).
pub const PED_RETASK_MIN_MS: f64 = 200.0;
/// Minimum interval between repeated pool-ceiling diagnostic log lines (ms).
pub const POOL_LOG_EVERY_MS: f64 = 10_000.0;

/// Tracks distinct model keys currently streaming via `RequestModel`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelBudget {
    loading: Vec<u64>,
}

impl ModelBudget {
    pub const fn new() -> ModelBudget {
        ModelBudget { loading: Vec::new() }
    }

    /// Whether `model` may start streaming right now without exceeding
    /// [`MAX_INFLIGHT_MODELS`]. A model already tracked is always allowed.
    pub fn can_request(&self, model: u64) -> bool {
        model != 0 && (self.loading.contains(&model) || self.loading.len() < MAX_INFLIGHT_MODELS)
    }

    /// Reserves a streaming slot for `model`; returns `false` if the global
    /// cap is full or `model == 0`.
    pub fn begin(&mut self, model: u64) -> bool {
        if !self.can_request(model) {
            return false;
        }
        if !self.loading.contains(&model) {
            self.loading.push(model);
        }
        true
    }

    /// Releases `model`'s streaming slot (on load completion, timeout, or drop).
    pub fn finish(&mut self, model: u64) {
        self.loading.retain(|&m| m != model);
    }

    /// Number of distinct models currently streaming.
    pub fn inflight(&self) -> usize {
        self.loading.len()
    }

    pub fn clear(&mut self) {
        self.loading.clear();
    }
}

/// Whether live pool occupancy `(used, capacity)` is strictly below
/// [`POOL_CEILING_PCT`]%. `None` (pool header unavailable) does not block.
pub fn pool_allows_spawn(fill: Option<(u32, u32)>) -> bool {
    match fill {
        None => true,
        Some((used, capacity)) => capacity > 0 && u64::from(used) * 100 < u64::from(capacity) * u64::from(POOL_CEILING_PCT),
    }
}

/// Pool fill as an integer percentage `0..=100` for diagnostic logging.
pub fn pool_fill_pct(used: u32, capacity: u32) -> u32 {
    if capacity == 0 {
        return 100;
    }
    ((u64::from(used) * 100) / u64::from(capacity)).min(100) as u32
}

/// Pool fill as a byte for IPC telemetry (`0..=100`, or
/// [`coop_ipc::POOL_PCT_UNKNOWN`] when the pool header cannot be read).
pub fn pool_pct_byte(fill: Option<(u32, u32)>) -> u8 {
    match fill {
        None => coop_ipc::POOL_PCT_UNKNOWN,
        Some((used, capacity)) => pool_fill_pct(used, capacity).min(100) as u8,
    }
}

/// Dynamic person bubble cap under live `PED_POOL` pressure:
/// `< 55%` -> 48, `55..70%` -> 24, `70..80%` -> 12, `>= 80%` -> 0.
pub fn ped_bubble_cap(fill: Option<(u32, u32)>) -> usize {
    match fill {
        None => coop_ipc::MAX_MIRROR_NPCS,
        Some((_, 0)) => 0,
        Some((used, capacity)) => {
            if !pool_allows_spawn(Some((used, capacity))) {
                return 0;
            }
            match pool_fill_pct(used, capacity) {
                0..=54 => coop_ipc::MAX_MIRROR_NPCS,
                55..=69 => 24,
                _ => 12,
            }
        }
    }
}

/// Dynamic vehicle bubble cap under live `VEHICLE_POOL` pressure:
/// `< 55%` -> 24, `55..70%` -> 12, `70..80%` -> 6, `>= 80%` -> 0.
pub fn veh_bubble_cap(fill: Option<(u32, u32)>) -> usize {
    match fill {
        None => coop_ipc::MAX_TRAFFIC,
        Some((_, 0)) => 0,
        Some((used, capacity)) => {
            if !pool_allows_spawn(Some((used, capacity))) {
                return 0;
            }
            match pool_fill_pct(used, capacity) {
                0..=54 => coop_ipc::MAX_TRAFFIC,
                55..=69 => 12,
                _ => 6,
            }
        }
    }
}

/// Simple cooldown gate for global spawn/retask/log rate limiting.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RateGate {
    last_ms: Option<f64>,
}

impl RateGate {
    /// Whether at least `min_ms` elapsed since the last [`RateGate::mark`].
    pub fn ready(&self, now: f64, min_ms: f64) -> bool {
        self.last_ms.is_none_or(|t| now - t >= min_ms)
    }

    /// Records an event at `now`.
    pub fn mark(&mut self, now: f64) {
        self.last_ms = Some(now);
    }

    /// Checks readiness and marks immediately if ready.
    pub fn take(&mut self, now: f64, min_ms: f64) -> bool {
        if self.ready(now, min_ms) {
            self.last_ms = Some(now);
            true
        } else {
            false
        }
    }

    pub fn reset(&mut self) {
        self.last_ms = None;
    }
}

/// Whether ambient NPC and street-vehicle mirror creation/streaming must pause
/// to avoid interfering with story transitions or character switches.
pub fn mirrors_paused(in_mission: bool, in_cutscene: bool, player_switching: bool) -> bool {
    in_mission || in_cutscene || player_switching
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_budget_caps_simultaneous_inflight_loads_at_two() {
        let mut b = ModelBudget::default();
        assert!(!b.can_request(0));
        assert!(!b.begin(0));
        assert!(b.begin(0x1111));
        assert_eq!(b.inflight(), 1);
        // Same model already in flight does not consume a second slot.
        assert!(b.begin(0x1111));
        assert_eq!(b.inflight(), 1);
        assert!(b.begin(0x2222));
        assert_eq!(b.inflight(), MAX_INFLIGHT_MODELS);
        // Third distinct model is rejected until one finishes.
        assert!(!b.can_request(0x3333));
        assert!(!b.begin(0x3333));
        // Finishing one frees a slot immediately.
        b.finish(0x1111);
        assert_eq!(b.inflight(), 1);
        assert!(b.can_request(0x3333));
        assert!(b.begin(0x3333));
        assert_eq!(b.inflight(), 2);
        b.clear();
        assert_eq!(b.inflight(), 0);
    }

    #[test]
    fn pool_ceiling_blocks_spawns_at_or_above_80_percent() {
        assert!(pool_allows_spawn(None), "unreadable pool does not deadlock");
        assert!(!pool_allows_spawn(Some((0, 0))), "zero capacity is unsafe");
        assert!(pool_allows_spawn(Some((79, 100))));
        assert!(!pool_allows_spawn(Some((80, 100))));
        assert!(!pool_allows_spawn(Some((95, 100))));
        // Typical 256-slot person pool and 300-slot vehicle pool.
        assert!(pool_allows_spawn(Some((204, 256))));
        assert!(!pool_allows_spawn(Some((205, 256))));
        assert!(pool_allows_spawn(Some((239, 300))));
        assert!(!pool_allows_spawn(Some((240, 300))));
        assert_eq!(pool_fill_pct(205, 256), 80);
        assert_eq!(pool_fill_pct(204, 256), 79);
        assert_eq!(pool_fill_pct(0, 0), 100);
        assert_eq!(pool_fill_pct(500, 300), 100);
    }

    #[test]
    fn rate_gate_enforces_spawn_and_retask_intervals() {
        let mut ped = RateGate::default();
        assert!(ped.ready(0.0, PED_SPAWN_MIN_MS));
        assert!(ped.take(100.0, PED_SPAWN_MIN_MS));
        assert!(!ped.ready(100.0 + PED_SPAWN_MIN_MS - 1.0, PED_SPAWN_MIN_MS));
        assert!(!ped.take(299.0, PED_SPAWN_MIN_MS));
        assert!(ped.take(300.0, PED_SPAWN_MIN_MS));

        let mut veh = RateGate::default();
        assert!(veh.take(0.0, VEH_SPAWN_MIN_MS));
        assert!(!veh.ready(299.0, VEH_SPAWN_MIN_MS));
        assert!(veh.ready(300.0, VEH_SPAWN_MIN_MS));
        veh.reset();
        assert!(veh.ready(10.0, VEH_SPAWN_MIN_MS));

        const {
            assert!(PED_SPAWN_MIN_MS == 200.0);
            assert!(VEH_SPAWN_MIN_MS == 300.0);
            assert!(PED_RETASK_MIN_MS == 200.0);
        }
    }

    #[test]
    fn mirrors_pause_during_missions_cutscenes_or_character_switches() {
        assert!(!mirrors_paused(false, false, false));
        assert!(mirrors_paused(true, false, false));
        assert!(mirrors_paused(false, true, false));
        assert!(mirrors_paused(false, false, true));
        assert!(mirrors_paused(true, true, true));
    }

    #[test]
    fn pool_pressure_auto_scales_npc_and_vehicle_bubble_caps() {
        assert_eq!(ped_bubble_cap(None), coop_ipc::MAX_MIRROR_NPCS);
        assert_eq!(ped_bubble_cap(Some((0, 0))), 0);
        assert_eq!(ped_bubble_cap(Some((54, 100))), 48);
        assert_eq!(ped_bubble_cap(Some((55, 100))), 24);
        assert_eq!(ped_bubble_cap(Some((69, 100))), 24);
        assert_eq!(ped_bubble_cap(Some((70, 100))), 12);
        assert_eq!(ped_bubble_cap(Some((79, 100))), 12);
        assert_eq!(ped_bubble_cap(Some((80, 100))), 0);

        assert_eq!(veh_bubble_cap(None), coop_ipc::MAX_TRAFFIC);
        assert_eq!(veh_bubble_cap(Some((0, 0))), 0);
        assert_eq!(veh_bubble_cap(Some((54, 100))), 24);
        assert_eq!(veh_bubble_cap(Some((55, 100))), 12);
        assert_eq!(veh_bubble_cap(Some((69, 100))), 12);
        assert_eq!(veh_bubble_cap(Some((70, 100))), 6);
        assert_eq!(veh_bubble_cap(Some((79, 100))), 6);
        assert_eq!(veh_bubble_cap(Some((80, 100))), 0);

        assert_eq!(pool_pct_byte(None), coop_ipc::POOL_PCT_UNKNOWN);
        assert_eq!(pool_pct_byte(Some((41, 100))), 41);
        assert_eq!(pool_pct_byte(Some((0, 0))), 100);
    }
}
