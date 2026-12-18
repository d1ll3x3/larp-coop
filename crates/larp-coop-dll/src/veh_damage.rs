//! Pure deterministic vehicle mechanical & visual damage synchronization ledger
//! (zero `unsafe`, unit-tested on both Linux and Windows).
//!
//! Tracks engine/body/petrol/entity health (driving the HUD health wheel and smoke/fire),
//! 8 tyres, 8 windows, 8 doors, dirt level, and full-repair epochs for both shared
//! player vehicles (`is_pop == false`) and OneSync world vehicles (`is_pop == true`).

use std::collections::{HashMap, HashSet};

use coop_proto::{VehicleDamageState, door_lock};

use crate::native::Entity;

/// Minimum door angle ratio (`0.0..=1.0`) counted as an open door (avoids micro-rattle chatter).
pub const DOOR_OPEN_ANGLE_MIN: f32 = 0.25;
/// Maximum tracked coop-applied remote door locks (bounded above active vehicle pools).
pub const MAX_APPLIED_REMOTE_LOCKS: usize = 512;

/// True when `status` is a non-default locked door state worth replicating on spawn.
pub const fn is_locked_door_state(status: u8) -> bool {
    door_lock::is_safe_replicated(status) && status != door_lock::UNLOCKED
}

/// Normalizes `NONE` (`0`) and `UNLOCKED` (`1`) to `UNLOCKED` (`1`) for change detection
/// so pristine unlocked vehicles never spam packets when transitioning `0 <-> 1`.
pub const fn canonical_lock(status: u8) -> u8 {
    if is_locked_door_state(status) { status } else { door_lock::UNLOCKED }
}

/// Player- and boarding-safe lock apply policy (fail-closed):
/// - Never locks a vehicle while `local_inside` is true (guarantees exit is never blocked); if a
///   remote lock was previously applied, actively unlocks to `UNLOCKED` (`1`).
/// - Never locks a vehicle while `door_busy` (local or remote boarding/exiting within `3 s`).
/// - Never applies non-whitelisted lock values (`4` `LOCKED_PLAYER_INSIDE`, `5`, `11`
///   `INDIVIDUAL_DOORS`, `20`, or out-of-range values).
pub const fn safe_door_lock_for_apply(
    requested: u8,
    prev_applied: u8,
    local_inside: bool,
    door_busy: bool,
) -> Option<u8> {
    if local_inside {
        return if is_locked_door_state(prev_applied) { Some(door_lock::UNLOCKED) } else { None };
    }
    if door_busy {
        return if !is_locked_door_state(requested) && is_locked_door_state(prev_applied) {
            Some(door_lock::UNLOCKED)
        } else {
            None
        };
    }
    if is_locked_door_state(requested) {
        if requested != prev_applied { Some(requested) } else { None }
    } else if (requested == door_lock::UNLOCKED || requested == door_lock::NONE) && is_locked_door_state(prev_applied) {
        Some(door_lock::UNLOCKED)
    } else {
        None
    }
}

/// Pure release/handoff unlock policy (strictly never alters unrelated/native vehicles):
/// - If co-op never applied a remote lock to this vehicle (`!was_coop_locked`), returns `false`
///   so native parked cars, story mission vehicles, and untouched street cars are never altered.
/// - If the local player is seated inside or actively entering (`local_inside_or_entering`),
///   returns `true` to guarantee co-op never traps the player.
/// - If the vehicle is mission-protected (`is_mission_protected`) and the player is outside,
///   returns `false`.
/// - On disconnect or `Mirror -> Solo` release (`is_disconnect_or_solo_release`), returns `true`
///   to clean up our own remote lock; on passive empty ownership handoff, preserves the lock.
pub const fn should_unlock_on_vehicle_release(
    was_coop_locked: bool,
    local_inside_or_entering: bool,
    is_mission_protected: bool,
    is_disconnect_or_solo_release: bool,
) -> bool {
    if !was_coop_locked {
        return false;
    }
    if local_inside_or_entering {
        return true;
    }
    if is_mission_protected {
        return false;
    }
    is_disconnect_or_solo_release
}

/// Minimum interval (ms) between owner-side damage polls per vehicle (4 Hz).
pub const DAMAGE_POLL_MS: f64 = 250.0;
/// Minimum interval (ms) between proxy re-apply checks when already matching (1.5 s).
pub const DAMAGE_VERIFY_MS: f64 = 1_500.0;
/// Settle window (ms) after ownership handoff (`Owner -> Proxy`) during which all
/// guest->owner visual damage forwarding is suppressed so outgoing owners never bounce stale state back.
pub const PROXY_DAMAGE_GRACE_MS: f64 = 2_000.0;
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
        || (prev.door_open_mask & !prev.door_broken_mask) != (next.door_open_mask & !next.door_broken_mask)
        || canonical_lock(prev.door_lock_status) != canonical_lock(next.door_lock_status)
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
    /// Intact door bits `0..=7` to swing open (`SET_VEHICLE_DOOR_OPEN`, guarded by `DoesVehicleHaveDoor`).
    pub open_doors: u8,
    /// Intact door bits `0..=7` to close (`SET_VEHICLE_DOOR_SHUT`, guarded by `DoesVehicleHaveDoor`).
    pub shut_doors: u8,
    /// Safe whole-vehicle door lock state (`SET_VEHICLE_DOORS_LOCKED`, never `4`/`11` and never locking a seated player).
    pub set_door_lock: Option<u8>,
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
            && self.open_doors == 0
            && self.shut_doors == 0
            && self.set_door_lock.is_none()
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
    let base_open = if call_fixed { 0 } else { base.door_open_mask & !base.door_broken_mask };
    let target_open = target.door_open_mask & !target.door_broken_mask;
    plan.open_doors = target_open & !base_open;
    plan.shut_doors = (base_open & !target_open) & !target.door_broken_mask;
    let prev_lock = prev.map_or(door_lock::NONE, |p| p.door_lock_status);
    plan.set_door_lock = safe_door_lock_for_apply(target.door_lock_status, prev_lock, false, false);
    if base.dirt_tenths.abs_diff(target.dirt_tenths) >= DIRT_DELTA_THRESHOLD
        || (call_fixed && target.dirt_tenths > 0)
    {
        plan.set_dirt_tenths = Some(target.dirt_tenths);
    }
    // A wreck first seen on join, proxy recreation or handoff is a state, not a
    // new blast. A synthetic fixed/default baseline cannot prove a live transition.
    // Still apply the replicated HP and visible damage above.
    if is_destroyed(target)
        && prev.is_some_and(|p| p.fixed_epoch == target.fixed_epoch && !is_destroyed(p))
    {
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
    /// Guest-inflicted broken door bits deferred while boarding/exiting (`BoardingDoorHold`).
    deferred_broken_doors: u8,
}

#[derive(Debug, Clone, Copy)]
struct RemoteTrack {
    // Reliable damage can precede the interpolated spawn or a streamed model.
    absent_since: Option<f64>,
    target: VehicleDamageState,
    applied_entity: Option<Entity>,
    applied_state: Option<VehicleDamageState>,
    last_apply_ms: f64,
    /// Timestamp of the last guest->owner proxy damage poll so unchanged shared proxies are
    /// never sampled at 60 FPS.
    last_proxy_poll_ms: f64,
    /// Until this timestamp (ms), all guest->owner proxy visual damage forwarding is suppressed
    /// (set on `Owner -> Proxy` handoff so outgoing owners never bounce stale state back).
    handoff_grace_until_ms: f64,
    /// Non-existent window bits captured on first pristine proxy observation for `applied_entity`.
    baseline_missing_windows: Option<u8>,
    /// Exact entity handle on which `EXPLODE_VEHICLE` was already triggered for the current
    /// repair epoch, guaranteeing one-shot detonation per entity handle.
    exploded_entity: Option<Entity>,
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
/// or non-default open/locked door state worth broadcasting reliably
/// (ambient dirt or ordinary unlocked closed traffic must not spam packets).
fn is_ambient_damaged(st: VehicleDamageState) -> bool {
    !structurally_pristine(st)
        || st.window_broken_mask != 0
        || (st.door_open_mask & !st.door_broken_mask) != 0
        || is_locked_door_state(st.door_lock_status)
}

/// Returns `true` when a shared vehicle (`is_pop == false`) matches pristine unlocked closed defaults.
fn is_shared_pristine(st: VehicleDamageState) -> bool {
    let normalized = VehicleDamageState {
        fixed_epoch: 0,
        door_open_mask: st.door_open_mask & !st.door_broken_mask,
        door_lock_status: if is_locked_door_state(st.door_lock_status) { st.door_lock_status } else { 0 },
        ..st
    };
    normalized == VehicleDamageState::default()
}

/// Hold window (ms) after a ped starts boarding or exiting a vehicle during which
/// door-affecting damage operations (`SetVehicleFixed`, `SetVehicleDoorBroken`) are
/// deferred so doors never slam shut or detach mid-animation.
pub const BOARDING_DOOR_HOLD_MS: f64 = 3_000.0;

/// Tracks vehicles with active or recent ped boarding/exiting animations so door
/// mutations wait cleanly until boarding settles.
#[derive(Debug, Default)]
pub struct BoardingDoorHold {
    busy_until: HashMap<Entity, (f64, bool)>,
    deferred_ops: u32,
}

impl BoardingDoorHold {
    pub fn clear(&mut self) {
        self.busy_until.clear();
    }

    pub fn deferred_ops(&self) -> u32 {
        self.deferred_ops
    }

    /// Marks `vid` as busy with an active door/boarding animation for [`BOARDING_DOOR_HOLD_MS`].
    pub fn mark_busy(&mut self, vid: Entity, now_ms: f64) {
        if vid == [0, 0] {
            return;
        }
        let until = now_ms + BOARDING_DOOR_HOLD_MS;
        let entry = self.busy_until.entry(vid).or_insert((until, false));
        if until > entry.0 {
            entry.0 = until;
        }
    }

    /// Returns `true` while `vid` is inside its boarding-safe door suppression window.
    pub fn is_busy(&self, vid: Entity, now_ms: f64) -> bool {
        self.busy_until.get(&vid).is_some_and(|&(until, _)| now_ms < until)
    }

    /// Drops expired hold entries to keep memory bounded.
    pub fn prune(&mut self, now_ms: f64) {
        self.busy_until.retain(|_, &mut (until, _)| now_ms < until);
    }

    /// Records at most one deferred repair/door-break episode per active hold window
    /// for `vid`, returning `true` on the first deferral during that window.
    pub fn note_deferred_for(&mut self, vid: Entity) -> bool {
        if let Some((_, counted)) = self.busy_until.get_mut(&vid) {
            if !*counted {
                *counted = true;
                self.deferred_ops = self.deferred_ops.saturating_add(1);
                return true;
            }
            return false;
        }
        self.deferred_ops = self.deferred_ops.saturating_add(1);
        true
    }
}

/// Per-session ledger coordinating owner damage captures and proxy damage applies.
#[derive(Debug, Default)]
pub struct VehDamageLedger {
    owned: HashMap<Key, OwnedTrack>,
    remote: HashMap<Key, RemoteTrack>,
    /// Exact vehicle handles to which this client actively applied a remote locked state (`>= 2`).
    /// Never contains untouched native or mission vehicles.
    applied_remote_locks: HashSet<Entity>,
}

impl VehDamageLedger {
    pub fn clear(&mut self) {
        self.owned.clear();
        self.remote.clear();
        self.applied_remote_locks.clear();
    }

    pub fn has_remote_lock(&self, entity: Entity) -> bool {
        entity != [0, 0] && self.applied_remote_locks.contains(&entity)
    }

    pub fn take_remote_lock(&mut self, entity: Entity) -> bool {
        entity != [0, 0] && self.applied_remote_locks.remove(&entity)
    }

    pub fn drain_remote_locks(&mut self) -> Vec<Entity> {
        self.applied_remote_locks.drain().collect()
    }

    pub fn remote_lock_count(&self) -> usize {
        self.applied_remote_locks.len()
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

    /// Returns `true` when a shared proxy vehicle is due for a 4 Hz guest->owner damage poll
    /// (prevents sampling ~47 native getters per shared proxy at 60 FPS and stays quiet during
    /// post-handoff settle).
    pub fn should_poll_proxy(&self, net_id: u32, entity: Entity, now_ms: f64) -> bool {
        match self.remote.get(&(false, net_id)) {
            None => true,
            Some(tr) => {
                tr.applied_entity == Some(entity)
                    && now_ms >= tr.handoff_grace_until_ms
                    && now_ms - tr.last_apply_ms >= DAMAGE_POLL_MS
                    && now_ms - tr.last_proxy_poll_ms >= DAMAGE_POLL_MS
            }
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
                sampled.door_open_mask &= !sampled.door_broken_mask;
                sampled.fixed_epoch = tr.last_sent.fixed_epoch;
                if tr.sent_once && detected_full_repair(tr.last_sent, sampled) {
                    sampled.fixed_epoch = tr.last_sent.fixed_epoch.wrapping_add(1);
                    tr.deferred_broken_doors = 0;
                }
                let is_pristine = if is_pop { !is_ambient_damaged(sampled) } else { is_shared_pristine(sampled) };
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
                sampled.door_open_mask &= !sampled.door_broken_mask;
                let is_pristine = if is_pop { !is_ambient_damaged(sampled) } else { is_shared_pristine(sampled) };
                self.owned.insert(
                    key,
                    OwnedTrack {
                        entity,
                        last_sent: sampled,
                        last_poll_ms: now_ms,
                        sent_once: !is_pristine,
                        baseline_missing_windows,
                        deferred_broken_doors: 0,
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
                        last_proxy_poll_ms: f64::MIN,
                        handoff_grace_until_ms: f64::MIN,
                        baseline_missing_windows: None,
                        exploded_entity: None,
                    },
                );
            }
        }
    }

    /// Returns the apply plan if a proxy/mirror entity needs damage synced this tick.
    pub fn next_apply(&self, is_pop: bool, net_id: u32, entity: Entity, now_ms: f64) -> Option<(VehDamagePlan, VehicleDamageState)> {
        self.next_apply_with_door_hold(is_pop, net_id, entity, false, now_ms)
            .map(|(plan, committed, _)| (plan, committed))
    }

    /// Like [`Self::next_apply`], respecting active boarding door holds (`door_busy`).
    pub fn next_apply_with_door_hold(
        &self,
        is_pop: bool,
        net_id: u32,
        entity: Entity,
        door_busy: bool,
        now_ms: f64,
    ) -> Option<(VehDamagePlan, VehicleDamageState, bool)> {
        self.next_apply_with_door_policy(is_pop, net_id, entity, door_busy, false, now_ms)
    }

    /// Full door- and player-safe apply planner:
    /// - When `door_busy` is `true` (boarding/exiting within [`BOARDING_DOOR_HOLD_MS`]), defers
    ///   `call_fixed_first`, `break_doors`, `open_doors`, `shut_doors`, and any locking
    ///   `set_door_lock >= 2`, while still applying non-door mechanical damage and unlocks.
    /// - When `local_inside` is `true` (local player is seated inside), NEVER locks the vehicle
    ///   and actively unlocks (`UNLOCKED = 1`) if a remote lock was previously applied so exit is
    ///   never blocked.
    pub fn next_apply_with_door_policy(
        &self,
        is_pop: bool,
        net_id: u32,
        entity: Entity,
        door_busy: bool,
        local_inside: bool,
        now_ms: f64,
    ) -> Option<(VehDamagePlan, VehicleDamageState, bool)> {
        let tr = self.remote.get(&(is_pop, net_id))?;
        let same_ent = tr.applied_entity == Some(entity);
        let prev = if same_ent { tr.applied_state } else { None };
        let prev_lock = prev.map_or(door_lock::NONE, |p| p.door_lock_status);
        let need_inside_unlock = local_inside && is_locked_door_state(prev_lock);
        if same_ent && prev == Some(tr.target) && !need_inside_unlock && now_ms - tr.last_apply_ms < DAMAGE_VERIFY_MS {
            return None;
        }
        let mut plan = plan_damage_apply(prev, tr.target);
        // One-shot ExplodeVehicle per entity handle until a full repair epoch (`call_fixed_first`).
        if !plan.call_fixed_first && tr.exploded_entity == Some(entity) {
            plan.explode_vehicle = false;
        }
        let mut committed = tr.target;
        let mut deferred = false;

        // Recompute lock with live `local_inside` + `door_busy` policy (fail closed).
        let raw_lock_wanted = is_locked_door_state(tr.target.door_lock_status) && tr.target.door_lock_status != prev_lock;
        plan.set_door_lock = safe_door_lock_for_apply(tr.target.door_lock_status, prev_lock, local_inside, door_busy);
        if let Some(applied_lock) = plan.set_door_lock {
            committed.door_lock_status = applied_lock;
        } else if local_inside || (door_busy && raw_lock_wanted) {
            committed.door_lock_status = prev_lock;
            if door_busy && raw_lock_wanted {
                deferred = true;
            }
        } else if !door_lock::is_safe_replicated(tr.target.door_lock_status) {
            committed.door_lock_status = prev_lock;
        }

        if door_busy {
            if plan.call_fixed_first {
                // Defer full repair (`SetVehicleFixed` slams open doors shut) until boarding finishes,
                // EXCEPT never defer an immediate anti-trap / remote unlock (`UNLOCKED`).
                let mut deferred_plan = VehDamagePlan::default();
                let mut deferred_committed = prev.unwrap_or_default();
                if plan.set_door_lock == Some(door_lock::UNLOCKED) {
                    deferred_plan.set_door_lock = Some(door_lock::UNLOCKED);
                    deferred_committed.door_lock_status = door_lock::UNLOCKED;
                }
                return Some((deferred_plan, deferred_committed, true));
            }
            if plan.break_doors != 0 {
                plan.break_doors = 0;
                deferred = true;
                committed.door_broken_mask = prev.map_or(0, |p| p.door_broken_mask);
            }
            if plan.open_doors != 0 || plan.shut_doors != 0 {
                plan.open_doors = 0;
                plan.shut_doors = 0;
                deferred = true;
                committed.door_open_mask = prev.map_or(0, |p| p.door_open_mask);
            }
        }
        // Cache even a pristine first observation on this handle. Otherwise a later
        // live destruction is indistinguishable from a wreck first streamed in.
        if plan.is_empty() && !deferred && prev.is_some() {
            return None;
        }
        Some((plan, committed, deferred))
    }

    /// Marks `applied` as committed on `entity`.
    pub fn mark_applied(&mut self, is_pop: bool, net_id: u32, entity: Entity, applied: VehicleDamageState, now_ms: f64) {
        if let Some(tr) = self.remote.get_mut(&(is_pop, net_id)) {
            let prev_epoch = tr.applied_state.map(|s| s.fixed_epoch);
            if tr.applied_entity != Some(entity) {
                tr.baseline_missing_windows = None;
                tr.last_proxy_poll_ms = f64::MIN;
                tr.exploded_entity = None;
            }
            if is_destroyed(applied) {
                tr.exploded_entity = Some(entity);
            } else if prev_epoch != Some(applied.fixed_epoch) || applied.entity_hp > 0 {
                tr.exploded_entity = None;
            }
            tr.applied_entity = Some(entity);
            tr.applied_state = Some(applied);
            tr.last_apply_ms = now_ms;
        }
        if entity != [0, 0] {
            if is_locked_door_state(applied.door_lock_status) {
                if self.applied_remote_locks.len() >= MAX_APPLIED_REMOTE_LOCKS
                    && !self.applied_remote_locks.contains(&entity)
                {
                    let live: HashSet<Entity> = self.remote.values().filter_map(|t| t.applied_entity).collect();
                    self.applied_remote_locks.retain(|e| live.contains(e));
                }
                if self.applied_remote_locks.len() < MAX_APPLIED_REMOTE_LOCKS {
                    self.applied_remote_locks.insert(entity);
                }
            } else {
                self.applied_remote_locks.remove(&entity);
            }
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
                    deferred_broken_doors: 0,
                });
            }
        } else if let Some(owner) = self.owned.remove(&key) {
            self.remote.insert(key, RemoteTrack {
                absent_since: None,
                target: owner.last_sent,
                applied_entity: Some(owner.entity),
                applied_state: Some(owner.last_sent),
                last_apply_ms: now,
                last_proxy_poll_ms: now,
                handoff_grace_until_ms: now + PROXY_DAMAGE_GRACE_MS,
                baseline_missing_windows: Some(owner.baseline_missing_windows),
                exploded_entity: is_destroyed(owner.last_sent).then_some(owner.entity),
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

    /// Detects strictly worse discrete **visual** part hits inflicted by a guest onto a shared
    /// proxy vehicle (burst tyres, smashed windows, broken doors) and returns the merged monotonic
    /// state to forward to the server/owner.
    ///
    /// Single physical owner authority invariants:
    /// - The authoritative physical owner is the SOLE authority for mechanical health
    ///   (`engine_hp`, `body_hp`, `petrol_hp`, `entity_hp`, ignition, and explosion).
    /// - A guest proxy NEVER subtracts or lowers mechanical HP fields (preventing proxy
    ///   buoyancy/collision/interpolation discrepancies from cascading `-200 HP / 250 ms` onto
    ///   the owner and igniting/exploding live boats, helicopters, or cars).
    /// - Already-destroyed wrecks stop emitting guest updates immediately.
    /// - When no owner damage snapshot has been received yet, the first proxy observation seeds
    ///   the track from the live vehicle baseline instead of synthetic pristine `1000` defaults,
    ///   so pre-existing wear on an adopted street car is never blamed on the guest.
    /// - Post-handoff (`Owner -> Proxy`) suppresses all proxy reports for [`PROXY_DAMAGE_GRACE_MS`].
    pub fn observe_proxy_damage(
        &mut self,
        net_id: u32,
        entity: Entity,
        mut sampled: VehicleDamageState,
        now_ms: f64,
    ) -> Option<VehicleDamageState> {
        let key = (false, net_id);
        let Some(tr) = self.remote.get_mut(&key) else {
            let baseline = if structurally_pristine(sampled) { sampled.window_broken_mask } else { 0 };
            sampled.window_broken_mask &= !baseline;
            sampled.door_open_mask = 0;
            sampled.door_lock_status = 0;
            self.remote.insert(
                key,
                RemoteTrack {
                    absent_since: None,
                    target: sampled,
                    applied_entity: Some(entity),
                    applied_state: Some(sampled),
                    last_apply_ms: now_ms,
                    last_proxy_poll_ms: now_ms,
                    handoff_grace_until_ms: f64::MIN,
                    baseline_missing_windows: Some(baseline),
                    exploded_entity: is_destroyed(sampled).then_some(entity),
                },
            );
            return None;
        };
        if tr.applied_entity != Some(entity)
            || is_destroyed(tr.target)
            || now_ms < tr.handoff_grace_until_ms
            || now_ms - tr.last_apply_ms < DAMAGE_POLL_MS
            || now_ms - tr.last_proxy_poll_ms < DAMAGE_POLL_MS
        {
            return None;
        }
        tr.last_proxy_poll_ms = now_ms;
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
        if !worse_masks {
            return None;
        }
        let broken = base.door_broken_mask | sampled.door_broken_mask;
        let merged = VehicleDamageState {
            // Single owner authority: guest proxies NEVER subtract mechanical HP.
            engine_hp: base.engine_hp,
            body_hp: base.body_hp,
            petrol_hp: base.petrol_hp,
            entity_hp: base.entity_hp,
            tyre_burst_mask: base.tyre_burst_mask | sampled.tyre_burst_mask,
            window_broken_mask: base.window_broken_mask | sampled.window_broken_mask,
            door_broken_mask: broken,
            dirt_tenths: base.dirt_tenths.max(sampled.dirt_tenths),
            fixed_epoch: base.fixed_epoch,
            door_open_mask: base.door_open_mask & !broken,
            door_lock_status: base.door_lock_status,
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
        self.apply_guest_damage_on_owner_with_door_hold(net_id, entity, incoming, false, now_ms).0
    }

    /// Like [`Self::apply_guest_damage_on_owner`], deferring `SetVehicleDoorBroken` while
    /// `door_busy` is `true` so doors never detach mid-boarding; deferred bits flush cleanly via
    /// [`Self::take_deferred_owner_doors`] once boarding ends.
    pub fn apply_guest_damage_on_owner_with_door_hold(
        &mut self,
        net_id: u32,
        entity: Entity,
        incoming: VehicleDamageState,
        door_busy: bool,
        now_ms: f64,
    ) -> (Option<VehDamagePlan>, bool) {
        let key = (false, net_id);
        let Some(tr) = self.owned.get_mut(&key) else {
            return (None, false);
        };
        if tr.entity != entity || incoming.fixed_epoch != tr.last_sent.fixed_epoch {
            return (None, false);
        }
        let prev = tr.last_sent;
        let incoming_new_broken = incoming.door_broken_mask & !prev.door_broken_mask;
        let apply_broken = if door_busy {
            if incoming_new_broken != 0 {
                tr.deferred_broken_doors |= incoming_new_broken;
            }
            prev.door_broken_mask
        } else {
            let combined = prev.door_broken_mask | incoming.door_broken_mask | tr.deferred_broken_doors;
            tr.deferred_broken_doors = 0;
            combined
        };
        let deferred = door_busy && incoming_new_broken != 0;
        let merged = VehicleDamageState {
            // Single physical owner authority (fail closed even against legacy RC2 peers):
            // a guest relay may NEVER alter engine, body, petrol, or entity HP on the owner.
            engine_hp: prev.engine_hp,
            body_hp: prev.body_hp,
            petrol_hp: prev.petrol_hp,
            entity_hp: prev.entity_hp,
            tyre_burst_mask: prev.tyre_burst_mask | incoming.tyre_burst_mask,
            window_broken_mask: prev.window_broken_mask | incoming.window_broken_mask,
            door_broken_mask: apply_broken,
            dirt_tenths: prev.dirt_tenths.max(incoming.dirt_tenths),
            fixed_epoch: prev.fixed_epoch,
            // Guest damage relay never alters owner's open doors or lock state (only clears broken doors).
            door_open_mask: prev.door_open_mask & !apply_broken,
            door_lock_status: prev.door_lock_status,
        };
        if merged == prev {
            return (None, deferred);
        }
        tr.last_sent = merged;
        tr.sent_once = true;
        tr.last_poll_ms = now_ms;
        let mut plan = plan_damage_apply(Some(prev), merged);
        // Hard invariant: incoming guest damage NEVER mutates mechanical HP or invokes
        // `ExplodeVehicle` on the authoritative owner's live vehicle.
        plan.explode_vehicle = false;
        plan.set_engine_hp = None;
        plan.set_body_hp = None;
        plan.set_petrol_hp = None;
        plan.set_entity_hp = None;
        let out = if plan.is_empty() { None } else { Some(plan) };
        (out, deferred)
    }

    /// Flushes any guest-inflicted broken door bits previously deferred while boarding on an owned vehicle.
    pub fn take_deferred_owner_doors(
        &mut self,
        net_id: u32,
        entity: Entity,
        door_busy: bool,
        now_ms: f64,
    ) -> Option<VehDamagePlan> {
        if door_busy {
            return None;
        }
        let tr = self.owned.get_mut(&(false, net_id))?;
        if tr.entity != entity {
            return None;
        }
        let pending = tr.deferred_broken_doors & !tr.last_sent.door_broken_mask;
        tr.deferred_broken_doors = 0;
        if pending == 0 {
            return None;
        }
        tr.last_sent.door_broken_mask |= pending;
        tr.last_sent.door_open_mask &= !pending;
        tr.sent_once = true;
        tr.last_poll_ms = now_ms;
        Some(VehDamagePlan { break_doors: pending, ..VehDamagePlan::default() })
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
            ..VehicleDamageState::default()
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
            ..VehicleDamageState::default()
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

    #[test]
    fn boarding_door_hold_defers_fixed_and_broken_doors_for_3s_then_applies_cleanly() {
        let mut hold = BoardingDoorHold::default();
        let mut ledger = VehDamageLedger::default();
        let vid = [0x9999, 1];

        // Seed applied damaged state.
        let initial = VehicleDamageState { engine_hp: 700, ..VehicleDamageState::default() };
        ledger.receive_remote(false, 5, initial);
        ledger.mark_applied(false, 5, vid, initial, 1_000.0);

        // Ped starts boarding at t=1_200 ms -> door ops held until 4_200 ms.
        hold.mark_busy(vid, 1_200.0);
        assert!(hold.is_busy(vid, 1_200.0));
        assert!(hold.is_busy(vid, 4_199.0));
        assert!(!hold.is_busy(vid, 4_200.0));

        // Incoming damage breaks door 0 AND bursts tyre 1 while boarding.
        let hit = VehicleDamageState {
            engine_hp: 600,
            tyre_burst_mask: 0b0010,
            door_broken_mask: 0b0001,
            ..VehicleDamageState::default()
        };
        ledger.receive_remote(false, 5, hit);
        let (plan, committed, deferred) = ledger
            .next_apply_with_door_hold(false, 5, vid, hold.is_busy(vid, 2_000.0), 2_000.0)
            .expect("plan emitted");
        assert!(deferred);
        assert!(hold.note_deferred_for(vid), "first deferral in hold window is counted");
        assert!(!hold.note_deferred_for(vid), "repeated deferrals in same window do not spam counter");
        assert_eq!(hold.deferred_ops(), 1);
        assert_eq!(plan.break_doors, 0, "door break deferred while boarding");
        assert_eq!(plan.burst_tyres, 0b0010, "non-door tyre burst still applies");
        assert_eq!(committed.door_broken_mask, 0);
        ledger.mark_applied(false, 5, vid, committed, 2_000.0);

        // Once 3 s boarding window expires, deferred door break applies automatically!
        let (after_plan, after_committed, after_def) = ledger
            .next_apply_with_door_hold(false, 5, vid, hold.is_busy(vid, 4_250.0), 4_250.0)
            .expect("deferred door break now fires");
        assert!(!after_def);
        assert_eq!(after_plan.break_doors, 0b0001);
        assert_eq!(after_committed.door_broken_mask, 0b0001);
        ledger.mark_applied(false, 5, vid, after_committed, 4_250.0);

        // Full repair (`SetVehicleFixed`) during active boarding is fully deferred (empty plan) so open door never slams.
        hold.prune(4_300.0);
        hold.mark_busy(vid, 5_000.0);
        let repaired = VehicleDamageState { fixed_epoch: 1, ..VehicleDamageState::default() };
        ledger.receive_remote(false, 5, repaired);
        let (rep_plan, _, rep_def) = ledger
            .next_apply_with_door_hold(false, 5, vid, hold.is_busy(vid, 5_500.0), 5_500.0)
            .expect("repair deferred signal");
        assert!(rep_def && rep_plan.is_empty(), "SetVehicleFixed must wait until boarding completes");
        assert!(hold.note_deferred_for(vid), "new hold window after prune counts once");
        assert_eq!(hold.deferred_ops(), 2);
        let (rep_now, _, rep_now_def) = ledger
            .next_apply_with_door_hold(false, 5, vid, hold.is_busy(vid, 8_100.0), 8_100.0)
            .expect("repair fires once hold expires");
        assert!(!rep_now_def && rep_now.call_fixed_first);
    }

    #[test]
    fn open_doors_and_lock_policy_respects_boarding_and_never_traps_seated_player() {
        let mut ledger = VehDamageLedger::default();
        let owner_vid = [0xaaaa, 1];
        let proxy_vid = [0xbbbb, 2];

        // 1. Pristine unlocked cars (`lock 0` or `lock 1`) emit ZERO packets on spawn.
        let unlocked_pristine = VehicleDamageState {
            door_lock_status: door_lock::UNLOCKED,
            ..VehicleDamageState::default()
        };
        assert_eq!(ledger.observe_owner(true, 10, owner_vid, unlocked_pristine, 100.0), None);
        assert_eq!(ledger.observe_owner(false, 11, owner_vid, unlocked_pristine, 100.0), None);

        // 2. Opening hood (bit 4) + locking (2) triggers owner emission immediately.
        let hood_locked = VehicleDamageState {
            door_open_mask: 0b0001_0000,
            door_lock_status: door_lock::LOCKED,
            ..VehicleDamageState::default()
        };
        let sent = ledger.observe_owner(false, 11, owner_vid, hood_locked, 400.0).expect("door open + lock sent");
        assert_eq!(sent.door_open_mask, 0b0001_0000);
        assert_eq!(sent.door_lock_status, door_lock::LOCKED);

        // 3. Proxy receives hood-open + lock while boarding (`door_busy = true`): both deferred!
        ledger.receive_remote(false, 11, sent);
        let (busy_plan, _, busy_def) = ledger
            .next_apply_with_door_policy(false, 11, proxy_vid, true, false, 500.0)
            .expect("deferred signal");
        assert!(busy_def);
        assert_eq!(busy_plan.open_doors, 0);
        assert_eq!(busy_plan.set_door_lock, None);

        // 4. Once boarding clears (`door_busy = false, local_inside = false`), hood opens & lock applies cleanly.
        let (apply_plan, applied, def) = ledger
            .next_apply_with_door_policy(false, 11, proxy_vid, false, false, 4_000.0)
            .expect("doors + lock apply");
        assert!(!def);
        assert_eq!(apply_plan.open_doors, 0b0001_0000);
        assert_eq!(apply_plan.set_door_lock, Some(door_lock::LOCKED));
        ledger.mark_applied(false, 11, proxy_vid, applied, 4_000.0);

        // 5. Local player is seated inside (`local_inside = true`): NEVER keeps lock >= 2 -> actively unlocks to 1!
        let (exit_safe_plan, exit_safe_state, _) = ledger
            .next_apply_with_door_policy(false, 11, proxy_vid, false, true, 4_200.0)
            .expect("must actively unlock for seated local player");
        assert_eq!(exit_safe_plan.set_door_lock, Some(door_lock::UNLOCKED));
        assert_eq!(exit_safe_state.door_lock_status, door_lock::UNLOCKED);
        ledger.mark_applied(false, 11, proxy_vid, exit_safe_state, 4_200.0);

        // 6. While seated inside, even a fresh remote LOCKED or LOCKED_PLAYER_INSIDE (4) NEVER locks the car!
        ledger.receive_remote(
            false,
            11,
            VehicleDamageState { door_lock_status: door_lock::LOCKED_PLAYER_INSIDE, ..hood_locked },
        );
        assert_eq!(
            ledger.next_apply_with_door_policy(false, 11, proxy_vid, false, true, 6_000.0),
            None,
            "LOCKED_PLAYER_INSIDE must never apply"
        );
        assert_eq!(safe_door_lock_for_apply(door_lock::LOCKED_PLAYER_INSIDE, 0, false, false), None);
        assert_eq!(safe_door_lock_for_apply(door_lock::INDIVIDUAL_DOORS, 0, false, false), None);
        assert_eq!(safe_door_lock_for_apply(20, 0, false, false), None);
        assert_eq!(safe_door_lock_for_apply(door_lock::LOCKED, 0, true, false), None);

        // 7. Closing hood (bit 4 -> 0) and unlocking emits clean shut_doors = 0b0001_0000.
        ledger.receive_remote(
            false,
            11,
            VehicleDamageState { door_open_mask: 0, door_lock_status: door_lock::UNLOCKED, ..VehicleDamageState::default() },
        );
        let (shut_plan, _, _) = ledger
            .next_apply_with_door_policy(false, 11, proxy_vid, false, false, 6_500.0)
            .expect("shut hood");
        assert_eq!(shut_plan.shut_doors, 0b0001_0000);
        assert_eq!(shut_plan.open_doors, 0);
    }

    #[test]
    fn remote_lock_ledger_and_release_policy_never_alters_untouched_or_mission_cars() {
        // 1. Untouched vehicles (`was_coop_locked == false`) are NEVER unlocked under any transition.
        for local_in in [false, true] {
            for mission in [false, true] {
                for disc in [false, true] {
                    assert!(
                        !should_unlock_on_vehicle_release(false, local_in, mission, disc),
                        "untouched car must never be unlocked"
                    );
                }
            }
        }
        // 2. Co-op-locked vehicles: never trap local player, never unlock outside mission cars,
        //    preserve lock across passive empty handoff, unlock on disconnect / solo release.
        assert!(should_unlock_on_vehicle_release(true, true, true, false));
        assert!(should_unlock_on_vehicle_release(true, true, false, false));
        assert!(!should_unlock_on_vehicle_release(true, false, true, true));
        assert!(!should_unlock_on_vehicle_release(true, false, false, false));
        assert!(should_unlock_on_vehicle_release(true, false, false, true));

        // 3. `VehDamageLedger` tracks exact entities locked by co-op and survives `ZoneAssignment` wipe
        //    (`retain_active(true, &[])`) until explicitly consumed on release or drained on disconnect.
        let mut ledger = VehDamageLedger::default();
        let mir_vid: Entity = [0x1234, 1];
        let untouched_vid: Entity = [0x5678, 2];
        let locked = VehicleDamageState { door_lock_status: door_lock::LOCKED, ..VehicleDamageState::default() };
        ledger.receive_remote(true, 40, locked);
        ledger.mark_applied(true, 40, mir_vid, locked, 100.0);
        assert!(ledger.has_remote_lock(mir_vid));
        assert!(!ledger.has_remote_lock(untouched_vid));
        assert_eq!(ledger.remote_lock_count(), 1);

        ledger.retain_active(true, &[]);
        assert!(ledger.has_remote_lock(mir_vid), "remote lock record survives ZoneAssignment retain_active");
        assert!(ledger.take_remote_lock(mir_vid));
        assert!(!ledger.has_remote_lock(mir_vid));

        // Explicit unlock clears the tracked entry; drain_remote_locks returns remaining entries on disconnect.
        ledger.receive_remote(false, 41, locked);
        ledger.mark_applied(false, 41, mir_vid, locked, 200.0);
        let unlocked = VehicleDamageState { door_lock_status: door_lock::UNLOCKED, ..VehicleDamageState::default() };
        ledger.mark_applied(false, 41, mir_vid, unlocked, 300.0);
        assert!(!ledger.has_remote_lock(mir_vid));

        ledger.mark_applied(false, 41, mir_vid, locked, 400.0);
        assert_eq!(ledger.drain_remote_locks(), vec![mir_vid]);
        assert_eq!(ledger.remote_lock_count(), 0);
    }

    #[test]
    fn local_inside_unlock_is_never_deferred_when_repair_waits_for_boarding_hold() {
        let mut ledger = VehDamageLedger::default();
        let vid: Entity = [0x7777, 1];

        // Car starts damaged and remotely locked.
        let damaged_locked = VehicleDamageState {
            engine_hp: 500,
            door_broken_mask: 0b0001,
            door_lock_status: door_lock::LOCKED,
            ..VehicleDamageState::default()
        };
        ledger.receive_remote(false, 7, damaged_locked);
        ledger.mark_applied(false, 7, vid, damaged_locked, 1_000.0);
        assert!(ledger.has_remote_lock(vid));

        // Simultaneous: local player is seated inside, boarding hold is active (`door_busy = true`),
        // and a full owner repair (`fixed_epoch = 1`) arrives!
        let repaired_locked = VehicleDamageState {
            fixed_epoch: 1,
            door_lock_status: door_lock::LOCKED,
            ..VehicleDamageState::default()
        };
        ledger.receive_remote(false, 7, repaired_locked);

        let (plan, committed, deferred) = ledger
            .next_apply_with_door_policy(false, 7, vid, true, true, 1_200.0)
            .expect("must emit immediate unlock even while deferring SetVehicleFixed");
        assert!(deferred, "SetVehicleFixed must remain deferred during boarding hold");
        assert!(!plan.call_fixed_first, "SetVehicleFixed must not slam doors during boarding");
        assert_eq!(plan.set_door_lock, Some(door_lock::UNLOCKED), "local_inside unlock must fire immediately");
        assert_eq!(committed.door_lock_status, door_lock::UNLOCKED);
        assert_eq!(committed.fixed_epoch, 0, "repair epoch remains uncommitted until hold ends");
        ledger.mark_applied(false, 7, vid, committed, 1_200.0);
        assert!(!ledger.has_remote_lock(vid));

        // Once boarding clears, full repair fires cleanly without re-locking the seated player!
        let (rep_plan, rep_committed, rep_def) = ledger
            .next_apply_with_door_policy(false, 7, vid, false, true, 4_500.0)
            .expect("deferred SetVehicleFixed fires once door_busy ends");
        assert!(!rep_def);
        assert!(rep_plan.call_fixed_first);
        assert_eq!(rep_plan.set_door_lock, None, "must stay unlocked while local player is still seated");
        assert_eq!(rep_committed.fixed_epoch, 1);
        assert_eq!(rep_committed.door_lock_status, door_lock::UNLOCKED);
    }

    #[test]
    fn proxy_damage_poll_paces_at_250ms_and_guest_door_break_respects_owner_boarding_hold() {
        let mut ledger = VehDamageLedger::default();
        let proxy: Entity = [0x2222, 3];
        let owner: Entity = [0x3333, 4];

        // 1. Proxy damage poll is strictly paced at DAMAGE_POLL_MS (250 ms), never 60 FPS!
        assert!(ledger.should_poll_proxy(15, proxy, 1_000.0));
        assert_eq!(ledger.observe_proxy_damage(15, proxy, VehicleDamageState::default(), 1_000.0), None);
        assert!(!ledger.should_poll_proxy(15, proxy, 1_016.0));
        assert!(!ledger.should_poll_proxy(15, proxy, 1_249.0));
        assert!(ledger.should_poll_proxy(15, proxy, 1_250.0));
        assert_eq!(ledger.observe_proxy_damage(15, proxy, VehicleDamageState::default(), 1_250.0), None);
        assert!(!ledger.should_poll_proxy(15, proxy, 1_266.0), "unchanged poll still advances cooldown");
        assert!(ledger.should_poll_proxy(15, proxy, 1_500.0));

        // 2. Owner boarding hold defers guest door break, applies tyres immediately, avoids false repair epoch,
        //    and flushes the broken door once boarding completes.
        let pristine = VehicleDamageState::default();
        assert_eq!(ledger.observe_owner(false, 16, owner, pristine, 100.0), None);
        let guest_hit = VehicleDamageState {
            tyre_burst_mask: 0b0100,
            door_broken_mask: 0b0010,
            ..VehicleDamageState::default()
        };
        let (plan_opt, deferred) =
            ledger.apply_guest_damage_on_owner_with_door_hold(16, owner, guest_hit, true, 400.0);
        assert!(deferred);
        let plan = plan_opt.expect("tyre burst applies immediately");
        assert_eq!(plan.burst_tyres, 0b0100);
        assert_eq!(plan.break_doors, 0, "door break deferred while boarding");

        // Owner polling intact door while deferred must NOT falsely detect a full repair!
        let intact_with_tyre = VehicleDamageState { tyre_burst_mask: 0b0100, ..VehicleDamageState::default() };
        assert_eq!(ledger.observe_owner(false, 16, owner, intact_with_tyre, 700.0), None);

        // Still busy -> nothing flushes yet; once boarding ends -> deferred door break flushes cleanly.
        assert_eq!(ledger.take_deferred_owner_doors(16, owner, true, 1_000.0), None);
        let flush = ledger
            .take_deferred_owner_doors(16, owner, false, 3_600.0)
            .expect("deferred door break flushes after hold");
        assert_eq!(flush.break_doors, 0b0010);
        assert_eq!(ledger.take_deferred_owner_doors(16, owner, false, 3_616.0), None);

        // A full owner repair cancels any queued guest door break from the prior epoch.
        let guest_hit2 = VehicleDamageState {
            tyre_burst_mask: 0b0100,
            door_broken_mask: 0b0110,
            ..VehicleDamageState::default()
        };
        let (_, def2) = ledger.apply_guest_damage_on_owner_with_door_hold(16, owner, guest_hit2, true, 4_000.0);
        assert!(def2);
        let repaired = ledger
            .observe_owner(false, 16, owner, VehicleDamageState::default(), 4_300.0)
            .expect("full repair increments epoch");
        assert_eq!(repaired.fixed_epoch, 1);
        assert_eq!(
            ledger.take_deferred_owner_doors(16, owner, false, 7_500.0),
            None,
            "old deferred guest door break must not survive full owner repair"
        );
    }

    #[test]
    fn guest_damage_never_ignites_or_explodes_owner_and_blocks_petrol_or_handoff_bounce() {
        let mut owner_ledger = VehDamageLedger::default();
        let owner_ent: Entity = [0x4444, 1];
        let _ = owner_ledger.observe_owner(false, 6, owner_ent, VehicleDamageState::default(), 1_000.0);

        // 1. Even if an unpatched peer sends a completely destroyed / zeroed vehicle state,
        //    owner applies ONLY discrete visual parts (tyres/windows/doors), NEVER mutates any
        //    mechanical HP field, and NEVER invokes ExplodeVehicle!
        let wrecked_guest = VehicleDamageState {
            engine_hp: 0,
            body_hp: 0,
            petrol_hp: 0,
            entity_hp: 0,
            tyre_burst_mask: 0x03,
            window_broken_mask: 0x01,
            door_broken_mask: 0x02,
            ..VehicleDamageState::default()
        };
        let plan = owner_ledger
            .apply_guest_damage_on_owner(6, owner_ent, wrecked_guest, 1_300.0)
            .expect("discrete visual part hits still apply");
        assert!(!plan.explode_vehicle, "guest damage must NEVER explode owner vehicle");
        assert_eq!(plan.set_engine_hp, None, "owner is sole authority for engine HP");
        assert_eq!(plan.set_body_hp, None, "owner is sole authority for body HP");
        assert_eq!(plan.set_petrol_hp, None, "owner is sole authority for petrol tank HP");
        assert_eq!(plan.set_entity_hp, None, "owner is sole authority for entity HP");
        assert_eq!(plan.burst_tyres, 0x03);
        assert_eq!(plan.smash_windows, 0x01);
        assert_eq!(plan.break_doors, 0x02);

        // 2. If owner's car was ALREADY low HP (200), guest neither heals nor lowers it further.
        let low_owner = VehicleDamageState {
            engine_hp: 200,
            body_hp: 250,
            petrol_hp: 400,
            entity_hp: 210,
            ..VehicleDamageState::default()
        };
        let _ = owner_ledger.observe_owner(false, 9, owner_ent, low_owner, 2_000.0);
        let plan_low = owner_ledger.apply_guest_damage_on_owner(
            9,
            owner_ent,
            VehicleDamageState {
                engine_hp: 0,
                body_hp: 0,
                petrol_hp: 0,
                entity_hp: 0,
                window_broken_mask: 0x04,
                ..VehicleDamageState::default()
            },
            2_300.0,
        ).expect("window smash still applies");
        assert!(!plan_low.explode_vehicle);
        assert_eq!(plan_low.set_engine_hp, None);
        assert_eq!(plan_low.set_body_hp, None);
        assert_eq!(plan_low.set_petrol_hp, None);
        assert_eq!(plan_low.set_entity_hp, None);
        assert_eq!(plan_low.smash_windows, 0x04);

        // 3. Outgoing owner after handoff (`Owner -> Proxy`) stays completely silent for PROXY_DAMAGE_GRACE_MS,
        //    and after grace forwards ONLY visual hits with mechanical HP completely unchanged.
        let mut handoff_ledger = VehDamageLedger::default();
        let ent: Entity = [0x5555, 2];
        let _ = handoff_ledger.observe_owner(false, 1, ent, VehicleDamageState::default(), 1_000.0);
        handoff_ledger.change_owner(1, false, 2_000.0);
        assert!(!handoff_ledger.should_poll_proxy(1, ent, 2_500.0));
        assert_eq!(
            handoff_ledger.observe_proxy_damage(
                1,
                ent,
                VehicleDamageState { engine_hp: 0, petrol_hp: 0, entity_hp: 0, tyre_burst_mask: 0x01, ..Default::default() },
                3_999.0,
            ),
            None,
            "handoff bounce must be suppressed during PROXY_DAMAGE_GRACE_MS"
        );
        assert!(handoff_ledger.should_poll_proxy(1, ent, 4_000.0));
        let after_grace = handoff_ledger
            .observe_proxy_damage(
                1,
                ent,
                VehicleDamageState { engine_hp: 0, body_hp: 0, petrol_hp: 0, entity_hp: 0, tyre_burst_mask: 0x01, ..Default::default() },
                4_000.0,
            )
            .expect("post-grace visual tyre hit forwards cleanly");
        assert_eq!(after_grace.engine_hp, 1000, "guest never lowers engine_hp");
        assert_eq!(after_grace.body_hp, 1000, "guest never lowers body_hp");
        assert_eq!(after_grace.petrol_hp, 1000, "guest never lowers petrol_hp");
        assert_eq!(after_grace.entity_hp, 1000, "guest never lowers entity_hp");
        assert_eq!(after_grace.tyre_burst_mask, 0x01);
    }

    #[test]
    fn fresh_proxy_seeds_adopted_baseline_and_never_relays_mechanical_hp_drops() {
        let mut ledger = VehDamageLedger::default();
        let proxy: Entity = [0x6666, 3];

        // Adopted street car already has pre-existing body dent (820), petrol_hp=0, and 1 broken window.
        let pre_worn = VehicleDamageState {
            engine_hp: 900,
            body_hp: 820,
            petrol_hp: 0,
            entity_hp: 900,
            window_broken_mask: 0x10,
            ..VehicleDamageState::default()
        };
        // First observation seeds baseline; second poll with same worn state emits NOTHING!
        assert_eq!(ledger.observe_proxy_damage(20, proxy, pre_worn, 1_000.0), None);
        assert_eq!(ledger.observe_proxy_damage(20, proxy, pre_worn, 1_400.0), None);

        // A genuine guest window smash relays WITHOUT dragging engine/body/petrol/entity HP down.
        let bump_and_window = VehicleDamageState {
            engine_hp: 100,
            body_hp: 100,
            petrol_hp: 0,
            entity_hp: 100,
            window_broken_mask: 0x11,
            ..pre_worn
        };
        let relayed = ledger
            .observe_proxy_damage(20, proxy, bump_and_window, 1_800.0)
            .expect("new window smash relays cleanly");
        assert_eq!(relayed.window_broken_mask, 0x11);
        assert_eq!(relayed.engine_hp, 900);
        assert_eq!(relayed.body_hp, 820);
        assert_eq!(relayed.entity_hp, 900);
        assert_eq!(relayed.petrol_hp, 0);

        // Even after settle, repeated mechanical-only HP drops to 0 emit ZERO guest packets.
        for step in 1..=8 {
            let now = 3_100.0 + f64::from(step) * 260.0;
            assert_eq!(
                ledger.observe_proxy_damage(
                    20,
                    proxy,
                    VehicleDamageState { engine_hp: 0, body_hp: 0, petrol_hp: 0, entity_hp: 0, ..relayed },
                    now,
                ),
                None,
                "mechanical HP drop alone on proxy must never emit guest damage"
            );
        }
    }

    #[test]
    fn wreck_snapshot_does_not_replay_explosion_after_join_repair_or_proxy_recreation() {
        let wreck = VehicleDamageState { engine_hp: 0, petrol_hp: 0, entity_hp: 0, ..Default::default() };
        let mut ledger = VehDamageLedger::default();
        ledger.receive_remote(false, 7, VehicleDamageState::default());
        let (initial, state) = ledger.next_apply(false, 7, [1, 0], 10.0).unwrap();
        assert!(initial.is_empty());
        ledger.mark_applied(false, 7, [1, 0], state, 10.0);
        ledger.receive_remote(false, 7, wreck);
        assert!(ledger.next_apply(false, 7, [1, 0], 20.0).unwrap().0.explode_vehicle);
        assert!(!ledger.next_apply(false, 7, [2, 0], 20.0).unwrap().0.explode_vehicle);
        let first = plan_damage_apply(None, wreck);
        assert!(!first.explode_vehicle);
        assert_eq!(first.set_engine_hp, Some(0));
        let broken = VehicleDamageState { door_broken_mask: 1, ..wreck };
        let refresh = plan_damage_apply(Some(broken), wreck);
        assert!(refresh.call_fixed_first && !refresh.explode_vehicle);
        let later = VehicleDamageState { fixed_epoch: 1, ..wreck };
        assert!(!plan_damage_apply(Some(VehicleDamageState::default()), later).explode_vehicle);
        assert!(plan_damage_apply(Some(VehicleDamageState::default()), wreck).explode_vehicle);
    }

    #[test]
    fn single_owner_mechanical_health_blocks_boat10_cascade_and_duplicate_explode() {
        // Reproduce Boat #10 live RC2 cascade: owner boat sits at eng=925, body=954, petrol=1000, ent=1000.
        // Guest proxy reports repeated mechanical drops (754 -> 554 -> 354 -> 350 -> 0) every 250 ms.
        let mut owner_ledger = VehDamageLedger::default();
        let mut guest_ledger = VehDamageLedger::default();
        let owner_boat: Entity = [0xb0a7, 1];
        let guest_boat: Entity = [0xb0a7, 2];
        let initial = VehicleDamageState {
            engine_hp: 925,
            body_hp: 954,
            petrol_hp: 1000,
            entity_hp: 1000,
            ..VehicleDamageState::default()
        };
        let _ = owner_ledger.observe_owner(false, 10, owner_boat, initial, 1_000.0);
        guest_ledger.receive_remote(false, 10, initial);
        guest_ledger.mark_applied(false, 10, guest_boat, initial, 1_000.0);

        // 1. Patched guest proxy experiencing wave/hull HP drops emits NOTHING over 10 polls (2.5 s).
        for step in 1..=10 {
            let now = 1_000.0 + f64::from(step) * 260.0;
            let local_wave_hit = VehicleDamageState {
                engine_hp: (925 - step * 100).max(0) as i16,
                body_hp: (954 - step * 200).max(0) as i16,
                petrol_hp: 0,
                entity_hp: 0,
                ..initial
            };
            assert_eq!(guest_ledger.observe_proxy_damage(10, guest_boat, local_wave_hit, now), None);
        }

        // 2. Even if an unpatched RC2 guest manually sends the exact logged 754->554->354->350->0 series,
        //    the owner refuses EVERY mechanical HP drop (zero HP subtracted, zero fires, zero explosions).
        for (i, hp) in [754i16, 554, 354, 350, 0].into_iter().enumerate() {
            let legacy_pkt = VehicleDamageState {
                engine_hp: hp,
                body_hp: hp,
                petrol_hp: hp,
                entity_hp: hp.max(0) as u16,
                ..initial
            };
            assert_eq!(
                owner_ledger.apply_guest_damage_on_owner(10, owner_boat, legacy_pkt, 2_000.0 + (i as f64) * 250.0),
                None,
                "legacy RC2 mechanical HP drop {hp} must be rejected by authoritative owner"
            );
        }

        // 3. When the authoritative owner actually explodes the vehicle, proxy triggers ExplodeVehicle
        //    EXACTLY ONCE per entity handle (never repeated on subsequent verify ticks or snapshots),
        //    and stops emitting guest proxy damage on the dead wreck.
        let blown = VehicleDamageState {
            engine_hp: 0,
            body_hp: 0,
            petrol_hp: 0,
            entity_hp: 0,
            ..initial
        };
        guest_ledger.receive_remote(false, 10, blown);
        let (exp_plan, committed) = guest_ledger.next_apply(false, 10, guest_boat, 5_000.0).expect("initial explode");
        assert!(exp_plan.explode_vehicle, "authoritative owner destruction explodes proxy once");
        guest_ledger.mark_applied(false, 10, guest_boat, committed, 5_000.0);

        // Subsequent damage updates or verify ticks on the SAME entity handle must NEVER re-explode.
        let blown_more = VehicleDamageState { tyre_burst_mask: 0x01, ..blown };
        guest_ledger.receive_remote(false, 10, blown_more);
        let (again_plan, again_committed) = guest_ledger.next_apply(false, 10, guest_boat, 7_000.0).expect("tyre update");
        assert!(!again_plan.explode_vehicle, "ExplodeVehicle must be strictly one-shot per entity handle");
        guest_ledger.mark_applied(false, 10, guest_boat, again_committed, 7_000.0);

        // Guest proxy on an already-destroyed wreck never emits further guest damage.
        assert_eq!(
            guest_ledger.observe_proxy_damage(10, guest_boat, VehicleDamageState { door_broken_mask: 0x01, ..blown_more }, 8_000.0),
            None
        );

        // After a full repair (fixed_epoch = 1), a future destruction on the same handle may explode once again.
        let repaired = VehicleDamageState { fixed_epoch: 1, ..VehicleDamageState::default() };
        guest_ledger.receive_remote(false, 10, repaired);
        let (rep_plan, rep_committed) = guest_ledger.next_apply(false, 10, guest_boat, 9_000.0).expect("repair");
        assert!(rep_plan.call_fixed_first && !rep_plan.explode_vehicle);
        guest_ledger.mark_applied(false, 10, guest_boat, rep_committed, 9_000.0);
        let blown_again = VehicleDamageState { fixed_epoch: 1, ..blown };
        guest_ledger.receive_remote(false, 10, blown_again);
        let (exp2, _) = guest_ledger.next_apply(false, 10, guest_boat, 10_000.0).expect("post-repair destroy");
        assert!(exp2.explode_vehicle);
    }
}
