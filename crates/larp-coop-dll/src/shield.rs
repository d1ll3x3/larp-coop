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
/// Free slots kept open in `CScriptEntityExtension` (`DAT_147bc4fd8`) before allowing
/// new mirrored-population mission markings or ped creations.
pub const SCRIPT_EXT_RESERVE_MIRROR: u32 = 48;
/// Last-resort free slots kept open in `CScriptEntityExtension` for central native guards
/// (`SetEntityAsMissionEntity` and `make_person` / `AddToWorld`), preventing `int3` at `+0xcb5a5b`.
pub const SCRIPT_EXT_RESERVE_CRITICAL: u32 = 8;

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

/// Whether `CScriptEntityExtension` (`DAT_147bc4fd8`) has at least `reserve + 1` free slots
/// and a non-empty free-list head (`free_ok`), so a new script-entity allocation cannot trip
/// `int3` at `+0xcb5a5b`.
pub fn script_ext_allows_alloc(usage: Option<(u32, u32, bool)>, reserve: u32) -> bool {
    match usage {
        None => true,
        Some((used, capacity, free_ok)) => free_ok && capacity > reserve && used < capacity - reserve,
    }
}

/// Central gate for `SET_ENTITY_AS_MISSION_ENTITY`:
/// - Always fails closed when the free list is empty (`!free_ok`), preventing `int3` at `+0xcb5a5b`.
/// - Allows new ambient-to-mission promotions while at least `SCRIPT_EXT_RESERVE_CRITICAL + 1`
///   slots remain free.
/// - Inside the final critical reserve, allows only entities already marked `POP_TYPE_MISSION`
///   (net-zero ownership handoff inside `release_mission_entity` right before freeing).
pub fn can_mark_mission_entity(usage: Option<(u32, u32, bool)>, already_mission: bool) -> bool {
    match usage {
        None => true,
        Some((used, capacity, free_ok)) => {
            if !free_ok {
                return false;
            }
            if capacity > SCRIPT_EXT_RESERVE_CRITICAL && used < capacity - SCRIPT_EXT_RESERVE_CRITICAL {
                return true;
            }
            already_mission
        }
    }
}

/// Pure gate for `IS_PED_GETTING_INTO_A_VEHICLE` and `GET_VEHICLE_PED_IS_ENTERING`:
/// both call `FUN_142146630`, which dereferences `[PedFromNumber(entity_num) + 0x650]` without
/// checking whether the extensible holder pointer is null (`+0x2146676`).
pub fn can_query_ped_vehicle_entry(has_live_ped: bool, has_ped_holder: bool, has_task_tree: bool, being_destroyed: bool) -> bool {
    has_live_ped && has_ped_holder && has_task_tree && !being_destroyed
}

/// Read-only component health state inspected before calling `SET_ENTITY_HEALTH` on a ped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PedHealthGuardState {
    pub has_live_ped: bool,
    pub has_destroy_comp: bool,
    pub being_destroyed: bool,
    pub pending_destroy: bool,
    pub has_ped_holder: bool,
    pub has_health_comp: bool,
    pub health_inner_valid: bool,
}

/// Pure gate for `SET_ENTITY_HEALTH` on a ped:
/// - Always fails closed if the ped record, destroy component, or extensible holder is absent,
///   or if the ped is being destroyed / pending destroy (`FUN_144ef4040` / `FUN_144ef3fe0`),
///   which causes `FUN_14052a0c0(..., 0x15, ...)` to return early and `FUN_141a448f0` to
///   null-dereference `[0 + 0x20]` at `+0x1a44954`.
/// - When `PedHealthComp` (`0x15`) is already attached, verifies its inner `+0x20` pointer is
///   readable before invoking `FUN_141a448f0` / `FUN_14191d9b0`.
/// - When `require_existing_comp` is `true` (routine untouched mirror sync and dormant recycle),
///   never forces component `0x15` attachment onto peds that do not already own one.
pub fn can_set_ped_health(st: PedHealthGuardState, require_existing_comp: bool) -> bool {
    if !st.has_live_ped || !st.has_destroy_comp || st.being_destroyed || st.pending_destroy || !st.has_ped_holder {
        return false;
    }
    if st.has_health_comp {
        st.health_inner_valid
    } else {
        !require_existing_comp
    }
}

/// Pure central gate for `CHANGE_PLAYER_PED`:
/// Build `1.0.2.1` `CHANGE_PLAYER_PED` -> `FUN_142db3760` calls `FUN_144fa1860(entity_num)`
/// (ECS Ped control component slot `0x25`) with no null check and passes it directly into
/// `FUN_145cd8710` -> `FUN_1456fac50`, which writes `30.0f` to `[rcx + 0x15ac]` (`0xc0000005`
/// access violation when null). Script-spawned non-protagonist NPCs also lack player combat/melee
/// bindings and `PlayerCharacterComponent` (breaking punches and Phone).
/// Fails closed unless the target is a live, non-deleting story protagonist ped owning ECS slot `0x25`.
pub fn can_change_player_ped(
    has_live_ped: bool,
    is_story_protagonist: bool,
    ped_deleting: bool,
    has_control_comp: bool,
) -> bool {
    has_live_ped && is_story_protagonist && !ped_deleting && has_control_comp
}

/// Pure post-release validation gate for `release_mission_entity(id)` followed by `destroy(rec)`:
/// returns `Some(rec)` only if the entity still exists after releasing mission ownership,
/// resolves to the exact same live pool record pointer (`after_rec == before_rec`), and has not
/// already entered engine deletion (`!after_being_destroyed`). Prevents stale-pointer or
/// double-destroy bugs if releasing mission ownership synchronously drops or recycles the record.
pub fn can_destroy_after_release(
    before_rec: Option<usize>,
    after_exists: bool,
    after_rec: Option<usize>,
    after_being_destroyed: bool,
) -> Option<usize> {
    let before = before_rec.filter(|&p| p >= 0x1_0000)?;
    if !after_exists || after_being_destroyed {
        return None;
    }
    (after_rec == Some(before)).then_some(before)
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

    #[test]
    fn script_ext_pool_guards_prevent_exhaustion_breakpoint() {
        assert!(script_ext_allows_alloc(None, SCRIPT_EXT_RESERVE_MIRROR));
        assert!(script_ext_allows_alloc(Some((551, 600, true)), SCRIPT_EXT_RESERVE_MIRROR));
        assert!(!script_ext_allows_alloc(Some((552, 600, true)), SCRIPT_EXT_RESERVE_MIRROR));
        assert!(!script_ext_allows_alloc(Some((100, 600, false)), SCRIPT_EXT_RESERVE_MIRROR));
        assert!(!script_ext_allows_alloc(Some((0, 32, true)), SCRIPT_EXT_RESERVE_MIRROR));

        // Central mission-entity guard blocks ambient promotion inside critical reserve,
        // still permits net-zero mission ownership handoff while free_ok, and always blocks when empty.
        assert!(can_mark_mission_entity(Some((591, 600, true)), false));
        assert!(!can_mark_mission_entity(Some((592, 600, true)), false));
        assert!(can_mark_mission_entity(Some((592, 600, true)), true));
        assert!(!can_mark_mission_entity(Some((599, 600, false)), true));
        assert!(!can_mark_mission_entity(Some((600, 600, false)), false));
    }

    #[test]
    fn ped_vehicle_entry_query_guard_fails_closed_on_missing_holder() {
        assert!(can_query_ped_vehicle_entry(true, true, true, false));
        assert!(!can_query_ped_vehicle_entry(false, true, true, false));
        // Exact +0x2146676 crash condition: live ped whose PedFromNumber returns null.
        assert!(!can_query_ped_vehicle_entry(true, false, false, false));
        assert!(!can_query_ped_vehicle_entry(true, true, false, false));
        assert!(!can_query_ped_vehicle_entry(true, true, true, true));
    }

    #[test]
    fn ped_health_guard_blocks_dying_and_unattached_mirror_peds() {
        let healthy_with_comp = PedHealthGuardState {
            has_live_ped: true,
            has_destroy_comp: true,
            being_destroyed: false,
            pending_destroy: false,
            has_ped_holder: true,
            has_health_comp: true,
            health_inner_valid: true,
        };
        assert!(can_set_ped_health(healthy_with_comp, true));
        assert!(can_set_ped_health(healthy_with_comp, false));

        // Untouched ambient ped (no component 0x15 yet): blocked for routine mirror sync,
        // allowed for explicit damage/death only while healthy & not being destroyed.
        let untouched = PedHealthGuardState { has_health_comp: false, health_inner_valid: false, ..healthy_with_comp };
        assert!(!can_set_ped_health(untouched, true));
        assert!(can_set_ped_health(untouched, false));

        // Exact +0x1a44954 crash conditions: dying/pending-destroy ped or broken inner +0x20 pointer.
        assert!(!can_set_ped_health(PedHealthGuardState { being_destroyed: true, ..untouched }, false));
        assert!(!can_set_ped_health(PedHealthGuardState { pending_destroy: true, ..untouched }, false));
        assert!(!can_set_ped_health(PedHealthGuardState { has_destroy_comp: false, ..healthy_with_comp }, false));
        assert!(!can_set_ped_health(PedHealthGuardState { has_ped_holder: false, ..untouched }, false));
        assert!(!can_set_ped_health(PedHealthGuardState { health_inner_valid: false, ..healthy_with_comp }, false));
        assert!(!can_set_ped_health(PedHealthGuardState::default(), false));
    }

    #[test]
    fn post_release_destroy_gate_rejects_stale_recycled_or_deleting_records() {
        let rec = 0x0000_7ff0_1234_0000usize;
        let other = 0x0000_7ff0_1234_06a0usize;
        assert_eq!(can_destroy_after_release(Some(rec), true, Some(rec), false), Some(rec));
        // Vanished during release_mission_entity.
        assert_eq!(can_destroy_after_release(Some(rec), false, Some(rec), false), None);
        assert_eq!(can_destroy_after_release(Some(rec), true, None, false), None);
        // Handle recycled to a different pool slot.
        assert_eq!(can_destroy_after_release(Some(rec), true, Some(other), false), None);
        // Already marked deleting / pending destroy.
        assert_eq!(can_destroy_after_release(Some(rec), true, Some(rec), true), None);
        // Null / invalid pointer.
        assert_eq!(can_destroy_after_release(None, true, Some(rec), false), None);
        assert_eq!(can_destroy_after_release(Some(0x100), true, Some(0x100), false), None);
    }

    #[test]
    fn change_player_ped_guard_fails_closed_on_non_protagonist_or_missing_control_comp() {
        assert!(can_change_player_ped(true, true, false, true));
        // Missing live ped or deleting ped.
        assert!(!can_change_player_ped(false, true, false, true));
        assert!(!can_change_player_ped(true, true, true, true));
        // Exact +0x56fac50 crash condition: missing ECS PedControlComp (slot 0x25).
        assert!(!can_change_player_ped(true, true, false, false));
        // Non-protagonist NPC blocked even if a ped record exists (preserves Phone/Melee).
        assert!(!can_change_player_ped(true, false, false, true));
        assert!(!can_change_player_ped(true, false, false, false));
    }
}
