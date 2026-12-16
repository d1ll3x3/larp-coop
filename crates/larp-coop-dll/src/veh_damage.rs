//! Pure deterministic vehicle mechanical & visual damage synchronization ledger
//! (zero `unsafe`, unit-tested on both Linux and Windows).
//!
//! Tracks engine/body/petrol/entity health (driving the HUD health wheel and smoke/fire),
//! 8 tyres, 8 windows, 8 doors, dirt level, and full-repair epochs for both shared
//! player vehicles (`is_pop == false`) and OneSync world vehicles (`is_pop == true`).

use std::collections::HashMap;

use coop_proto::VehicleDamageState;

use crate::native::Entity;

/// Minimum interval (ms) between owner-side damage polls per vehicle (4 Hz).
pub const DAMAGE_POLL_MS: f64 = 250.0;
/// Minimum interval (ms) between proxy re-apply checks when already matching (1.5 s).
pub const DAMAGE_VERIFY_MS: f64 = 1_500.0;
/// Maximum owner captures processed per script tick.
pub const MAX_CAPTURES_PER_TICK: usize = 3;
/// Maximum proxy applies processed per script tick.
pub const MAX_APPLIES_PER_TICK: usize = 3;
/// Health change threshold before sending an incremental damage update (avoids float jitter).
pub const HP_DELTA_THRESHOLD: i16 = 15;
/// Dirt change threshold (in tenths of a unit, `0..=150`).
pub const DIRT_DELTA_THRESHOLD: u8 = 5;

/// Quantizes raw normalized engine/body/petrol health floats (`0.0..=1.0` in build 1.0.2.1,
/// verified against `DAT_145fc6ed8 = 1.0`) into wire milli-units (`i16`, `0..=1000`).
pub fn quantize_signed_hp(raw: f32) -> i16 {
    if !raw.is_finite() {
        return 1000;
    }
    (raw * 1000.0).round().clamp(-4000.0, 1000.0) as i16
}

/// Converts wire milli-units (`i16`, `0..=1000`) back into build 1.0.2.1 normalized
/// engine/body/petrol health floats (`0.0..=1.0`).
pub fn dequantize_signed_hp(q: i16) -> f32 {
    (f32::from(q) / 1000.0).clamp(-4.0, 1.0)
}

/// Quantizes raw entity health into wire `u16`.
pub fn quantize_entity_hp(raw: i32) -> u16 {
    raw.clamp(0, 10_000) as u16
}

/// Quantizes raw dirt level (`0.0..=15.0`) into tenths (`0..=150`).
pub fn quantize_dirt(raw: f32) -> u8 {
    if !raw.is_finite() {
        return 0;
    }
    (raw.clamp(0.0, 15.0) * 10.0).round() as u8
}

/// Returns `true` when `next` indicates a full vehicle repair compared to `prev`
/// (e.g., `SET_VEHICLE_FIXED` restored broken parts or jumped health cleanly back near max).
pub fn detected_full_repair(prev: VehicleDamageState, next: VehicleDamageState) -> bool {
    let parts_healed = (prev.window_broken_mask & !next.window_broken_mask) != 0
        || (prev.door_broken_mask & !next.door_broken_mask) != 0;
    let big_hp_jump = (next.body_hp - prev.body_hp >= 200 && next.body_hp >= 950)
        || (next.engine_hp - prev.engine_hp >= 200 && next.engine_hp >= 950);
    parts_healed || big_hp_jump
}

/// Returns `true` when `next` differs meaningfully from `prev` and should be transmitted.
pub fn damage_changed(prev: VehicleDamageState, next: VehicleDamageState) -> bool {
    if prev.fixed_epoch != next.fixed_epoch
        || prev.tyre_burst_mask != next.tyre_burst_mask
        || prev.window_broken_mask != next.window_broken_mask
        || prev.door_broken_mask != next.door_broken_mask
    {
        return true;
    }
    if prev.dirt_tenths.abs_diff(next.dirt_tenths) >= DIRT_DELTA_THRESHOLD {
        return true;
    }
    let crossed_critical = |a: i16, b: i16| (a <= 0) != (b <= 0) || (a <= 300) != (b <= 300);
    (prev.engine_hp - next.engine_hp).abs() >= HP_DELTA_THRESHOLD
        || (prev.body_hp - next.body_hp).abs() >= HP_DELTA_THRESHOLD
        || (prev.petrol_hp - next.petrol_hp).abs() >= HP_DELTA_THRESHOLD
        || prev.entity_hp.abs_diff(next.entity_hp) >= HP_DELTA_THRESHOLD as u16
        || crossed_critical(prev.engine_hp, next.engine_hp)
        || crossed_critical(prev.body_hp, next.body_hp)
}

/// Exact native operations needed to bring a proxy vehicle from `cur` to `target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VehDamagePlan {
    /// Call `SET_VEHICLE_FIXED` first (repair epoch incremented or broken door/window cleared).
    pub call_fixed_first: bool,
    pub set_engine_hp: Option<i16>,
    pub set_body_hp: Option<i16>,
    pub set_petrol_hp: Option<i16>,
    pub set_entity_hp: Option<u16>,
    /// Wheel bits `0..=7` to burst (`SET_VEHICLE_TYRE_BURST`).
    pub burst_tyres: u8,
    /// Wheel bits `0..=7` to repair (`SET_VEHICLE_TYRE_FIXED`).
    pub fix_tyres: u8,
    /// Window bits `0..=7` to smash (`SMASH_VEHICLE_WINDOW`).
    pub smash_windows: u8,
    /// Door bits `0..=7` to break (`SET_VEHICLE_DOOR_BROKEN`).
    pub break_doors: u8,
    pub set_dirt_tenths: Option<u8>,
    /// Trigger `EXPLODE_VEHICLE` once when a vehicle transitions into completely destroyed state.
    pub explode_vehicle: bool,
}

impl VehDamagePlan {
    pub fn is_empty(&self) -> bool {
        !self.call_fixed_first
            && self.set_engine_hp.is_none()
            && self.set_body_hp.is_none()
            && self.set_petrol_hp.is_none()
            && self.set_entity_hp.is_none()
            && self.burst_tyres == 0
            && self.fix_tyres == 0
            && self.smash_windows == 0
            && self.break_doors == 0
            && self.set_dirt_tenths.is_none()
            && !self.explode_vehicle
    }
}

fn is_destroyed(st: VehicleDamageState) -> bool {
    st.entity_hp == 0 && (st.engine_hp <= 0 || st.petrol_hp <= 0)
}

/// Computes the minimal native calls to converge a proxy vehicle from `prev` (if previously
/// applied on this exact entity handle) to `target`.
pub fn plan_damage_apply(prev: Option<VehicleDamageState>, target: VehicleDamageState) -> VehDamagePlan {
    let mut plan = VehDamagePlan::default();
    let call_fixed = prev.is_some_and(|p| {
        target.fixed_epoch != p.fixed_epoch
            || (p.window_broken_mask & !target.window_broken_mask) != 0
            || (p.door_broken_mask & !target.door_broken_mask) != 0
    });
    let base = if call_fixed {
        plan.call_fixed_first = true;
        VehicleDamageState { fixed_epoch: target.fixed_epoch, ..VehicleDamageState::default() }
    } else {
        prev.unwrap_or(VehicleDamageState { fixed_epoch: target.fixed_epoch, ..VehicleDamageState::default() })
    };

    if base.engine_hp != target.engine_hp || (call_fixed && target.engine_hp < 1000) {
        plan.set_engine_hp = Some(target.engine_hp);
    }
    if base.body_hp != target.body_hp || (call_fixed && target.body_hp < 1000) {
        plan.set_body_hp = Some(target.body_hp);
    }
    if base.petrol_hp != target.petrol_hp || (call_fixed && target.petrol_hp < 1000) {
        plan.set_petrol_hp = Some(target.petrol_hp);
    }
    if base.entity_hp != target.entity_hp || (call_fixed && target.entity_hp < 1000) {
        plan.set_entity_hp = Some(target.entity_hp);
    }
    plan.burst_tyres = target.tyre_burst_mask & !base.tyre_burst_mask;
    plan.fix_tyres = if call_fixed { 0 } else { base.tyre_burst_mask & !target.tyre_burst_mask };
    plan.smash_windows = target.window_broken_mask & !base.window_broken_mask;
    plan.break_doors = target.door_broken_mask & !base.door_broken_mask;
    if base.dirt_tenths.abs_diff(target.dirt_tenths) >= DIRT_DELTA_THRESHOLD
        || (call_fixed && target.dirt_tenths > 0)
    {
        plan.set_dirt_tenths = Some(target.dirt_tenths);
    }
    if is_destroyed(target) && !is_destroyed(base) {
        plan.explode_vehicle = true;
    }
    plan
}

type Key = (bool, u32);

#[derive(Debug, Clone, Copy)]
struct OwnedTrack {
    entity: Entity,
    last_sent: VehicleDamageState,
    last_poll_ms: f64,
    sent_once: bool,
    /// Non-existent window bits for this vehicle model (e.g. boats/bikes report `0xff` and
    /// 2-door coupes report `0x3c` when pristine because `IS_VEHICLE_WINDOW_INTACT` returns
    /// `false` for absent windows). Masked out of every subsequent poll.
    baseline_missing_windows: u8,
}

#[derive(Debug, Clone, Copy)]
struct RemoteTrack {
    // Reliable damage can precede the interpolated spawn or a streamed model.
    absent_since: Option<f64>,
    target: VehicleDamageState,
    applied_entity: Option<Entity>,
    applied_state: Option<VehicleDamageState>,
    last_apply_ms: f64,
    /// Non-existent window bits captured on first pristine proxy observation for `applied_entity`.
    baseline_missing_windows: Option<u8>,
}

/// Returns `true` when every mechanical/structural field other than `window_broken_mask`
/// and `dirt_tenths` is intact (also tolerating `petrol_hp == 0` on bikes/EVs without a fuel tank).
fn structurally_pristine(st: VehicleDamageState) -> bool {
    st.engine_hp >= 980
        && st.body_hp >= 980
        && (st.petrol_hp >= 980 || st.petrol_hp == 0)
        && st.entity_hp >= 980
        && st.tyre_burst_mask == 0
        && st.door_broken_mask == 0
}

/// Returns `true` when an ambient OneSync vehicle (`is_pop == true`) has actual damage
/// worth broadcasting reliably (ambient dirt alone on pristine traffic must not spam packets).
fn is_ambient_damaged(st: VehicleDamageState) -> bool {
    !structurally_pristine(st) || st.window_broken_mask != 0
}

/// Per-session ledger coordinating owner damage captures and proxy damage applies.
#[derive(Debug, Default)]
pub struct VehDamageLedger {
    owned: HashMap<Key, OwnedTrack>,
    remote: HashMap<Key, RemoteTrack>,
}

impl VehDamageLedger {
    pub fn clear(&mut self) {
        self.owned.clear();
        self.remote.clear();
    }

    pub fn forget(&mut self, is_pop: bool, net_id: u32) {
        self.owned.remove(&(is_pop, net_id));
        self.remote.remove(&(is_pop, net_id));
    }

    pub fn should_poll_owner(&self, is_pop: bool, net_id: u32, entity: Entity, now_ms: f64) -> bool {
        match self.owned.get(&(is_pop, net_id)) {
            None => true,
            Some(t) => t.entity != entity || now_ms - t.last_poll_ms >= DAMAGE_POLL_MS,
        }
    }

    /// Records a newly read owner vehicle damage state; returns `Some(state)` when it should
    /// be sent reliably over IPC/network.
    pub fn observe_owner(
        &mut self,
        is_pop: bool,
        net_id: u32,
        entity: Entity,
        mut sampled: VehicleDamageState,
        now_ms: f64,
    ) -> Option<VehicleDamageState> {
        let key = (is_pop, net_id);
        match self.owned.get_mut(&key) {
            Some(tr) if tr.entity == entity => {
                tr.last_poll_ms = now_ms;
                sampled.window_broken_mask &= !tr.baseline_missing_windows;
                sampled.fixed_epoch = tr.last_sent.fixed_epoch;
                if tr.sent_once && detected_full_repair(tr.last_sent, sampled) {
                    sampled.fixed_epoch = tr.last_sent.fixed_epoch.wrapping_add(1);
                }
                let is_pristine = if is_pop {
                    !is_ambient_damaged(sampled)
                } else {
                    sampled == VehicleDamageState { fixed_epoch: sampled.fixed_epoch, ..VehicleDamageState::default() }
                };
                let changed = if is_pop {
                    let prev_no_dirt = VehicleDamageState { dirt_tenths: sampled.dirt_tenths, ..tr.last_sent };
                    damage_changed(prev_no_dirt, sampled)
                } else {
                    damage_changed(tr.last_sent, sampled)
                };
                if (!tr.sent_once && !is_pristine) || (tr.sent_once && changed) {
                    tr.last_sent = sampled;
                    tr.sent_once = true;
                    Some(sampled)
                } else {
                    None
                }
            }
            _ => {
                // Capture model-absent windows (boats/bikes/2-door coupes) on first pristine observation
                // so pristine vehicles never spam false `VehicleDamage` packets on spawn.
                let baseline_missing_windows = if structurally_pristine(sampled) { sampled.window_broken_mask } else { 0 };
                sampled.window_broken_mask &= !baseline_missing_windows;
                let is_pristine = if is_pop {
                    !is_ambient_damaged(sampled)
                } else {
                    sampled == VehicleDamageState::default()
                };
                self.owned.insert(
                    key,
                    OwnedTrack {
                        entity,
                        last_sent: sampled,
                        last_poll_ms: now_ms,
                        sent_once: !is_pristine,
                        baseline_missing_windows,
                    },
                );
                (!is_pristine).then_some(sampled)
            }
        }
    }

    /// Ingests an authoritative damage snapshot received from a remote owner.
    pub fn receive_remote(&mut self, is_pop: bool, net_id: u32, damage: VehicleDamageState) {
        let key = (is_pop, net_id);
        match self.remote.get_mut(&key) {
            Some(tr) => {
                tr.target = damage;
                tr.absent_since = None;
            }
            None => {
                self.remote.insert(
                    key,
                    RemoteTrack {
                        absent_since: None,
                        target: damage,
                        applied_entity: None,
                        applied_state: None,
                        last_apply_ms: f64::MIN,
                        baseline_missing_windows: None,
                    },
                );
            }
        }
    }

    /// Returns the apply plan if a proxy/mirror entity needs damage synced this tick.
    pub fn next_apply(&self, is_pop: bool, net_id: u32, entity: Entity, now_ms: f64) -> Option<(VehDamagePlan, VehicleDamageState)> {
        let tr = self.remote.get(&(is_pop, net_id))?;
        let same_ent = tr.applied_entity == Some(entity);
        let prev = if same_ent { tr.applied_state } else { None };
        if same_ent && prev == Some(tr.target) && now_ms - tr.last_apply_ms < DAMAGE_VERIFY_MS {
            return None;
        }
        let plan = plan_damage_apply(prev, tr.target);
        if plan.is_empty() { None } else { Some((plan, tr.target)) }
    }

    /// Marks `applied` as committed on `entity`.
    pub fn mark_applied(&mut self, is_pop: bool, net_id: u32, entity: Entity, applied: VehicleDamageState, now_ms: f64) {
        if let Some(tr) = self.remote.get_mut(&(is_pop, net_id)) {
            if tr.applied_entity != Some(entity) {
                tr.baseline_missing_windows = None;
            }
            tr.applied_entity = Some(entity);
            tr.applied_state = Some(applied);
            tr.last_apply_ms = now_ms;
        }
    }

    /// Keep a reliable snapshot while the vehicle is streaming. Explicit despawns,
    /// authority changes and disconnects still purge immediately via forget/clear.
    pub fn retain_streaming(&mut self, pop: bool, owners: &[u32], proxies: &[u32], now: f64) {
        self.owned.retain(|&(p, id), _| p != pop || owners.contains(&id));
        self.remote.retain(|&(p, id), track| {
            if p != pop { return true; }
            if owners.contains(&id) { return false; }
            if proxies.contains(&id) {
                track.absent_since = None;
                return true;
            }
            now - *track.absent_since.get_or_insert(now) < 10_000.0
        });
    }

    /// The engine keeps the same entity across a driver change. Preserve the
    /// repair epoch so an earlier guest report cannot undo a completed repair.
    pub fn change_owner(&mut self, id: u32, local: bool, now: f64) {
        let key = (false, id);
        if local {
            if let Some(remote) = self.remote.remove(&key)
                && let (Some(entity), Some(applied)) = (remote.applied_entity, remote.applied_state)
            {
                self.owned.entry(key).or_insert(OwnedTrack {
                    entity,
                    last_sent: applied,
                    last_poll_ms: now - DAMAGE_POLL_MS,
                    sent_once: true,
                    baseline_missing_windows: remote.baseline_missing_windows.unwrap_or(0),
                });
            }
        } else if let Some(owner) = self.owned.remove(&key) {
            self.remote.insert(key, RemoteTrack {
                absent_since: None,
                target: owner.last_sent,
                applied_entity: Some(owner.entity),
                applied_state: Some(owner.last_sent),
                last_apply_ms: now,
                baseline_missing_windows: Some(owner.baseline_missing_windows),
            });
        }
    }

    /// Drops stale owned and remote entries independently so proxy/mirror targets are
    /// never wiped just because this client is not the owner of those vehicles.
    pub fn retain_sets(&mut self, is_pop: bool, active_owned: &[u32], active_remote: &[u32]) {
        self.owned.retain(|&(p, id), _| p != is_pop || active_owned.contains(&id));
        self.remote.retain(|&(p, id), _| p != is_pop || active_remote.contains(&id));
    }

    /// Drops entries no longer present in active shared or world vehicle sets.
    pub fn retain_active(&mut self, is_pop: bool, active_ids: &[u32]) {
        self.retain_sets(is_pop, active_ids, active_ids);
    }

    /// Detects strictly worse local damage inflicted by a guest onto a shared proxy vehicle
    /// (burst tyres, smashed windows, broken doors, or substantial HP drop) and returns the
    /// merged monotonic state to forward to the server/owner.
    pub fn observe_proxy_damage(
        &mut self,
        net_id: u32,
        entity: Entity,
        mut sampled: VehicleDamageState,
        now_ms: f64,
    ) -> Option<VehicleDamageState> {
        let key = (false, net_id);
        let tr = self.remote.entry(key).or_insert_with(|| RemoteTrack {
            absent_since: None,
            target: VehicleDamageState::default(),
            applied_entity: Some(entity),
            applied_state: Some(VehicleDamageState::default()),
            last_apply_ms: now_ms,
            baseline_missing_windows: None,
        });
        if tr.applied_entity != Some(entity) || now_ms - tr.last_apply_ms < DAMAGE_POLL_MS {
            return None;
        }
        let baseline = match tr.baseline_missing_windows {
            Some(b) => b,
            None => {
                let b = if structurally_pristine(sampled) && tr.target.window_broken_mask == 0 {
                    sampled.window_broken_mask
                } else {
                    0
                };
                tr.baseline_missing_windows = Some(b);
                b
            }
        };
        sampled.window_broken_mask &= !baseline;
        let base = tr.target;
        let worse_masks = (sampled.tyre_burst_mask & !base.tyre_burst_mask) != 0
            || (sampled.window_broken_mask & !base.window_broken_mask) != 0
            || (sampled.door_broken_mask & !base.door_broken_mask) != 0;
        let worse_hp = (base.engine_hp - sampled.engine_hp) >= HP_DELTA_THRESHOLD * 2
            || (base.body_hp - sampled.body_hp) >= HP_DELTA_THRESHOLD * 2
            || base.entity_hp.saturating_sub(sampled.entity_hp) >= (HP_DELTA_THRESHOLD as u16) * 2;
        if !worse_masks && !worse_hp {
            return None;
        }
        let merged = VehicleDamageState {
            engine_hp: base.engine_hp.min(sampled.engine_hp),
            body_hp: base.body_hp.min(sampled.body_hp),
            petrol_hp: base.petrol_hp.min(sampled.petrol_hp),
            entity_hp: base.entity_hp.min(sampled.entity_hp),
            tyre_burst_mask: base.tyre_burst_mask | sampled.tyre_burst_mask,
            window_broken_mask: base.window_broken_mask | sampled.window_broken_mask,
            door_broken_mask: base.door_broken_mask | sampled.door_broken_mask,
            dirt_tenths: base.dirt_tenths.max(sampled.dirt_tenths),
            fixed_epoch: base.fixed_epoch,
        };
        tr.target = merged;
        tr.applied_state = Some(merged);
        tr.last_apply_ms = now_ms;
        Some(merged)
    }

    /// Applies an incoming monotonic guest damage update onto an owned shared vehicle's
    /// local baseline and returns the native apply plan so the owner sees the guest's hits.
    pub fn apply_guest_damage_on_owner(
        &mut self,
        net_id: u32,
        entity: Entity,
        incoming: VehicleDamageState,
        now_ms: f64,
    ) -> Option<VehDamagePlan> {
        let key = (false, net_id);
        let tr = self.owned.get_mut(&key)?;
        if tr.entity != entity || incoming.fixed_epoch != tr.last_sent.fixed_epoch {
            return None;
        }
        let prev = tr.last_sent;
        let merged = VehicleDamageState {
            engine_hp: prev.engine_hp.min(incoming.engine_hp),
            body_hp: prev.body_hp.min(incoming.body_hp),
            petrol_hp: prev.petrol_hp.min(incoming.petrol_hp),
            entity_hp: prev.entity_hp.min(incoming.entity_hp),
            tyre_burst_mask: prev.tyre_burst_mask | incoming.tyre_burst_mask,
            window_broken_mask: prev.window_broken_mask | incoming.window_broken_mask,
            door_broken_mask: prev.door_broken_mask | incoming.door_broken_mask,
            dirt_tenths: prev.dirt_tenths.max(incoming.dirt_tenths),
            fixed_epoch: prev.fixed_epoch,
        };
        if merged == prev {
            return None;
        }
        tr.last_sent = merged;
        tr.sent_once = true;
        tr.last_poll_ms = now_ms;
        let plan = plan_damage_apply(Some(prev), merged);
        if plan.is_empty() { None } else { Some(plan) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_damage_survives_loading_but_not_despawn_or_session_change() {
        let mut ledger = VehDamageLedger::default();
        for pop in [true, false] {
            let hit = VehicleDamageState { tyre_burst_mask: 2, ..Default::default() };
            ledger.receive_remote(pop, 9, hit);
            ledger.retain_streaming(pop, &[], &[], 50.);
            ledger.retain_streaming(pop, &[], &[], 800.);
            ledger.retain_streaming(pop, &[], &[9], 900.);
            assert_eq!(ledger.next_apply(pop, 9, [8,0], 900.).unwrap().0.burst_tyres, 2);
            ledger.forget(pop, 9);
            assert!(ledger.next_apply(pop, 9, [8,0], 950.).is_none());
            ledger.receive_remote(pop, 9, hit);
            ledger.retain_streaming(pop, &[], &[], 1000.);
            ledger.retain_streaming(pop, &[], &[], 11000.);
            assert!(ledger.next_apply(pop, 9, [8,0], 11001.).is_none());
            ledger.receive_remote(pop, 9, hit);
            ledger.clear();
            assert!(ledger.next_apply(pop, 9, [8,0], 11002.).is_none());
        }
    }

    #[test]
    fn driver_change_keeps_repair_epoch_and_rejects_late_guest_damage() {
        let mut ledger = VehDamageLedger::default();
        let car = [1,0];
        let hit = VehicleDamageState { door_broken_mask: 1, ..Default::default() };
        ledger.observe_owner(false, 4, car, hit, 0.);
        let repaired = ledger.observe_owner(false, 4, car, Default::default(), 300.).unwrap();
        ledger.change_owner(4, false, 350.);
        ledger.change_owner(4, true, 600.);
        ledger.change_owner(4, true, 610.);
        assert!(ledger.apply_guest_damage_on_owner(4, car, hit, 620.).is_none());
        let next = ledger.observe_owner(false, 4, car, hit, 900.).unwrap();
        assert_eq!(next.fixed_epoch, repaired.fixed_epoch);
        assert_eq!(next.fixed_epoch, 1);
    }

    #[test]
    fn pristine_vehicles_leave_capture_budget_for_following_traffic() {
        let mut ledger = VehDamageLedger::default();
        for frame in 0..4 {
            let now = f64::from(frame) * 50.0;
            let mut captures = 0;
            for id in 1..=12 {
                let entity = [u64::from(id), 0];
                if ledger.should_poll_owner(id > 3, id, entity, now) {
                    assert_eq!(ledger.observe_owner(id > 3, id, entity, VehicleDamageState::default(), now), None);
                    captures += 1;
                    if captures == MAX_CAPTURES_PER_TICK { break; }
                }
            }
        }
        assert_eq!(ledger.owned.len(), 12);
        assert!(ledger.should_poll_owner(false, 1, [1, 0], DAMAGE_POLL_MS));
        assert!(ledger.should_poll_owner(false, 1, [99, 0], 10.0));
    }

    #[test]
    fn owner_skips_pristine_emits_damage_and_detects_repair_epoch() {
        let mut ledger = VehDamageLedger::default();
        let ent = [0x1234, 0];
        // Pristine vehicle sends zero unnecessary packets.
        assert_eq!(ledger.observe_owner(false, 1, ent, VehicleDamageState::default(), 100.0), None);

        // Collision dents body, bursts 2 tyres, smashes windshield.
        let hit = VehicleDamageState {
            engine_hp: 620,
            body_hp: 450,
            petrol_hp: 900,
            entity_hp: 700,
            tyre_burst_mask: 0b0000_0011,
            window_broken_mask: 0b0100_0000,
            door_broken_mask: 0b0000_0001,
            dirt_tenths: 30,
            fixed_epoch: 0,
        };
        let sent = ledger.observe_owner(false, 1, ent, hit, 400.0).expect("damage emitted");
        assert_eq!(sent, hit);

        // Tiny 5 HP noise does not re-emit.
        let tiny = VehicleDamageState { engine_hp: 615, ..hit };
        assert_eq!(ledger.observe_owner(false, 1, ent, tiny, 700.0), None);

        // Full repair bumps fixed_epoch cleanly.
        let repaired = ledger
            .observe_owner(false, 1, ent, VehicleDamageState::default(), 1_000.0)
            .expect("repair emitted");
        assert_eq!(repaired.fixed_epoch, 1);
        assert_eq!(repaired.body_hp, 1000);
        assert_eq!(repaired.door_broken_mask, 0);
    }

    #[test]
    fn proxy_applies_incremental_damage_and_full_repair_on_epoch_bump() {
        let mut ledger = VehDamageLedger::default();
        let ent = [0x5678, 0];
        let dmg = VehicleDamageState {
            engine_hp: 500,
            body_hp: 400,
            petrol_hp: 800,
            entity_hp: 600,
            tyre_burst_mask: 0b0000_0101,
            window_broken_mask: 0b0000_0011,
            door_broken_mask: 0b0000_0010,
            dirt_tenths: 60,
            fixed_epoch: 0,
        };
        ledger.receive_remote(false, 2, dmg);
        let (plan, target) = ledger.next_apply(false, 2, ent, 100.0).expect("initial apply");
        assert!(!plan.call_fixed_first);
        assert_eq!(plan.set_engine_hp, Some(500));
        assert_eq!(plan.set_body_hp, Some(400));
        assert_eq!(plan.burst_tyres, 0b0000_0101);
        assert_eq!(plan.smash_windows, 0b0000_0011);
        assert_eq!(plan.break_doors, 0b0000_0010);
        assert_eq!(plan.set_dirt_tenths, Some(60));
        ledger.mark_applied(false, 2, ent, target, 100.0);

        // Once applied, no redundant work.
        assert!(ledger.next_apply(false, 2, ent, 200.0).is_none());

        // Repair arrives (fixed_epoch = 1) -> triggers SET_VEHICLE_FIXED!
        let fixed = VehicleDamageState { fixed_epoch: 1, ..VehicleDamageState::default() };
        ledger.receive_remote(false, 2, fixed);
        let (plan2, _) = ledger.next_apply(false, 2, ent, 300.0).expect("repair apply");
        assert!(plan2.call_fixed_first);
        assert_eq!(plan2.burst_tyres, 0);
        assert_eq!(plan2.smash_windows, 0);
        assert_eq!(plan2.break_doors, 0);
    }

    #[test]
    fn retain_sets_keeps_proxy_targets_and_guest_damage_merges_monotonically() {
        let mut ledger = VehDamageLedger::default();
        let proxy_ent = [0x9999, 0];
        let owner_ent = [0x8888, 0];

        // Non-owner client has no owned vehicles, only proxy #7: retain_sets must keep remote #7.
        ledger.receive_remote(false, 7, VehicleDamageState::default());
        ledger.retain_sets(false, &[], &[7]);
        let _ = ledger.next_apply(false, 7, proxy_ent, 100.0);
        ledger.mark_applied(false, 7, proxy_ent, VehicleDamageState::default(), 100.0);

        // Guest pops tyre 0 and smashes window 1 on proxy #7 -> emitted to server.
        let guest_hit = VehicleDamageState {
            tyre_burst_mask: 0b0000_0001,
            window_broken_mask: 0b0000_0010,
            ..VehicleDamageState::default()
        };
        let forwarded = ledger.observe_proxy_damage(7, proxy_ent, guest_hit, 400.0).expect("guest hit forwarded");
        assert_eq!(forwarded.tyre_burst_mask, 0b0000_0001);
        assert_eq!(forwarded.window_broken_mask, 0b0000_0010);

        // Owner receives guest damage and produces native apply plan.
        let mut owner_ledger = VehDamageLedger::default();
        let _ = owner_ledger.observe_owner(false, 7, owner_ent, VehicleDamageState::default(), 100.0);
        let plan = owner_ledger.apply_guest_damage_on_owner(7, owner_ent, forwarded, 450.0).expect("owner apply");
        assert_eq!(plan.burst_tyres, 0b0000_0001);
        assert_eq!(plan.smash_windows, 0b0000_0010);

        // Explosion triggers once when vehicle transitions into destroyed state.
        let blown = VehicleDamageState { engine_hp: 0, petrol_hp: 0, entity_hp: 0, ..VehicleDamageState::default() };
        let exp_plan = plan_damage_apply(Some(VehicleDamageState::default()), blown);
        assert!(exp_plan.explode_vehicle);
        let exp_again = plan_damage_apply(Some(blown), blown);
        assert!(!exp_again.explode_vehicle);

        // Build 1.0.2.1 normalized 0.0..=1.0 <-> 0..=1000 milli-unit roundtrip.
        assert_eq!(quantize_signed_hp(1.0), 1000);
        assert_eq!(quantize_signed_hp(0.35), 350);
        assert_eq!(quantize_signed_hp(0.0), 0);
        assert!((dequantize_signed_hp(1000) - 1.0).abs() < 1e-5);
        assert!((dequantize_signed_hp(350) - 0.35).abs() < 1e-5);
    }

    #[test]
    fn pristine_boats_and_coupes_mask_absent_windows_without_spam() {
        let mut ledger = VehDamageLedger::default();
        let boat = [0x1111, 0];
        let coupe = [0x2222, 0];

        // Boat has no windows at all (`IsVehicleWindowIntact` returns false for 0..8 -> 0xff)
        // and ambient traffic may have dirt or petrol_hp=0 without any actual damage.
        let boat_pristine = VehicleDamageState {
            petrol_hp: 0,
            window_broken_mask: 0xff,
            dirt_tenths: 35,
            ..VehicleDamageState::default()
        };
        assert_eq!(ledger.observe_owner(true, 10, boat, boat_pristine, 100.0), None);
        let boat_dustier = VehicleDamageState { dirt_tenths: 55, ..boat_pristine };
        assert_eq!(ledger.observe_owner(true, 10, boat, boat_dustier, 400.0), None);

        // 2-door coupe lacks rear/extra windows (0x3c).
        let coupe_pristine = VehicleDamageState { window_broken_mask: 0x3c, ..VehicleDamageState::default() };
        assert_eq!(ledger.observe_owner(true, 11, coupe, coupe_pristine, 100.0), None);
        assert_eq!(ledger.observe_owner(true, 11, coupe, coupe_pristine, 400.0), None);

        // Smashing an actually-present front window (bit 0) emits ONLY bit 0 (not 0x3c).
        let coupe_smashed = VehicleDamageState { window_broken_mask: 0x3d, ..VehicleDamageState::default() };
        let sent = ledger.observe_owner(true, 11, coupe, coupe_smashed, 700.0).expect("real window smash emitted");
        assert_eq!(sent.window_broken_mask, 0x01);

        // Proxy observation on a pristine 2-door coupe also ignores absent windows (0x3c),
        // then forwards a real window smash (bit 0) cleanly.
        let proxy = [0x3333, 0];
        ledger.receive_remote(false, 12, VehicleDamageState::default());
        ledger.mark_applied(false, 12, proxy, VehicleDamageState::default(), 100.0);
        assert_eq!(ledger.observe_proxy_damage(12, proxy, coupe_pristine, 400.0), None);
        let fwd = ledger.observe_proxy_damage(12, proxy, coupe_smashed, 700.0).expect("proxy smash forwarded");
        assert_eq!(fwd.window_broken_mask, 0x01);
    }
}
