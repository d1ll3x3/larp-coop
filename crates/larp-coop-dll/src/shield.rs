//! Hard crash shields for long co-op sessions (v2).
//!
//! - [`ModelBudget`]: caps simultaneous in-flight `RequestModel` loads at
//!   [`MAX_INFLIGHT_MODELS`] (`2`) across the entire DLL.
//! - [`pool_allows_spawn`] / [`pool_fill_pct`] / [`pool_pct_byte`]: live
//!   occupancy checks against `PED_POOL` / `VEHICLE_POOL` (`< 80%`).
//! - [`RateGate`]: cooldown gate for pacing spawns and retasks.

/// Maximum concurrent in-flight `RequestModel` loads across the entire DLL.
pub const MAX_INFLIGHT_MODELS: usize = 2;
/// Refuse new spawns when a pool reaches this fill percentage.
pub const POOL_CEILING_PCT: u32 = 80;
/// Global minimum interval between ped spawns (ms).
pub const PED_SPAWN_MIN_MS: f64 = 200.0;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelBudget {
    loading: Vec<u64>,
}

impl ModelBudget {
    pub const fn new() -> ModelBudget {
        ModelBudget { loading: Vec::new() }
    }

    pub fn can_request(&self, model: u64) -> bool {
        model != 0 && (self.loading.contains(&model) || self.loading.len() < MAX_INFLIGHT_MODELS)
    }

    pub fn begin(&mut self, model: u64) -> bool {
        if !self.can_request(model) {
            return false;
        }
        if !self.loading.contains(&model) {
            self.loading.push(model);
        }
        true
    }

    pub fn finish(&mut self, model: u64) {
        self.loading.retain(|&m| m != model);
    }

    pub fn inflight(&self) -> usize {
        self.loading.len()
    }

    pub fn clear(&mut self) {
        self.loading.clear();
    }
}

pub fn pool_allows_spawn(fill: Option<(u32, u32)>) -> bool {
    match fill {
        None => true,
        Some((used, capacity)) => capacity > 0 && u64::from(used) * 100 < u64::from(capacity) * u64::from(POOL_CEILING_PCT),
    }
}

pub fn pool_fill_pct(used: u32, capacity: u32) -> u32 {
    if capacity == 0 {
        return 100;
    }
    ((u64::from(used) * 100) / u64::from(capacity)).min(100) as u32
}

pub fn pool_pct_byte(fill: Option<(u32, u32)>) -> u8 {
    match fill {
        None => coop_ipc::POOL_PCT_UNKNOWN,
        Some((used, capacity)) => pool_fill_pct(used, capacity).min(100) as u8,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RateGate {
    last_ms: Option<f64>,
}

impl RateGate {
    pub fn ready(&self, now: f64, min_ms: f64) -> bool {
        self.last_ms.is_none_or(|t| now - t >= min_ms)
    }

    pub fn mark(&mut self, now: f64) {
        self.last_ms = Some(now);
    }

    pub fn take(&mut self, now: f64, min_ms: f64) -> bool {
        if self.ready(now, min_ms) {
            self.last_ms = Some(now);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_budget_and_pool_ceiling_protect_streaming() {
        let mut b = ModelBudget::default();
        assert!(b.begin(0x1111));
        assert!(b.begin(0x2222));
        assert!(!b.begin(0x3333));
        b.finish(0x1111);
        assert!(b.begin(0x3333));
        assert!(pool_allows_spawn(Some((79, 100))));
        assert!(!pool_allows_spawn(Some((80, 100))));
        assert_eq!(pool_pct_byte(None), coop_ipc::POOL_PCT_UNKNOWN);
        assert_eq!(pool_pct_byte(Some((42, 100))), 42);
    }
}
