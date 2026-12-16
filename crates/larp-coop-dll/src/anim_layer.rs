//! Generalized Option B native layered animation capture, sender tracking,
//! receiver reconciliation, playback actuation, hands-off native-task protection,
//! conflict resolution, and bounded expiration for `larp-coop-dll`.
//!
//! Pure, deterministic, and FFI-free:
//! - **Sender side ([`LocalAnimProducer`]):** captures all 4 orthogonal engine layers
//!   (`BaseLocomotion`, `StanceModifier`, `UpperBodyAction`, `FullBodyAction`) natively
//!   with **separate hashes from the origin** (`stance_hash` clipset, `upper_hash` weapon,
//!   `full_hash` melee action or scenario) and drives `coop_proto::anim::SenderAnimTracker`
//!   to emit compact, well-formed `AnimLayerSnapshot` frames (ready for Wire v27 / IPC v26).
//! - **Receiver side ([`LayeredAnimController`]):** ingests real remote `AnimLayerSnapshot`
//!   frames (Option B) or falls back cleanly to Beta.1 fields (Option A / Beta.1 peer),
//!   validates every snapshot strictly (rejecting arbitrary/malformed commands), drains
//!   queued transitions without losing transitions on expiry, protects already-started
//!   native tasks with bounded expiration ([`NativeTaskGuard`]), and outputs concrete
//!   [`PlaybackActuation`] commands that directly drive stand-in playback.
//! - **Exact Beta.1 fallback:** when `enabled == false` (`LARP_COOP_ANIM_V2=0`), routes
//!   identically through Beta.1 [`PedAnimArbiter`] with zero behavioral regression.

use coop_ipc::{AnimActionSlot, LocalAnimSlot, MAX_ANIM_EDGES, MAX_ANIM_LAYERS, RemoteAnimSlot, RemoteAnimTable};
use coop_proto::anim::{
    ActionKind, ActionPhase, ActionRecord, AnimLayer, AnimLayerSnapshot, IngestOutcome, LAYER_COUNT, LayerCommand,
    LayerDirectives, LocalAnimObservation, ReceiverAnimReconciler, SenderAnimTracker, anim_flag, snap_flag,
};
use coop_proto::{PlayerState, TaskSig, mflag, pflag};

use crate::combat::MELEE_MAX_HOLD_MS;
use crate::ped_anim::{ModeDecision, OnFootInput, OnFootMode, PedAnimArbiter};
use crate::task_mirror::{self, RELOAD_HOLD_MS, TASK_MELEE_ACTION, TASK_RELOAD};
use crate::walk::{self, Vec3};

/// Maximum duration (ms) a scenario-to-anim-scene handover guard may hold a stand-in
/// without continuous scenario flags before releasing cleanly.
pub const ACTIVITY_GUARD_MAX_MS: f64 = 12_000.0;
/// Maximum time (ms) an activity handover guard may coast after sender task signatures vanish.
pub const ACTIVITY_SIG_SILENCE_MS: f64 = 1_200.0;
/// Maximum duration (ms) a native climb/vault/ladder guard may protect an already-started climb.
pub const CLIMB_GUARD_MAX_MS: f64 = 3_500.0;
/// Maximum duration (ms) a native reload guard may protect `0x154` / `IsPedReloading`.
pub const RELOAD_GUARD_MAX_MS: f64 = RELOAD_HOLD_MS;
/// Maximum duration (ms) a native melee-strike (`0x08b`) guard may protect an active swing.
pub const MELEE_STRIKE_GUARD_MAX_MS: f64 = MELEE_MAX_HOLD_MS;
/// Maximum age (ms) an unpaused IPC v26 `RemoteAnimSlot` stays valid before invalidation to Fallback A
/// (matches `qa/ANIM_ABI.md` §4.3 staleness cap).
pub const REMOTE_ANIM_STALE_MS: u32 = 5_000;

/// Produces a deterministic non-zero initial sender animation epoch mixed from process ID and
/// startup salt so a restarted/reconnecting player never collides with a previous session's epoch.
pub const fn seed_anim_epoch(pid: u32, salt: u64) -> u32 {
    let mut x = (pid as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ salt;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    let out = (x ^ (x >> 31)) as u32;
    if out == 0 { 1 } else { out }
}

// ============================================================================
// 1. Sender-Side Multi-Layer Native Capture (Separate Hashes From Origin)
// ============================================================================

/// Verified read-only native engine observations sampled from the local player on one tick.
///
/// Every layer carries its own independent hash (`live_clipset`, `weapon_hash`,
/// `live_melee_hash`, `scenario_hash`) so concurrent combinations such as
/// `Move + Clipset + Reload + Melee` never overwrite each other at the source.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalNativeSample<'a> {
    // Base locomotion layer
    pub in_vehicle: bool,
    pub seat: i8,
    pub on_deck: bool,
    pub downed: bool,
    pub ragdoll: bool,
    pub swimming: bool,
    pub underwater: bool,
    pub diving: bool,
    pub moving: bool,
    pub sprinting: bool,
    pub paused: bool,
    // Stance / clipset modifier layer (orthogonal — never blanked by melee/scenario)
    pub live_clipset: u32,
    pub in_cover: bool,
    pub crouched: bool,
    // Upper-body weapon / action layer
    pub weapon_hash: u32,
    pub reloading: bool,
    pub shooting: bool,
    pub aiming: bool,
    // Full-body exclusive action layer
    pub climbing_ladder: bool,
    pub vaulting: bool,
    pub climbing: bool,
    pub melee_active: bool,
    pub live_melee_hash: u32,
    pub scenario_active: bool,
    pub scenario_hash: u32,
    pub jumping: bool,
    // Read-only local task-tree signature
    pub tasks: &'a [u16],
}

/// Sender-side multi-layer animation producer owning `coop_proto::anim::SenderAnimTracker`.
///
/// Converts verified native local reads into a collision-free [`LocalAnimObservation`]
/// (detecting rapid shot re-triggers, melee combo re-entries, and abrupt scenario
/// cancellations) and produces compact [`AnimLayerSnapshot`] frames ready for Wire v27 / IPC v26.
#[derive(Debug, Clone)]
pub struct LocalAnimProducer {
    tracker: SenderAnimTracker,
    prev_shooting: bool,
    prev_melee_active: bool,
    prev_melee_hash: u32,
    prev_scenario_active: bool,
    last_obs: LocalAnimObservation,
    last_snap: Option<AnimLayerSnapshot>,
}

impl Default for LocalAnimProducer {
    fn default() -> Self {
        Self::new(1)
    }
}

impl LocalAnimProducer {
    pub fn new(epoch: u32) -> Self {
        Self {
            tracker: SenderAnimTracker::new(epoch.max(1)),
            prev_shooting: false,
            prev_melee_active: false,
            prev_melee_hash: 0,
            prev_scenario_active: false,
            last_obs: LocalAnimObservation::default(),
            last_snap: None,
        }
    }

    pub fn reset(&mut self, epoch: u32) {
        self.tracker.reset(epoch.max(1));
        self.prev_shooting = false;
        self.prev_melee_active = false;
        self.prev_melee_hash = 0;
        self.prev_scenario_active = false;
        self.last_obs = LocalAnimObservation::default();
        self.last_snap = None;
    }

    pub fn last_observation(&self) -> LocalAnimObservation {
        self.last_obs
    }

    pub fn last_snapshot(&self) -> Option<&AnimLayerSnapshot> {
        self.last_snap.as_ref()
    }

    /// Captures all 4 orthogonal layers natively with separate hashes and steps `SenderAnimTracker`.
    pub fn step(&mut self, now_ms: f64, s: &LocalNativeSample<'_>) -> (LocalAnimObservation, AnimLayerSnapshot) {
        let now_u64 = now_ms.max(0.0) as u64;

        // Layer 0: BaseLocomotion
        let (base_kind, base_hash) = if s.downed {
            (ActionKind::Downed, 0)
        } else if s.ragdoll {
            (ActionKind::Ragdoll, 0)
        } else if s.in_vehicle {
            (ActionKind::VehicleSeat, u32::from(s.seat as u8))
        } else if s.on_deck {
            (ActionKind::OnDeck, 0)
        } else if s.swimming {
            let mut sub = 0u8;
            if s.underwater {
                sub |= mflag::UNDERWATER;
            }
            if s.diving {
                sub |= mflag::DIVING;
            }
            (ActionKind::Swim, u32::from(sub))
        } else if s.moving {
            (ActionKind::Move, 0)
        } else {
            (ActionKind::None, 0)
        };

        // Layer 1: StanceModifier — dedicated `stance_hash` preserved concurrently with melee/scenario/aim/reload!
        let (stance_kind, stance_hash) = if s.in_vehicle || s.downed || s.ragdoll || s.swimming {
            (ActionKind::None, 0)
        } else if s.live_clipset != 0 {
            (ActionKind::Clipset, s.live_clipset)
        } else if s.in_cover {
            (ActionKind::Cover, 0)
        } else if s.crouched {
            (ActionKind::Crouch, 0)
        } else {
            (ActionKind::None, 0)
        };

        // Layer 2: UpperBodyAction — live native reload (`IsPedReloading` or task `0x154`), fire bursts, aim.
        let reloading = !s.downed && !s.ragdoll && (s.reloading || s.tasks.contains(&TASK_RELOAD));
        let shot_edge = s.shooting && !self.prev_shooting;
        self.prev_shooting = s.shooting;
        let (upper_kind, upper_hash, upper_retrigger) = if s.downed || s.ragdoll {
            (ActionKind::None, 0, false)
        } else if reloading {
            (ActionKind::Reload, s.weapon_hash, false)
        } else if s.shooting {
            (ActionKind::FireBurst, s.weapon_hash, shot_edge)
        } else if s.aiming {
            (ActionKind::Aim, s.weapon_hash, false)
        } else {
            (ActionKind::None, 0, false)
        };

        // Layer 3: FullBodyAction — separate `full_hash` (melee action OR scenario), combo re-entry, abrupt cancel.
        let melee_combo_retrigger = s.melee_active
            && self.prev_melee_active
            && s.live_melee_hash != 0
            && self.prev_melee_hash != 0
            && s.live_melee_hash != self.prev_melee_hash;
        let (full_kind, full_hash, full_retrigger) = if s.downed || s.ragdoll || s.in_vehicle || s.on_deck {
            (ActionKind::None, 0, false)
        } else if s.climbing_ladder {
            (ActionKind::Ladder, 0, false)
        } else if s.vaulting {
            (ActionKind::Vault, 0, false)
        } else if s.climbing {
            (ActionKind::Climb, 0, false)
        } else if s.melee_active {
            (ActionKind::MeleeSwing, s.live_melee_hash, melee_combo_retrigger)
        } else if s.scenario_active {
            (ActionKind::Scenario, s.scenario_hash, false)
        } else if s.jumping {
            (ActionKind::Jump, 0, false)
        } else {
            (ActionKind::None, 0, false)
        };

        let scenario_dropped = self.prev_scenario_active && full_kind != ActionKind::Scenario;
        let full_abrupt_cancel = scenario_dropped
            && (s.aiming
                || s.shooting
                || s.melee_active
                || s.jumping
                || s.climbing
                || s.vaulting
                || s.climbing_ladder
                || s.sprinting
                || s.downed
                || s.ragdoll);

        self.prev_melee_active = s.melee_active;
        self.prev_melee_hash = if s.melee_active { s.live_melee_hash } else { 0 };
        self.prev_scenario_active = full_kind == ActionKind::Scenario;

        let obs = LocalAnimObservation {
            base_kind,
            base_hash,
            stance_kind,
            stance_hash,
            upper_kind,
            upper_hash,
            upper_retrigger,
            full_kind,
            full_hash,
            full_retrigger,
            full_abrupt_cancel,
            paused: s.paused,
            beta1_derived: false,
            task_sig: TaskSig::from_ids(s.tasks.iter().copied()),
        };

        let snap = self.tracker.step(now_u64, &obs);
        self.last_obs = obs;
        self.last_snap = Some(snap.clone());
        (obs, snap)
    }
}

// ============================================================================
// 2. Generalized Bounded Native-Task Guard (Hands-Off Protection)
// ============================================================================

/// Generalized categories of already-started native tasks protected by [`NativeTaskGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedNativeKind {
    /// Scenario (`0x072`) organically handed over to a native anim scene (`0x0e9` / `0x001`).
    ActivityHandover,
    /// Active native melee strike (`0x08b` — never bare `0x089` boxing guard).
    MeleeStrike,
    /// Active native weapon reload (`0x154` or `IsPedReloading`).
    Reload,
    /// Engine-owned native swimming (`IsPedSwimming` / underwater on both sides).
    Swim,
    /// Already-started native climb, vault, or ladder traversal.
    ClimbOrVault,
}

/// Which hands-off families are enabled by runtime configuration `[activity, melee, swim, reload]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandsOffMask {
    pub activity: bool,
    pub melee: bool,
    pub swim: bool,
    pub reload: bool,
}

impl Default for HandsOffMask {
    fn default() -> Self {
        Self { activity: true, melee: true, swim: true, reload: true }
    }
}

/// Read-only inputs to [`NativeTaskGuard::step`].
#[derive(Debug, Clone, Copy)]
pub struct NativeGuardInput<'a> {
    pub mask: HandsOffMask,
    pub sender_flags: u16,
    pub sender_tasks: &'a [u16],
    pub standin_tasks: &'a [u16],
    pub standin_reloading: bool,
    pub standin_swimming: bool,
    pub standin_climbing: bool,
    pub standin_pos: Vec3,
    pub remote_pos: Vec3,
    pub remote_speed: f32,
    pub scenario_was_active: bool,
    pub reload_mirror_holding: bool,
}

/// Per-tick native-task protection flags emitted by [`NativeTaskGuard::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeGuardDecision {
    /// Keep the stand-in's already-started scenario/anim-scene activity alive without clearing.
    pub hold_activity: bool,
    /// Protect an active native `0x08b` melee strike from redundant clears/retries.
    pub protect_melee_strike: bool,
    /// Protect an active native reload (`0x154` / `IsPedReloading`) from Aim/clear overwrites.
    pub protect_reload: bool,
    /// Suppress position/velocity pushes while the engine natively swims both peds.
    pub protect_swim: bool,
    /// Protect an already-started native climb/vault/ladder from locomotion/crouch overwrites.
    pub protect_climb: bool,
    /// Primary active guard category (if any).
    pub active_guard: Option<ProtectedNativeKind>,
    /// Guard that just hit its bounded timeout this tick (diagnostic / clean release).
    pub expired_guard: Option<ProtectedNativeKind>,
}

/// Pure, bounded-expiration protection tracker for already-started native tasks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NativeTaskGuard {
    activity_since: Option<f64>,
    activity_last_sig: Option<f64>,
    melee_since: Option<f64>,
    reload_since: Option<f64>,
    climb_since: Option<f64>,
}

impl NativeTaskGuard {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn step(&mut self, now_ms: f64, i: &NativeGuardInput<'_>) -> NativeGuardDecision {
        let mut out = NativeGuardDecision::default();
        let gap = walk::far(i.standin_pos, i.remote_pos);

        // 1. Scenario -> AnimScene activity handover protection (dual-side + bounded expiry).
        let remote_scenario_dropped = i.sender_flags & pflag::SCENARIO == 0;
        let can_activity = i.mask.activity
            && remote_scenario_dropped
            && (i.scenario_was_active || self.activity_since.is_some())
            && i.remote_speed < task_mirror::ACTIVITY_RELEASE_SPEED_MS
            && gap < task_mirror::ACTIVITY_RELEASE_GAP_M
            && task_mirror::busy(i.standin_tasks);
        if can_activity {
            if task_mirror::busy(i.sender_tasks) {
                self.activity_last_sig = Some(now_ms);
            }
            let started = *self.activity_since.get_or_insert(now_ms);
            let sig_fresh = self.activity_last_sig.is_some_and(|t| now_ms - t <= ACTIVITY_SIG_SILENCE_MS);
            if sig_fresh && now_ms - started < ACTIVITY_GUARD_MAX_MS {
                out.hold_activity = true;
            } else {
                self.activity_since = None;
                self.activity_last_sig = None;
                out.expired_guard = Some(ProtectedNativeKind::ActivityHandover);
            }
        } else {
            self.activity_since = None;
            self.activity_last_sig = None;
        }

        // 2. Active native melee strike (`0x08b` ONLY — never bare `0x089` guard).
        let live_strike = i.standin_tasks.contains(&TASK_MELEE_ACTION);
        if i.mask.melee && live_strike {
            let started = *self.melee_since.get_or_insert(now_ms);
            if now_ms - started < MELEE_STRIKE_GUARD_MAX_MS {
                out.protect_melee_strike = true;
            } else {
                self.melee_since = None;
                out.expired_guard.get_or_insert(ProtectedNativeKind::MeleeStrike);
            }
        } else {
            self.melee_since = None;
        }

        // 3. Active native weapon reload (`0x154` or `IsPedReloading` or open mirror window).
        let live_reload = i.standin_reloading || i.standin_tasks.contains(&TASK_RELOAD);
        let remote_reloading = i.sender_tasks.contains(&TASK_RELOAD);
        if i.mask.reload && (live_reload || (i.reload_mirror_holding && remote_reloading)) {
            let started = *self.reload_since.get_or_insert(now_ms);
            if now_ms - started < RELOAD_GUARD_MAX_MS {
                out.protect_reload = true;
            } else {
                self.reload_since = None;
                out.expired_guard.get_or_insert(ProtectedNativeKind::Reload);
            }
        } else {
            self.reload_since = None;
        }

        // 4. Dual-side native swimming protection (releases immediately if remote leaves water or gap grows).
        if i.mask.swim
            && (i.sender_flags & pflag::SWIMMING != 0)
            && i.standin_swimming
            && walk::swim_engine_owns(i.standin_pos, i.remote_pos)
        {
            out.protect_swim = true;
        }

        // 5. Already-started native climb/vault/ladder protection (bounded expiry).
        if i.standin_climbing && (i.sender_flags & (pflag::DEAD | pflag::RAGDOLL | pflag::IN_VEHICLE) == 0) {
            let started = *self.climb_since.get_or_insert(now_ms);
            if now_ms - started < CLIMB_GUARD_MAX_MS {
                out.protect_climb = true;
            } else {
                self.climb_since = None;
                out.expired_guard.get_or_insert(ProtectedNativeKind::ClimbOrVault);
            }
        } else {
            self.climb_since = None;
        }

        out.active_guard = if out.protect_reload {
            Some(ProtectedNativeKind::Reload)
        } else if out.protect_melee_strike {
            Some(ProtectedNativeKind::MeleeStrike)
        } else if out.hold_activity {
            Some(ProtectedNativeKind::ActivityHandover)
        } else if out.protect_climb {
            Some(ProtectedNativeKind::ClimbOrVault)
        } else if out.protect_swim {
            Some(ProtectedNativeKind::Swim)
        } else {
            None
        };
        out
    }
}

// ============================================================================
// 3. Receiver-Side Reconciler + Transition-Preserving Playback Actuation
// ============================================================================

/// Source of remote animation data fed to [`LayeredAnimController::step`].
#[derive(Debug, Clone, Copy)]
pub enum RemoteAnimSource<'a> {
    /// Real Option B compact snapshot produced by the remote peer's `SenderAnimTracker`
    /// (carrying true concurrent hashes, monotonic `instance_id`, `elapsed_ms`, and `recent_edges`).
    WireSnapshot {
        pkt_num: Option<u32>,
        est_one_way_ms: u16,
        snapshot: &'a AnimLayerSnapshot,
    },
    /// Option A / Beta.1 peer fallback: synthesizes `AnimLayerSnapshot` from Beta.1 slot fields.
    Beta1Fallback {
        slot_time_ms: u32,
        est_one_way_ms: u16,
    },
}

/// Concrete melee swing trigger emitted by [`PlaybackActuation`] from `ReceiverAnimReconciler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeleeTrigger {
    pub instance_id: u16,
    pub action_hash: u32,
    pub is_reentry: bool,
}

/// Climb/vault/ladder subtype resolved from `directives.full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClimbDirective {
    Climb,
    Vault,
    Ladder,
}

/// Complete batch of transitions drained from `ReceiverAnimReconciler` on one frame so
/// rapid switches and expiry cancellations NEVER drop a follow-up `Start` / `AdoptHold`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayerTransitionBatch {
    /// Effective directive per layer after draining terminal transitions cleanly.
    pub effective: LayerDirectives,
    /// Fresh `Start` or `AdoptHold` observed on each layer this frame (never overwritten by `Keep`/`End`).
    pub started: [Option<ActionRecord>; LAYER_COUNT],
    /// Graceful `End` observed on each layer this frame.
    pub ended: [Option<ActionRecord>; LAYER_COUNT],
    /// Abrupt `Cancel` or coast-expiry cancellation observed on each layer this frame.
    pub cancelled: [Option<ActionRecord>; LAYER_COUNT],
}

/// Direct native playback actuation commands derived from `ReceiverAnimReconciler` + `NativeTaskGuard`.
///
/// Consumed by `win/game.rs` so Beta.2 genuinely drives stand-in playback (brief edges,
/// simultaneous hashes, back-to-back melee re-entry, reload triggers, clean cancellations),
/// not just telemetry!
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlaybackActuation {
    /// True when driven by a validated Option B `WireSnapshot` (false in Beta.1 fallback / Option A).
    pub wire_mode: bool,
    /// Explicit crouch stance override from `StanceModifier` (`Crouch` / `Cover`).
    pub want_crouch_override: Option<bool>,
    /// Dedicated orthogonal movement clipset hash (`StanceModifier::Clipset`, never blanked by melee/scenario).
    pub effective_clipset_hash: u32,
    /// Explicitly reset any applied movement clipset (`ResetPedMovementClipset`) because the
    /// remote clipset was cancelled, ended, or invalidated when the slot disappeared.
    pub clear_clipset: bool,
    /// Rising-edge reload trigger (including brief `Reload` recovered from `recent_edges`).
    pub trigger_reload: bool,
    /// Bounded expiry / abrupt cancellation of reload (releases `ReloadMirror` cleanly).
    pub cancel_reload: bool,
    /// Dedicated weapon hash associated with an active/triggered `UpperBodyAction::Reload`.
    pub reload_weapon_hash: u32,
    /// Hold upper-body aim/fire posture (including brief `FireBurst` recovered from `recent_edges`).
    pub hold_aim_posture: bool,
    /// Suppress `Aim` re-tasking while `Reload` directive or native reload guard is active.
    pub suppress_aim_for_reload: bool,
    /// Rising-edge jump trigger (including brief `< 150 ms` `Jump` recovered from `recent_edges`).
    pub trigger_jump: bool,
    /// Exact monotonic `instance_id` of a fresh `Jump` start (prevents double-jump activation
    /// when `pflag::JUMPING` overlaps or flickers alongside an Option B `WireSnapshot`).
    pub trigger_jump_id: Option<u16>,
    /// True while Option B considers `FullBodyAction::Jump` active (`Start`/`Keep`/`AdoptHold`).
    pub jump_active_from_wire: bool,
    /// True on peer reconnect, epoch reset, or slot invalidation so `JumpController` clears
    /// cached wire `instance_id` deduplication before the peer's next jump.
    pub reset_jump_dedup: bool,
    /// Rising-edge or re-entry melee trigger with exact `instance_id` and dedicated `full_hash`.
    pub trigger_melee: Option<MeleeTrigger>,
    /// Bounded expiry / abrupt cancellation of melee (releases `MeleeSwingWatch` cleanly).
    pub cancel_melee: bool,
    /// Dedicated scenario hash from `FullBodyAction::Scenario` (`Start` / `AdoptHold` / `Keep`).
    pub scenario_hash_override: Option<u32>,
    /// Scenario ended normally (`LayerCommand::End`) -> use normal exit choreography.
    pub end_scenario_normal: bool,
    /// Scenario was abruptly cancelled (`LayerCommand::Cancel`) -> skip slow exit choreography.
    pub abrupt_cancel_scenario: bool,
    /// Active climb/vault/ladder directive (including brief `Vault` recovered from `recent_edges`).
    pub trigger_climb: Option<ClimbDirective>,
    /// Freeze timers cleanly while remote peer is paused.
    pub paused_frozen: bool,
}

/// Complete per-tick observation fed to [`LayeredAnimController::step`].
#[derive(Debug, Clone, Copy)]
pub struct LayeredStepInput<'a> {
    pub on_foot: OnFootInput,
    pub guard_in: NativeGuardInput<'a>,
    /// Real Option B wire snapshot OR Option A / Beta.1 fallback metadata.
    pub source: RemoteAnimSource<'a>,
    pub weapon_hash: u32,
    pub scenario_hash: u32,
    pub cached_crouch_clipset: u32,
    pub remote_moving: bool,
    pub remote_firing: bool,
    pub paused: bool,
}

/// Per-tick layered orchestration output returned by [`LayeredAnimController::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayeredStepOutput {
    /// Single-owner primary on-foot mode decision (always consistent with Beta.1 `OnFootMode`).
    pub decision: ModeDecision,
    /// Per-layer effective directives from `coop_proto::anim::ReceiverAnimReconciler`.
    pub directives: LayerDirectives,
    /// Complete transition batch drained this frame (zero lost transitions on expiry/switch).
    pub transitions: LayerTransitionBatch,
    /// Direct native playback commands consumed by stand-in executors.
    pub actuation: PlaybackActuation,
    /// Generalized native-task protection decision.
    pub guard: NativeGuardDecision,
    /// Last ingest outcome (`None` on blackout/no-new-packet tick or Beta.1 fallback).
    pub ingest_outcome: Option<IngestOutcome>,
    /// Effective orthogonal `StanceModifier` clipset hash (convenience mirror of `actuation.effective_clipset_hash`).
    pub effective_clipset_hash: u32,
    /// Convenience mirror of `actuation.abrupt_cancel_scenario`.
    pub abrupt_cancel_scenario: bool,
    /// Convenience mirror of `actuation.suppress_aim_for_reload`.
    pub suppress_aim_for_reload: bool,
    /// True when running in Beta.1 fallback mode (`LARP_COOP_ANIM_V2=0` or Beta.1-only snapshot).
    pub beta1_fallback_active: bool,
}

/// Unified Beta.2 native layered animation controller for one stand-in.
///
/// Consumes real Option B [`AnimLayerSnapshot`] frames (or falls back cleanly to Beta.1
/// slot synthesis when no wire snapshot is present), drains transitions without dropping
/// expiry edges, and routes identically through Beta.1 [`PedAnimArbiter`] when disabled
/// (`LARP_COOP_ANIM_V2=0`).
#[derive(Debug, Clone)]
pub struct LayeredAnimController {
    fallback_tracker: SenderAnimTracker,
    reconciler: ReceiverAnimReconciler,
    arbiter: PedAnimArbiter,
    guard: NativeTaskGuard,
    last_slot_time_ms: Option<u32>,
    last_wire_epoch_seq: Option<(u32, u32, bool)>,
    fallback_pkt_seq: u32,
    remembered_clipset: u32,
    active_melee_seen: bool,
    active_reload_seen: bool,
    active_clipset_seen: bool,
    in_wire_mode: bool,
}

impl Default for LayeredAnimController {
    fn default() -> Self {
        Self::new(1)
    }
}

impl LayeredAnimController {
    pub fn new(epoch: u32) -> Self {
        Self {
            fallback_tracker: SenderAnimTracker::new(epoch.max(1)),
            reconciler: ReceiverAnimReconciler::new(),
            arbiter: PedAnimArbiter::default(),
            guard: NativeTaskGuard::default(),
            last_slot_time_ms: None,
            last_wire_epoch_seq: None,
            fallback_pkt_seq: 0,
            remembered_clipset: 0,
            active_melee_seen: false,
            active_reload_seen: false,
            active_clipset_seen: false,
            in_wire_mode: false,
        }
    }

    pub const fn mode(&self) -> OnFootMode {
        self.arbiter.mode()
    }

    pub fn reset(&mut self) {
        self.fallback_tracker.reset(1);
        self.reconciler.reset();
        self.arbiter.reset();
        self.guard.reset();
        self.last_slot_time_ms = None;
        self.last_wire_epoch_seq = None;
        self.fallback_pkt_seq = 0;
        self.remembered_clipset = 0;
        self.active_melee_seen = false;
        self.active_reload_seen = false;
        self.active_clipset_seen = false;
        self.in_wire_mode = false;
    }

    /// Evaluates one frame of the native layered animation state machine.
    ///
    /// When `enabled == false` (`LARP_COOP_ANIM_V2=0`), routes straight to Beta.1
    /// [`PedAnimArbiter`] with `beta1_fallback_active = true` and zero behavior drift.
    pub fn step(&mut self, enabled: bool, now_ms: f64, i: &LayeredStepInput<'_>) -> LayeredStepOutput {
        let guard = self.guard.step(now_ms, &i.guard_in);
        if !enabled {
            let decision = self.arbiter.step(&i.on_foot);
            let directives = LayerDirectives { beta1_fallback_active: true, ..LayerDirectives::default() };
            return LayeredStepOutput {
                decision,
                directives,
                transitions: LayerTransitionBatch { effective: directives, ..LayerTransitionBatch::default() },
                actuation: PlaybackActuation::default(),
                guard,
                ingest_outcome: None,
                effective_clipset_hash: 0,
                abrupt_cancel_scenario: false,
                suppress_aim_for_reload: false,
                beta1_fallback_active: true,
            };
        }

        let now_u64 = now_ms.max(0.0) as u64;
        let flags = i.on_foot.flags;
        let move_sub = i.on_foot.move_sub;
        let clipset_blocked =
            flags & (pflag::DEAD | pflag::SWIMMING | pflag::CLIMBING | pflag::SCENARIO | pflag::IN_VEHICLE) != 0;

        // 1. Ingest either real Option B WireSnapshot or Beta.1 fallback synthesis.
        //    Track mode transitions and same-slot reconnections cleanly so disappearing slots
        //    invalidate stale state and reconnecting peers on the same `player_id` never stall.
        let mut invalidated_from_wire = false;
        let mut reset_jump_dedup = false;
        let mut invalidated_had_clipset = false;
        let mut invalidated_had_melee = false;
        let mut invalidated_had_reload = false;
        let (fresh_packet, ingest_outcome, wire_mode) = match i.source {
            RemoteAnimSource::WireSnapshot { pkt_num, est_one_way_ms, snapshot } => {
                // Always validate first so malformed/arbitrary peer snapshots return `DroppedInvalid`.
                if !snapshot.is_well_formed() {
                    (false, Some(IngestOutcome::DroppedInvalid), true)
                } else {
                    if !self.in_wire_mode {
                        // Switching cleanly from Beta.1 fallback into real Option B WireSnapshot.
                        self.reconciler.reset();
                        self.last_wire_epoch_seq = None;
                        self.remembered_clipset = 0;
                        self.in_wire_mode = true;
                    }
                    // Per `qa/ANIM_ABI.md` §3.4: skip redundant ingest when polling an unchanged `(epoch, seq, initial)` slot.
                    let is_init = snapshot.is_initial_snapshot();
                    let already_polled = pkt_num.is_some_and(|seq| self.last_wire_epoch_seq == Some((snapshot.epoch, seq, is_init)));
                    if already_polled {
                        (false, None, true)
                    } else {
                        // Same-slot reconnection detection: if a reconnected peer (e.g. bot/restart)
                        // reuses the same `player_id` and `epoch` with a fresh `INITIAL_SNAPSHOT`
                        // or restarted `seq == 1` after a higher `prev_seq`, reset dedup state cleanly.
                        let same_epoch_reconnect = self.last_wire_epoch_seq.is_some_and(|(prev_ep, prev_seq, _)| {
                            prev_ep == snapshot.epoch
                                && (is_init || pkt_num.is_some_and(|seq| prev_seq >= 2 && seq == 1))
                        });
                        if same_epoch_reconnect {
                            reset_jump_dedup = true;
                            invalidated_had_clipset = self.active_clipset_seen;
                            invalidated_had_melee = self.active_melee_seen;
                            invalidated_had_reload = self.active_reload_seen;
                            self.reconciler.reset();
                            self.last_wire_epoch_seq = None;
                            self.remembered_clipset = 0;
                            self.active_melee_seen = false;
                            self.active_reload_seen = false;
                            self.active_clipset_seen = false;
                        }
                        let outcome = self.reconciler.ingest(pkt_num, now_u64, est_one_way_ms, snapshot);
                        let accepted = matches!(outcome, IngestOutcome::Accepted | IngestOutcome::EpochReset);
                        if accepted {
                            if let Some(seq) = pkt_num {
                                self.last_wire_epoch_seq = Some((snapshot.epoch, seq, is_init));
                            }
                            if outcome == IngestOutcome::EpochReset {
                                reset_jump_dedup = true;
                                if self.active_clipset_seen {
                                    invalidated_had_clipset = true;
                                }
                            }
                            if let Some(st_rec) = snapshot.active[AnimLayer::StanceModifier.index()]
                                && st_rec.kind == ActionKind::Clipset
                                && st_rec.param_hash != 0
                            {
                                self.remembered_clipset = st_rec.param_hash;
                            } else {
                                self.remembered_clipset = 0;
                            }
                        }
                        (accepted, Some(outcome), true)
                    }
                }
            }
            RemoteAnimSource::Beta1Fallback { slot_time_ms, est_one_way_ms } => {
                // Invalidation on disappearance: if the peer's Option B `RemoteAnimSlot` vanished,
                // became invalid (`valid == 0`), or timed out, reset reconciler & stale caches at once
                // so Fallback A never gets rejected by the old wire `last_pkt_num` or stale clipsets.
                if self.in_wire_mode {
                    invalidated_from_wire = true;
                    reset_jump_dedup = true;
                    invalidated_had_clipset = self.active_clipset_seen;
                    invalidated_had_melee = self.active_melee_seen;
                    invalidated_had_reload = self.active_reload_seen;
                    self.in_wire_mode = false;
                    self.reconciler.reset();
                    self.fallback_tracker.reset(1);
                    self.last_wire_epoch_seq = None;
                    self.last_slot_time_ms = None;
                    self.fallback_pkt_seq = 0;
                    self.remembered_clipset = 0;
                    self.active_melee_seen = false;
                    self.active_reload_seen = false;
                    self.active_clipset_seen = false;
                }
                // Track orthogonal movement clipset across transient `pflag::MELEE` ticks where
                // Option A's single `scenario_hash` slot is temporarily borrowed by melee action hash.
                if clipset_blocked {
                    self.remembered_clipset = 0;
                } else if move_sub & mflag::CLIPSET != 0 && flags & pflag::HASH_CARRIERS == 0 && i.scenario_hash != 0 {
                    self.remembered_clipset = i.scenario_hash;
                } else if flags & pflag::HASH_CARRIERS == 0 {
                    if flags & pflag::CROUCH != 0 && i.cached_crouch_clipset != 0 {
                        self.remembered_clipset = i.cached_crouch_clipset;
                    } else {
                        self.remembered_clipset = 0;
                    }
                }

                let fresh = self.last_slot_time_ms.is_none_or(|prev| prev != slot_time_ms) || i.paused;
                let outcome = if fresh {
                    self.last_slot_time_ms = Some(slot_time_ms);
                    self.fallback_pkt_seq = self.fallback_pkt_seq.wrapping_add(1).max(1);
                    let mut st = PlayerState {
                        flags,
                        move_sub,
                        weapon_hash: i.weapon_hash,
                        scenario_hash: i.scenario_hash,
                        move_speed: if i.remote_moving { 2.0 } else { 0.0 },
                        tasks: TaskSig::from_ids(i.guard_in.sender_tasks.iter().copied()),
                        ..PlayerState::default()
                    };
                    if i.paused {
                        st.flags |= pflag::PAUSED;
                    }
                    let prev_shots = if i.remote_firing { Some(1) } else { Some(0) };
                    if i.remote_firing {
                        st.shots = 2;
                    }
                    let mut obs = LocalAnimObservation::from_beta1_player_state(&st, prev_shots);
                    if obs.stance_kind == ActionKind::None && self.remembered_clipset != 0 && !clipset_blocked {
                        obs.stance_kind = ActionKind::Clipset;
                        obs.stance_hash = self.remembered_clipset;
                    }
                    let snap = self.fallback_tracker.step(now_u64, &obs);
                    Some(self.reconciler.ingest(Some(self.fallback_pkt_seq), now_u64, est_one_way_ms, &snap))
                } else {
                    None
                };
                (fresh, outcome, false)
            }
        };

        // 2. Drain transitions from `ReceiverAnimReconciler` without losing follow-up starts on expiry/switch.
        let transitions = drain_reconciler_transitions(&mut self.reconciler, now_u64);
        let directives = transitions.effective;

        // 3. Derive concrete PlaybackActuation commands across all 4 layers.
        let mut actuation = PlaybackActuation {
            wire_mode,
            reset_jump_dedup,
            paused_frozen: directives.paused,
            ..PlaybackActuation::default()
        };

        // Layer 1 (StanceModifier): crouch / cover / dedicated clipset hash (never blanked by melee/scenario,
        // and explicitly cleared when cancelled, ended, blocked, or invalidated — never resurrected during melee!).
        let stance_idx = AnimLayer::StanceModifier.index();
        let stance_started = transitions.started[stance_idx];
        let stance_active = active_record(directives.stance).or(stance_started);
        let stance_cancelled_or_ended = transitions.cancelled[stance_idx].is_some_and(|r| r.kind == ActionKind::Clipset)
            || transitions.ended[stance_idx].is_some_and(|r| r.kind == ActionKind::Clipset);
        let has_active_clipset = matches!(stance_active, Some(rec) if rec.kind == ActionKind::Clipset && rec.param_hash != 0 && !clipset_blocked);
        if (stance_cancelled_or_ended || invalidated_had_clipset || (clipset_blocked && self.active_clipset_seen))
            && !has_active_clipset
        {
            self.remembered_clipset = 0;
            actuation.clear_clipset = true;
        }
        if let Some(rec) = stance_active {
            match rec.kind {
                ActionKind::Clipset if !clipset_blocked && rec.param_hash != 0 => {
                    actuation.effective_clipset_hash = rec.param_hash;
                }
                ActionKind::Crouch | ActionKind::Cover if !clipset_blocked => {
                    actuation.want_crouch_override = Some(true);
                    if self.active_clipset_seen {
                        actuation.clear_clipset = true;
                    }
                }
                _ => {}
            }
        } else if !wire_mode
            && !stance_cancelled_or_ended
            && !invalidated_from_wire
            && !clipset_blocked
            && (flags & pflag::MELEE != 0)
            && self.remembered_clipset != 0
        {
            // Option A only: bridge single-hash `scenario_hash` multiplexing across brief melee swings.
            actuation.effective_clipset_hash = self.remembered_clipset;
        }
        if wire_mode
            && (transitions.ended[stance_idx].is_some_and(|r| matches!(r.kind, ActionKind::Crouch | ActionKind::Cover))
                || transitions.cancelled[stance_idx].is_some_and(|r| matches!(r.kind, ActionKind::Crouch | ActionKind::Cover)))
            && stance_active.is_none()
        {
            actuation.want_crouch_override = Some(false);
        }
        self.active_clipset_seen = actuation.effective_clipset_hash != 0;

        // Layer 2 (UpperBodyAction): Reload trigger/expiry, FireBurst posture, Aim.
        let upper_started = transitions.started[AnimLayer::UpperBodyAction.index()];
        let upper_active = active_record(directives.upper).or(upper_started);
        let upper_cancelled = transitions.cancelled[AnimLayer::UpperBodyAction.index()];
        let upper_ended = transitions.ended[AnimLayer::UpperBodyAction.index()];
        if let Some(rec) = upper_started {
            match rec.kind {
                ActionKind::Reload => {
                    actuation.trigger_reload = true;
                    actuation.reload_weapon_hash = rec.param_hash;
                }
                ActionKind::FireBurst | ActionKind::Aim => {
                    actuation.hold_aim_posture = true;
                }
                _ => {}
            }
        }
        if let Some(rec) = upper_active {
            match rec.kind {
                ActionKind::Reload => {
                    actuation.suppress_aim_for_reload = true;
                    if actuation.reload_weapon_hash == 0 {
                        actuation.reload_weapon_hash = rec.param_hash;
                    }
                }
                ActionKind::FireBurst | ActionKind::Aim => {
                    actuation.hold_aim_posture = true;
                }
                _ => {}
            }
        }
        if guard.protect_reload {
            actuation.suppress_aim_for_reload = true;
        }
        if !actuation.trigger_reload
            && (upper_cancelled.is_some_and(|r| r.kind == ActionKind::Reload)
                || invalidated_had_reload
                || (wire_mode && upper_ended.is_some_and(|r| r.kind == ActionKind::Reload)))
            && !matches!(upper_active.map(|r| r.kind), Some(ActionKind::Reload))
        {
            actuation.cancel_reload = true;
        }
        self.active_reload_seen = matches!(upper_active.map(|r| r.kind), Some(ActionKind::Reload));

        // Layer 3 (FullBodyAction): Jump (with exact instance_id), MeleeSwing, Scenario, Climb/Vault/Ladder.
        let full_started = transitions.started[AnimLayer::FullBodyAction.index()];
        let full_active = active_record(directives.full).or(full_started);
        let full_ended = transitions.ended[AnimLayer::FullBodyAction.index()];
        let full_cancelled = transitions.cancelled[AnimLayer::FullBodyAction.index()];

        if let Some(rec) = full_started {
            match rec.kind {
                ActionKind::Jump => {
                    actuation.trigger_jump = true;
                    actuation.trigger_jump_id = Some(rec.instance_id);
                }
                ActionKind::MeleeSwing => {
                    let is_reentry = self.active_melee_seen
                        || full_ended.is_some_and(|r| r.kind == ActionKind::MeleeSwing)
                        || full_cancelled.is_some_and(|r| r.kind == ActionKind::MeleeSwing);
                    actuation.trigger_melee = Some(MeleeTrigger {
                        instance_id: rec.instance_id,
                        action_hash: rec.param_hash,
                        is_reentry,
                    });
                }
                ActionKind::Scenario => {
                    actuation.scenario_hash_override = Some(rec.param_hash);
                }
                ActionKind::Climb => actuation.trigger_climb = Some(ClimbDirective::Climb),
                ActionKind::Vault => actuation.trigger_climb = Some(ClimbDirective::Vault),
                ActionKind::Ladder => actuation.trigger_climb = Some(ClimbDirective::Ladder),
                _ => {}
            }
        }
        if let Some(rec) = full_active {
            match rec.kind {
                ActionKind::Jump => {
                    actuation.jump_active_from_wire = wire_mode;
                }
                ActionKind::Scenario => {
                    actuation.scenario_hash_override.get_or_insert(rec.param_hash);
                }
                ActionKind::Climb => {
                    actuation.trigger_climb.get_or_insert(ClimbDirective::Climb);
                }
                ActionKind::Vault => {
                    actuation.trigger_climb.get_or_insert(ClimbDirective::Vault);
                }
                ActionKind::Ladder => {
                    actuation.trigger_climb.get_or_insert(ClimbDirective::Ladder);
                }
                _ => {}
            }
        }
        if full_cancelled.is_some_and(|r| r.kind == ActionKind::Scenario) {
            actuation.abrupt_cancel_scenario = true;
        } else if full_ended.is_some_and(|r| r.kind == ActionKind::Scenario)
            && !matches!(full_active.map(|r| r.kind), Some(ActionKind::Scenario))
        {
            actuation.end_scenario_normal = true;
        }
        if (full_cancelled.is_some_and(|r| r.kind == ActionKind::MeleeSwing) || invalidated_had_melee)
            && actuation.trigger_melee.is_none()
        {
            actuation.cancel_melee = true;
        }
        self.active_melee_seen = matches!(full_active.map(|r| r.kind), Some(ActionKind::MeleeSwing));

        // 4. Project conflict-resolved, expiry-aware actuation onto OnFootInput for the single-owner arbiter.
        let mut adjusted = i.on_foot;

        // Bounded finite-action coast expiration: strip stale remote bits when a finite action
        // expired or cancelled cleanly (and no new start replaced it).
        if !directives.paused {
            if wire_mode && !actuation.trigger_jump && !actuation.jump_active_from_wire {
                adjusted.flags &= !pflag::JUMPING;
            }
            let expired_or_idle_full = (!fresh_packet && !directives.full.is_active() && full_started.is_none())
                || (full_cancelled.is_some() && full_started.is_none());
            if expired_or_idle_full {
                if full_cancelled.is_some_and(|r| r.kind == ActionKind::Jump) || (!fresh_packet && !directives.full.is_active()) {
                    adjusted.flags &= !pflag::JUMPING;
                }
                if actuation.cancel_melee || (!fresh_packet && !directives.full.is_active()) {
                    adjusted.flags &= !pflag::MELEE;
                }
                if full_cancelled.is_some_and(|r| matches!(r.kind, ActionKind::Vault | ActionKind::Climb | ActionKind::Ladder))
                    || (!fresh_packet && !directives.full.is_active() && adjusted.move_sub & mflag::VAULTING != 0)
                {
                    adjusted.flags &= !pflag::CLIMBING;
                }
            }
            let reload_expired = actuation.cancel_reload
                || (!fresh_packet && !matches!(upper_active.map(|r| r.kind), Some(ActionKind::Reload)));
            if reload_expired && !guard.protect_reload {
                adjusted.reloading = i.guard_in.standin_reloading;
            }
        }

        // Actuate recovered/live directives from `ReceiverAnimReconciler` (including brief edges!).
        if actuation.trigger_jump {
            adjusted.flags |= pflag::JUMPING;
        }
        if actuation.trigger_melee.is_some() {
            adjusted.flags |= pflag::MELEE;
        }
        if let Some(climb) = actuation.trigger_climb {
            adjusted.flags |= pflag::CLIMBING;
            match climb {
                ClimbDirective::Ladder => adjusted.move_sub |= mflag::LADDER,
                ClimbDirective::Vault => adjusted.move_sub |= mflag::VAULTING,
                ClimbDirective::Climb => {}
            }
        }
        if actuation.scenario_hash_override.is_some() {
            adjusted.flags |= pflag::SCENARIO;
        }
        if actuation.abrupt_cancel_scenario || actuation.end_scenario_normal {
            adjusted.flags &= !pflag::SCENARIO;
            if actuation.abrupt_cancel_scenario {
                adjusted.scenario_active = false;
            }
        }
        if actuation.hold_aim_posture && !actuation.suppress_aim_for_reload {
            adjusted.aim_posture_hold = true;
        }
        if (actuation.trigger_reload || actuation.suppress_aim_for_reload) && adjusted.combat_on && !adjusted.want_in_vehicle {
            adjusted.reloading = true;
        }
        if actuation.want_crouch_override == Some(true) {
            adjusted.flags |= pflag::CROUCH;
        }

        // Generalized NativeTaskGuard protections (bounded expiry).
        if guard.hold_activity && !adjusted.want_in_vehicle && !adjusted.on_deck && !actuation.abrupt_cancel_scenario {
            adjusted.scenario_active = true;
        }
        if guard.protect_climb && adjusted.climb_sync_on && !adjusted.on_deck {
            adjusted.climb_holding = true;
        }

        let decision = self.arbiter.step(&adjusted);
        let beta1_fallback_active = directives.beta1_fallback_active && !wire_mode;

        LayeredStepOutput {
            decision,
            directives,
            transitions,
            actuation,
            guard,
            ingest_outcome,
            effective_clipset_hash: actuation.effective_clipset_hash,
            abrupt_cancel_scenario: actuation.abrupt_cancel_scenario,
            suppress_aim_for_reload: actuation.suppress_aim_for_reload,
            beta1_fallback_active,
        }
    }
}

/// Drains one tick from `ReceiverAnimReconciler`, running at most one zero-dt follow-up
/// micro-step whenever any layer emitted a terminal `End`/`Cancel` so a fresh `Start` or
/// `AdoptHold` queued directly behind an expiry/switch is NEVER lost or delayed.
fn drain_reconciler_transitions(reconciler: &mut ReceiverAnimReconciler, now_u64: u64) -> LayerTransitionBatch {
    let d0 = reconciler.step(now_u64);
    let mut batch = LayerTransitionBatch {
        effective: d0,
        ..LayerTransitionBatch::default()
    };
    let mut any_terminal = false;
    for layer in AnimLayer::ALL {
        let idx = layer.index();
        match d0.for_layer(layer) {
            LayerCommand::Start(r) | LayerCommand::AdoptHold(r) => batch.started[idx] = Some(r),
            LayerCommand::End(r) => {
                batch.ended[idx] = Some(r);
                any_terminal = true;
            }
            LayerCommand::Cancel(r) => {
                batch.cancelled[idx] = Some(r);
                any_terminal = true;
            }
            LayerCommand::Keep(_) | LayerCommand::Idle => {}
        }
    }

    if !any_terminal {
        return batch;
    }

    // One zero-dt follow-up micro-step to surface any `Start`/`AdoptHold` waiting behind `End`/`Cancel`.
    let d1 = reconciler.step(now_u64);
    let mut merged = [LayerCommand::Idle; LAYER_COUNT];
    for layer in AnimLayer::ALL {
        let idx = layer.index();
        let c0 = d0.for_layer(layer);
        let c1 = d1.for_layer(layer);
        match c1 {
            LayerCommand::Start(r) | LayerCommand::AdoptHold(r) => {
                if batch.started[idx].is_none() {
                    batch.started[idx] = Some(r);
                }
            }
            LayerCommand::End(r) => {
                batch.ended[idx].get_or_insert(r);
            }
            LayerCommand::Cancel(r) => {
                batch.cancelled[idx].get_or_insert(r);
            }
            LayerCommand::Keep(_) | LayerCommand::Idle => {}
        }
        // Preserve freshly emitted Start/AdoptHold over Keep/End, and preserve terminal Cancel/End over Idle.
        merged[idx] = match (c0, c1) {
            (LayerCommand::Start(r), _) => LayerCommand::Start(r),
            (LayerCommand::AdoptHold(r), _) => LayerCommand::AdoptHold(r),
            (_, LayerCommand::Start(r)) => LayerCommand::Start(r),
            (_, LayerCommand::AdoptHold(r)) => LayerCommand::AdoptHold(r),
            (LayerCommand::Cancel(r), LayerCommand::Idle) => LayerCommand::Cancel(r),
            (LayerCommand::End(r), LayerCommand::Idle) => LayerCommand::End(r),
            (_, other) => other,
        };
    }

    batch.effective = LayerDirectives {
        base: merged[AnimLayer::BaseLocomotion.index()],
        stance: merged[AnimLayer::StanceModifier.index()],
        upper: merged[AnimLayer::UpperBodyAction.index()],
        full: merged[AnimLayer::FullBodyAction.index()],
        paused: d1.paused,
        beta1_fallback_active: d1.beta1_fallback_active,
    };
    batch
}

const fn active_record(cmd: LayerCommand) -> Option<ActionRecord> {
    match cmd {
        LayerCommand::Start(r) | LayerCommand::AdoptHold(r) | LayerCommand::Keep(r) => Some(r),
        LayerCommand::Idle | LayerCommand::End(_) | LayerCommand::Cancel(_) => None,
    }
}

// ============================================================================
// 4. IPC v26 (`LARPC26`) Pure Conversion Helpers (Zero Arbitrary Commands)
// ============================================================================

const fn record_to_ipc_action(rec: ActionRecord) -> AnimActionSlot {
    let flags = if rec.param_hash != 0 {
        rec.flags | anim_flag::HAS_PARAM
    } else {
        rec.flags & !anim_flag::HAS_PARAM
    };
    AnimActionSlot {
        layer: rec.layer as u8,
        kind: rec.kind as u8,
        phase: rec.phase as u8,
        flags,
        instance_id: rec.instance_id,
        elapsed_ms: rec.elapsed_ms,
        param_hash: rec.param_hash,
    }
}

fn ipc_action_to_record(slot: &AnimActionSlot) -> Option<ActionRecord> {
    let layer = AnimLayer::from_u8(slot.layer)?;
    let kind = ActionKind::from_u8(slot.kind)?;
    let phase = ActionPhase::from_u8(slot.phase)?;
    let rec = ActionRecord {
        layer,
        kind,
        instance_id: slot.instance_id,
        phase,
        elapsed_ms: slot.elapsed_ms,
        param_hash: slot.param_hash,
        flags: slot.flags,
    };
    rec.is_well_formed().then_some(rec)
}

/// Converts a verified local [`AnimLayerSnapshot`] into an IPC v26 [`LocalAnimSlot`].
///
/// Returns an invalid (`valid == 0`, Fallback A) slot if `snap` is not well-formed.
pub fn snapshot_to_local_ipc_slot(snap: &AnimLayerSnapshot, time_ms: u32, seq: u32) -> LocalAnimSlot {
    if !snap.is_well_formed() {
        return LocalAnimSlot::default();
    }
    let mut out = LocalAnimSlot {
        valid: 1,
        snap_flags: snap.flags,
        active_len: 0,
        edge_len: 0,
        epoch: snap.epoch,
        time_ms,
        seq,
        active: [AnimActionSlot::default(); MAX_ANIM_LAYERS],
        edges: [AnimActionSlot::default(); MAX_ANIM_EDGES],
        _reserved: [0; 16],
    };
    let mut a_len = 0usize;
    for rec in snap.active.iter().flatten() {
        if a_len < MAX_ANIM_LAYERS {
            out.active[a_len] = record_to_ipc_action(*rec);
            a_len += 1;
        }
    }
    out.active_len = a_len as u8;
    let mut e_len = 0usize;
    for edge in &snap.recent_edges {
        if e_len < MAX_ANIM_EDGES {
            out.edges[e_len] = record_to_ipc_action(*edge);
            e_len += 1;
        }
    }
    out.edge_len = e_len as u8;
    out
}

/// Strictly validates and decodes one IPC v26 [`RemoteAnimSlot`] into an [`AnimLayerSnapshot`].
///
/// Rejects unknown `ActionKind`s, layer/kind mismatches, duplicate layers, invalid flags,
/// zero `instance_id`/`epoch`, or non-`Active` entries in `active` (`None` -> safe Fallback A).
pub fn remote_ipc_slot_to_snapshot(slot: &RemoteAnimSlot) -> Option<AnimLayerSnapshot> {
    if !slot.is_valid() {
        return None;
    }
    let mut active = [None; LAYER_COUNT];
    for raw in slot.active_slice() {
        let rec = ipc_action_to_record(raw)?;
        if rec.phase != ActionPhase::Active || active[rec.layer.index()].is_some() {
            return None;
        }
        active[rec.layer.index()] = Some(rec);
    }
    let mut recent_edges = Vec::with_capacity(usize::from(slot.edge_len));
    for raw in slot.edge_slice() {
        recent_edges.push(ipc_action_to_record(raw)?);
    }
    let snap = AnimLayerSnapshot {
        epoch: slot.epoch,
        flags: slot.snap_flags,
        active,
        recent_edges,
    };
    snap.is_well_formed().then_some(snap)
}

/// Finds the valid, non-stale [`RemoteAnimSlot`] matching `player_id` in an IPC v26 [`RemoteAnimTable`].
///
/// Unpaused slots older than [`REMOTE_ANIM_STALE_MS`] (`5_000 ms`) are treated as vanished so
/// the receiver invalidates stale Option B state and falls back cleanly.
pub fn find_remote_anim_slot(table: &RemoteAnimTable, player_id: u8) -> Option<&RemoteAnimSlot> {
    if player_id == 0 {
        return None;
    }
    table.slots.iter().find(|s| {
        s.active_peer != 0
            && s.player_id == player_id
            && s.is_valid()
            && (s.snap_flags & snap_flag::PAUSED != 0 || s.age_ms < REMOTE_ANIM_STALE_MS)
    })
}

#[cfg(test)]
mod tests {
    use coop_proto::anim::{ActionPhase, anim_flag, encode_anim_snapshot, snap_flag};

    use super::*;
    use crate::combat::MeleeSwingWatch;
    use crate::ped_anim::{ClipsetAction, ClipsetSync};
    use crate::task_mirror::{ReloadMirror, ReloadStep};
    use crate::walk::MoveGuard;

    fn empty_snap(epoch: u32) -> AnimLayerSnapshot {
        AnimLayerSnapshot { epoch, ..AnimLayerSnapshot::default() }
    }

    fn base_input<'a>(flags: u16, slot_time_ms: u32, sender_tasks: &'a [u16], standin_tasks: &'a [u16]) -> LayeredStepInput<'a> {
        LayeredStepInput {
            on_foot: OnFootInput {
                flags,
                combat_on: true,
                climb_sync_on: true,
                aim_armed_ready: true,
                aim_in_range: true,
                melee_in_range: true,
                ..OnFootInput::default()
            },
            guard_in: NativeGuardInput {
                mask: HandsOffMask::default(),
                sender_flags: flags,
                sender_tasks,
                standin_tasks,
                standin_reloading: false,
                standin_swimming: false,
                standin_climbing: false,
                standin_pos: [0.0, 0.0, 0.0],
                remote_pos: [0.5, 0.0, 0.0],
                remote_speed: 0.0,
                scenario_was_active: false,
                reload_mirror_holding: false,
            },
            source: RemoteAnimSource::Beta1Fallback { slot_time_ms, est_one_way_ms: 40 },
            weapon_hash: 0x362c_337e,
            scenario_hash: 0,
            cached_crouch_clipset: 0,
            remote_moving: false,
            remote_firing: false,
            paused: false,
        }
    }

    fn wire_input<'a>(
        flags: u16,
        pkt_num: u32,
        est_one_way_ms: u16,
        snapshot: &'a AnimLayerSnapshot,
        sender_tasks: &'a [u16],
        standin_tasks: &'a [u16],
    ) -> LayeredStepInput<'a> {
        let mut inp = base_input(flags, pkt_num * 20, sender_tasks, standin_tasks);
        inp.source = RemoteAnimSource::WireSnapshot { pkt_num: Some(pkt_num), est_one_way_ms, snapshot };
        inp
    }

    #[test]
    fn beta1_fallback_matches_ped_anim_arbiter_identically_across_modes() {
        let mut ctrl = LayeredAnimController::default();
        let mut raw = PedAnimArbiter::default();
        let cases = [
            0u16,
            pflag::AIM,
            pflag::MELEE,
            pflag::SCENARIO,
            pflag::JUMPING,
            pflag::SWIMMING,
            pflag::CLIMBING,
            pflag::RAGDOLL,
            pflag::DEAD,
        ];
        for (idx, flags) in cases.into_iter().enumerate() {
            let inp = base_input(flags, (idx as u32 + 1) * 50, &[0x010], &[0x108]);
            let out = ctrl.step(false, (idx as f64 + 1.0) * 50.0, &inp);
            let expected = raw.step(&inp.on_foot);
            assert!(out.beta1_fallback_active);
            assert_eq!(out.decision, expected, "mismatch for flags={flags:#x}");
        }
    }

    #[test]
    fn local_producer_captures_all_four_layers_with_separate_hashes_and_fits_wire_budget() {
        let mut prod = LocalAnimProducer::new(7);
        let sample = LocalNativeSample {
            moving: true,
            live_clipset: 0x1122_3344,
            weapon_hash: 0x362c_337e,
            reloading: true,
            melee_active: true,
            live_melee_hash: 0x22f2_c915,
            tasks: &[0x010, 0x154, 0x089, 0x08b],
            ..LocalNativeSample::default()
        };
        let (obs, snap) = prod.step(100.0, &sample);
        assert_eq!(obs.base_kind, ActionKind::Move);
        assert_eq!(obs.stance_kind, ActionKind::Clipset);
        assert_eq!(obs.stance_hash, 0x1122_3344, "clipset must NEVER be blanked by concurrent melee");
        assert_eq!(obs.upper_kind, ActionKind::Reload);
        assert_eq!(obs.upper_hash, 0x362c_337e);
        assert_eq!(obs.full_kind, ActionKind::MeleeSwing);
        assert_eq!(obs.full_hash, 0x22f2_c915);
        assert!(!obs.beta1_derived);
        assert!(snap.is_well_formed());
        let encoded = encode_anim_snapshot(&snap).expect("compact wire encoding succeeds");
        assert!(encoded.len() <= coop_proto::anim::MAX_ANIM_WIRE_BYTES);
    }

    /// Comparative Test #1 (Beta.1 vs Option B): Simultaneous Clipset + Reload + Melee
    /// with separate hashes — Beta.1 drops the clipset hash under `pflag::MELEE`, while
    /// Option B captures and actuates all concurrent layers cleanly without collisions.
    #[test]
    fn comparative_beta1_vs_option_b_simultaneous_separate_hashes() {
        // Beta.1 ClipsetSync loses non-crouch clipset on a tick where MELEE carries melee hash.
        let mut b1_clip = ClipsetSync::default();
        assert_eq!(b1_clip.step(0, mflag::CLIPSET, 0x1122_3344, 0, true), ClipsetAction::Apply(0x1122_3344));
        assert_eq!(
            b1_clip.step(pflag::MELEE, 0, 0x22f2_c915, 0, true),
            ClipsetAction::Reset,
            "Beta.1 resets clipset when melee reuses scenario_hash"
        );

        // Option B: sender captures Clipset + Aim/Reload + Melee concurrently with separate hashes.
        let mut sender = LocalAnimProducer::new(10);
        let mut receiver = LayeredAnimController::new(10);
        let mut b2_clip = ClipsetSync::default();

        let (_, s1) = sender.step(
            100.0,
            &LocalNativeSample {
                moving: true,
                live_clipset: 0x1122_3344,
                weapon_hash: 0x362c_337e,
                reloading: true,
                tasks: &[0x010, TASK_RELOAD],
                ..LocalNativeSample::default()
            },
        );
        let out1 = receiver.step(true, 140.0, &wire_input(0, 1, 40, &s1, &[0x010, TASK_RELOAD], &[0x108]));
        assert_eq!(out1.actuation.effective_clipset_hash, 0x1122_3344);
        assert!(out1.actuation.trigger_reload);
        assert_eq!(out1.actuation.reload_weapon_hash, 0x362c_337e);
        assert_eq!(
            b2_clip.step_layered(0, 0, 0, 0, out1.actuation.effective_clipset_hash, true),
            ClipsetAction::Apply(0x1122_3344)
        );

        // Next tick: MeleeSwing starts while Clipset stays active -> ZERO hash collision!
        let (_, s2) = sender.step(
            140.0,
            &LocalNativeSample {
                moving: true,
                live_clipset: 0x1122_3344,
                melee_active: true,
                live_melee_hash: 0x22f2_c915,
                tasks: &[0x010, 0x089, 0x08b],
                ..LocalNativeSample::default()
            },
        );
        let out2 = receiver.step(true, 180.0, &wire_input(pflag::MELEE, 2, 40, &s2, &[0x089, 0x08b], &[0x089]));
        assert_eq!(out2.actuation.effective_clipset_hash, 0x1122_3344, "Option B preserves clipset during melee");
        assert_eq!(
            b2_clip.step_layered(pflag::MELEE, 0, 0x22f2_c915, 0, out2.actuation.effective_clipset_hash, true),
            ClipsetAction::None,
            "Clipset stays applied without Reset!"
        );
        assert!(matches!(
            out2.actuation.trigger_melee,
            Some(MeleeTrigger { instance_id, action_hash: 0x22f2_c915, is_reentry: false }) if instance_id != 0
        ));
        assert_eq!(out2.decision.mode, OnFootMode::Melee);
    }

    /// Comparative Test #2 (Beta.1 vs Option B): Brief `< 100 ms` Jump & Reload lost during
    /// UDP packet drop — Beta.1 misses them completely (`0%`), while Option B recovers and
    /// actuates both once via the `320 ms` `recent_edges` trail (`100%`, zero duplicates).
    #[test]
    fn comparative_beta1_vs_option_b_brief_activations_survive_packet_loss() {
        let mut sender = LocalAnimProducer::new(20);
        let mut b2_rx = LayeredAnimController::new(20);
        let mut b1_arbiter = PedAnimArbiter::default();
        let mut b1_reload = ReloadMirror::default();
        let mut b2_reload = ReloadMirror::default();

        // t=100: steady running (delivered).
        let (_, s0) = sender.step(100.0, &LocalNativeSample { moving: true, tasks: &[0x010], ..LocalNativeSample::default() });
        let _ = b2_rx.step(true, 140.0, &wire_input(0, 1, 40, &s0, &[0x010], &[0x108]));

        // t=120..180: brief 60 ms Jump + brief Reload edge occur while packets #2 and #3 are DROPPED!
        let _ = sender.step(
            120.0,
            &LocalNativeSample {
                moving: true,
                jumping: true,
                weapon_hash: 0x362c_337e,
                reloading: true,
                tasks: &[0x010, TASK_RELOAD],
                ..LocalNativeSample::default()
            },
        );
        // t=200: both already finished, packet #4 arrives carrying them in `recent_edges`!
        let (_, s4) = sender.step(200.0, &LocalNativeSample { moving: true, tasks: &[0x010], ..LocalNativeSample::default() });

        // Beta.1 sees only packet #4 (flags == 0, tasks == [0x010]) -> misses BOTH jump and reload!
        let b1_dec = b1_arbiter.step(&OnFootInput { flags: 0, combat_on: true, ..OnFootInput::default() });
        assert_eq!(b1_dec.mode, OnFootMode::Locomotion, "Beta.1 misses brief jump");
        assert_eq!(b1_reload.step(&[0x010], true, 240.0), ReloadStep::None, "Beta.1 misses brief reload");

        // Option B reconciler recovers BOTH brief impulses from `recent_edges` and actuates them once!
        let o4 = b2_rx.step(true, 240.0, &wire_input(0, 4, 40, &s4, &[0x010], &[0x108]));
        assert!(o4.actuation.trigger_jump, "Option B actuates brief recovered Jump");
        assert!(o4.actuation.trigger_reload, "Option B actuates brief recovered Reload");
        assert_eq!(
            b2_reload.step_layered(&[0x010], true, false, o4.actuation.trigger_reload, o4.actuation.cancel_reload, 240.0),
            ReloadStep::Start
        );

        // Next tick with same packet does NOT re-trigger either impulse (0 duplicates).
        let (_, s5) = sender.step(220.0, &LocalNativeSample { moving: true, tasks: &[0x010], ..LocalNativeSample::default() });
        let o5 = b2_rx.step(true, 260.0, &wire_input(0, 5, 40, &s5, &[0x010], &[0x108]));
        assert!(!o5.actuation.trigger_jump);
        assert!(!o5.actuation.trigger_reload);
    }

    /// Comparative Test #3 (Beta.1 vs Option B): Back-to-back identical-hash melee swings
    /// across a dropped idle gap — Beta.1 misses Swing #2 (`1/2`), while Option B's monotonic
    /// `instance_id` triggers BOTH swings cleanly (`2/2`, zero duplicates) with `is_combo_reentry`.
    #[test]
    fn comparative_beta1_vs_option_b_identical_hash_melee_reentry() {
        let mut sender = LocalAnimProducer::new(30);
        let mut b2_rx = LayeredAnimController::new(30);
        let mut b1_melee = MeleeSwingWatch::default();
        let mut b2_melee = MeleeSwingWatch::default();
        let punch_hash = 0x22f2_c915;

        // Swing #1 at t=1000 ms (delivered).
        let (_, s1) = sender.step(
            1_000.0,
            &LocalNativeSample { melee_active: true, live_melee_hash: punch_hash, tasks: &[0x089, 0x08b], ..LocalNativeSample::default() },
        );
        let o1 = b2_rx.step(true, 1_040.0, &wire_input(pflag::MELEE, 1, 40, &s1, &[0x089, 0x08b], &[]));
        let m1_b1 = b1_melee.step_swing_with_motion(true, punch_hash, true, false, false, false, false, 1_040.0);
        let m1_b2 = b2_melee.step_swing_layered(
            true,
            punch_hash,
            o1.actuation.trigger_melee.map(|t| (t.instance_id, t.action_hash)),
            o1.actuation.cancel_melee,
            true,
            false,
            false,
            false,
            false,
            1_040.0,
        );
        assert!(m1_b1.issue_task && m1_b2.issue_task);

        // t=1200 ms: idle gap between punches (packet DROPPED in transit!).
        let _ = sender.step(1_200.0, &LocalNativeSample { tasks: &[0x010], ..LocalNativeSample::default() });

        // t=1400 ms: Swing #2 with IDENTICAL hash arrives (new instance_id = 2!).
        let (_, s3) = sender.step(
            1_400.0,
            &LocalNativeSample { melee_active: true, live_melee_hash: punch_hash, tasks: &[0x089, 0x08b], ..LocalNativeSample::default() },
        );
        let o3 = b2_rx.step(true, 1_440.0, &wire_input(pflag::MELEE, 3, 40, &s3, &[0x089, 0x08b], &[0x089]));

        // Beta.1 sees continuous melee_flag=true + same hash -> MISSES Swing #2!
        let m2_b1 = b1_melee.step_swing_with_motion(true, punch_hash, true, true, true, false, false, 1_440.0);
        assert!(!m2_b1.issue_task, "Beta.1 misses identical-hash re-entry across dropped gap");

        // Option B receives End(id=1) + Start(id=2) on the same frame and actuates Swing #2 as a combo re-entry!
        assert_eq!(
            o3.actuation.trigger_melee,
            Some(MeleeTrigger { instance_id: 2, action_hash: punch_hash, is_reentry: true })
        );
        let m2_b2 = b2_melee.step_swing_layered(
            true,
            punch_hash,
            o3.actuation.trigger_melee.map(|t| (t.instance_id, t.action_hash)),
            o3.actuation.cancel_melee,
            true,
            false,
            true,
            false,
            false,
            1_440.0,
        );
        assert!(m2_b2.issue_task && m2_b2.is_combo_reentry, "Option B actuates Swing #2 cleanly");
    }

    /// Critical invariant: transitions are NEVER lost on expiry or rapid switch.
    /// Tests BOTH (a) coast-expiry Cancel releasing controller cleanly, and (b) immediate
    /// transition after expiry (`Cancel(old)` followed by `Start(new)`) firing without drop.
    #[test]
    fn expiry_never_loses_cancellation_or_followup_transitions() {
        let mut sender = LocalAnimProducer::new(40);
        let mut rx = LayeredAnimController::new(40);
        let mut melee = MeleeSwingWatch::default();

        // Start MeleeSwing #1 at t=100 ms.
        let (_, s1) = sender.step(
            100.0,
            &LocalNativeSample { melee_active: true, live_melee_hash: 0x22f2_c915, tasks: &[0x089, 0x08b], ..LocalNativeSample::default() },
        );
        let o1 = rx.step(true, 120.0, &wire_input(pflag::MELEE, 1, 20, &s1, &[0x089, 0x08b], &[]));
        let _ = melee.step_swing_layered(
            true,
            0x22f2_c915,
            o1.actuation.trigger_melee.map(|t| (t.instance_id, t.action_hash)),
            false,
            true,
            false,
            true,
            false,
            false,
            120.0,
        );
        assert!(melee.is_active());

        // Blackout for 700 ms (> MeleeSwing coast expiry 500 ms) -> emits Cancel(MeleeSwing #1)!
        let _ = rx.step(true, 130.0, &wire_input(pflag::MELEE, 1, 20, &s1, &[0x089, 0x08b], &[0x089]));
        let o_exp = rx.step(true, 750.0, &wire_input(pflag::MELEE, 1, 20, &s1, &[0x089, 0x08b], &[0x089]));
        assert!(o_exp.transitions.cancelled[AnimLayer::FullBodyAction.index()].is_some());
        assert!(o_exp.actuation.cancel_melee, "expiry emits explicit melee cancel");
        let released = melee.step_swing_layered(false, 0, None, o_exp.actuation.cancel_melee, true, false, true, false, false, 750.0);
        assert!(!released.hold_walk, "expired melee releases stand-in cleanly");

        // Immediately after expiry, sender enters Scenario (packet #2) -> Start(Scenario) fires with zero drop!
        let (_, s2) = sender.step(
            760.0,
            &LocalNativeSample { scenario_active: true, scenario_hash: 0xe6b7_7638, tasks: &[0x072], ..LocalNativeSample::default() },
        );
        let o2 = rx.step(true, 780.0, &wire_input(pflag::SCENARIO, 2, 20, &s2, &[0x072], &[]));
        assert_eq!(o2.actuation.scenario_hash_override, Some(0xe6b7_7638));
        assert_eq!(o2.decision.mode, OnFootMode::Scenario);

        // Sender abruptly cancels Scenario directly into Aim + MeleeSwing #2 on packet #3 ->
        // BOTH `abrupt_cancel_scenario` AND `trigger_melee` fire on the exact same tick!
        let (_, s3) = sender.step(
            820.0,
            &LocalNativeSample {
                melee_active: true,
                live_melee_hash: 0x0af1_f4f2,
                tasks: &[0x089, 0x08b],
                ..LocalNativeSample::default()
            },
        );
        let o3 = rx.step(true, 840.0, &wire_input(pflag::MELEE, 3, 20, &s3, &[0x089, 0x08b], &[0x072]));
        assert!(o3.actuation.abrupt_cancel_scenario, "abrupt scenario cancel preserved");
        assert_eq!(
            o3.actuation.trigger_melee.map(|t| t.action_hash),
            Some(0x0af1_f4f2),
            "follow-up melee start preserved on the same frame"
        );
        assert_eq!(o3.decision.mode, OnFootMode::Melee);
    }

    #[test]
    fn malformed_or_arbitrary_peer_snapshot_is_rejected_safely() {
        let mut rx = LayeredAnimController::new(50);
        // Bogus param_hash on Jump (Jump does not accept arbitrary params -> ill-formed!).
        let mut bad = empty_snap(50);
        bad.active[AnimLayer::FullBodyAction.index()] = Some(ActionRecord {
            layer: AnimLayer::FullBodyAction,
            kind: ActionKind::Jump,
            instance_id: 1,
            phase: ActionPhase::Active,
            elapsed_ms: 10,
            param_hash: 0xDEAD_BEEF,
            flags: anim_flag::HAS_PARAM,
        });
        assert!(!bad.is_well_formed());
        let out = rx.step(true, 100.0, &wire_input(0, 1, 20, &bad, &[], &[]));
        assert_eq!(out.ingest_outcome, Some(IngestOutcome::DroppedInvalid));
        assert!(!out.actuation.trigger_jump);
        assert_eq!(out.decision.mode, OnFootMode::Locomotion);
    }

    #[test]
    fn late_join_adopts_sustained_scenario_and_suppresses_stale_jump() {
        let mut rx = LayeredAnimController::new(60);
        let mut snap = empty_snap(60);
        snap.flags = snap_flag::INITIAL_SNAPSHOT;
        snap.active[AnimLayer::StanceModifier.index()] = Some(ActionRecord {
            layer: AnimLayer::StanceModifier,
            kind: ActionKind::Clipset,
            instance_id: 4,
            phase: ActionPhase::Active,
            elapsed_ms: 4_000,
            param_hash: 0x1122_3344,
            flags: anim_flag::HAS_PARAM,
        });
        snap.active[AnimLayer::FullBodyAction.index()] = Some(ActionRecord {
            layer: AnimLayer::FullBodyAction,
            kind: ActionKind::Scenario,
            instance_id: 5,
            phase: ActionPhase::Active,
            elapsed_ms: 5_000,
            param_hash: 0xe6b7_7638,
            flags: anim_flag::HAS_PARAM,
        });
        let out = rx.step(true, 1_000.0, &wire_input(pflag::SCENARIO, 1, 40, &snap, &[0x072], &[]));
        assert_eq!(out.actuation.scenario_hash_override, Some(0xe6b7_7638));
        assert!(matches!(out.directives.full, LayerCommand::AdoptHold(_)));
        assert_eq!(out.decision.mode, OnFootMode::Scenario);

        // Stale finite Jump (elapsed 900 ms > max_start_age) is suppressed on late-join.
        let mut rx2 = LayeredAnimController::new(61);
        let mut stale_jump = empty_snap(61);
        stale_jump.flags = snap_flag::INITIAL_SNAPSHOT;
        stale_jump.active[AnimLayer::FullBodyAction.index()] = Some(ActionRecord {
            layer: AnimLayer::FullBodyAction,
            kind: ActionKind::Jump,
            instance_id: 9,
            phase: ActionPhase::Active,
            elapsed_ms: 900,
            param_hash: 0,
            flags: 0,
        });
        let out2 = rx2.step(true, 1_000.0, &wire_input(0, 1, 40, &stale_jump, &[], &[]));
        assert!(!out2.actuation.trigger_jump);
        assert_eq!(out2.decision.mode, OnFootMode::Locomotion);
    }

    #[test]
    fn active_reload_suppresses_aim_overwrite_and_expires_boundedly() {
        let mut ctrl = LayeredAnimController::default();
        let mut inp = base_input(pflag::AIM, 100, &[0x152, TASK_RELOAD], &[0x157, TASK_RELOAD]);
        inp.guard_in.standin_reloading = true;
        let o1 = ctrl.step(true, 100.0, &inp);
        assert!(o1.guard.protect_reload);
        assert!(o1.suppress_aim_for_reload);
        assert_eq!(o1.decision.mode, OnFootMode::Reload);

        let o2 = ctrl.step(true, 100.0 + RELOAD_GUARD_MAX_MS + 50.0, &inp);
        assert!(!o2.guard.protect_reload);
        assert_eq!(o2.guard.expired_guard, Some(ProtectedNativeKind::Reload));
    }

    #[test]
    fn stale_finite_jump_expires_during_packet_blackout_instead_of_latching() {
        let mut ctrl = LayeredAnimController::default();
        let inp = base_input(pflag::JUMPING, 100, &[0x010], &[0x108]);
        let o1 = ctrl.step(true, 100.0, &inp);
        assert_eq!(o1.decision.mode, OnFootMode::Jump);

        let o2 = ctrl.step(true, 800.0, &inp);
        assert!(!o2.directives.full.is_active(), "stale jump must expire on blackout");
        assert_eq!(o2.decision.mode, OnFootMode::Locomotion);
    }

    #[test]
    fn activity_handover_guard_holds_native_scene_and_releases_on_walkaway_or_timeout() {
        let mut guard = NativeTaskGuard::default();
        let sender_scene = [0x010, 0x0e9, 0x0a4];
        let standin_scene = [0x072, 0x0e9, 0x1bf];

        let mut i = NativeGuardInput {
            mask: HandsOffMask::default(),
            sender_flags: 0,
            sender_tasks: &sender_scene,
            standin_tasks: &standin_scene,
            standin_reloading: false,
            standin_swimming: false,
            standin_climbing: false,
            standin_pos: [0.0, 0.0, 0.0],
            remote_pos: [0.5, 0.0, 0.0],
            remote_speed: 0.0,
            scenario_was_active: true,
            reload_mirror_holding: false,
        };
        let d1 = guard.step(1000.0, &i);
        assert!(d1.hold_activity);
        assert_eq!(d1.active_guard, Some(ProtectedNativeKind::ActivityHandover));

        i.remote_speed = 2.2;
        assert!(!guard.step(1100.0, &i).hold_activity);

        i.remote_speed = 0.0;
        assert!(guard.step(2000.0, &i).hold_activity);
        let d3 = guard.step(2000.0 + ACTIVITY_GUARD_MAX_MS + 10.0, &i);
        assert!(!d3.hold_activity);
        assert_eq!(d3.expired_guard, Some(ProtectedNativeKind::ActivityHandover));
    }

    #[test]
    fn melee_strike_guard_protects_08b_only_never_idle_089_guard() {
        let mut guard = NativeTaskGuard::default();
        let bare_guard = [0x089];
        let live_strike = [0x089, TASK_MELEE_ACTION];

        let mut i = NativeGuardInput {
            mask: HandsOffMask::default(),
            sender_flags: pflag::MELEE,
            sender_tasks: &live_strike,
            standin_tasks: &bare_guard,
            standin_reloading: false,
            standin_swimming: false,
            standin_climbing: false,
            standin_pos: [0.0; 3],
            remote_pos: [1.0, 0.0, 0.0],
            remote_speed: 0.0,
            scenario_was_active: false,
            reload_mirror_holding: false,
        };
        assert!(!guard.step(100.0, &i).protect_melee_strike, "bare 0x089 guard must never block retries");

        i.standin_tasks = &live_strike;
        assert!(guard.step(150.0, &i).protect_melee_strike);
        let exp = guard.step(150.0 + MELEE_STRIKE_GUARD_MAX_MS + 10.0, &i);
        assert!(!exp.protect_melee_strike);
        assert_eq!(exp.expired_guard, Some(ProtectedNativeKind::MeleeStrike));
    }

    #[test]
    fn climb_guard_and_pause_freeze_preserve_consistency() {
        let mut ctrl = LayeredAnimController::default();
        let mut inp = base_input(pflag::JUMPING, 100, &[0x010], &[0x108]);
        inp.paused = true;
        let _ = ctrl.step(true, 100.0, &inp);
        let p2 = ctrl.step(true, 900.0, &inp);
        assert!(p2.directives.paused);
        assert!(p2.actuation.paused_frozen);

        let mut inp_climb = base_input(0, 200, &[0x010], &[0x1b7]);
        inp_climb.on_foot.guard = MoveGuard { climbing: true, ..MoveGuard::default() };
        inp_climb.guard_in.standin_climbing = true;
        let c1 = ctrl.step(true, 1000.0, &inp_climb);
        assert!(c1.guard.protect_climb);
        assert_eq!(c1.decision.mode, OnFootMode::Parkour);
        let c2 = ctrl.step(true, 1000.0 + CLIMB_GUARD_MAX_MS + 10.0, &inp_climb);
        assert!(!c2.guard.protect_climb);
        assert_eq!(c2.guard.expired_guard, Some(ProtectedNativeKind::ClimbOrVault));
    }

    #[test]
    fn ipc_v26_local_to_remote_slot_roundtrips_and_rejects_malformed_arbitrary_commands() {
        let mut prod = LocalAnimProducer::new(99);
        // First test simultaneous Move + Clipset + Reload (3 concurrent non-conflicting layers!).
        let (_, snap_reload) = prod.step(
            500.0,
            &LocalNativeSample {
                moving: true,
                live_clipset: 0x1122_3344,
                weapon_hash: 0x362c_337e,
                reloading: true,
                tasks: &[0x010, TASK_RELOAD],
                ..LocalNativeSample::default()
            },
        );
        let local_ipc = snapshot_to_local_ipc_slot(&snap_reload, 500, 12);
        assert!(local_ipc.is_valid());
        assert_eq!(local_ipc.epoch, 99);
        assert_eq!(local_ipc.seq, 12);
        assert_eq!(local_ipc.active_len, 3);

        // Mirror into RemoteAnimTable as coop-client does for player_id = 3.
        let mut table = RemoteAnimTable::default();
        table.slots[1] = RemoteAnimSlot {
            active_peer: 1,
            valid: local_ipc.valid,
            player_id: 3,
            snap_flags: local_ipc.snap_flags,
            active_len: local_ipc.active_len,
            edge_len: local_ipc.edge_len,
            transit_ms: 45,
            epoch: local_ipc.epoch,
            seq: local_ipc.seq,
            age_ms: 10,
            time_ms: local_ipc.time_ms,
            active: local_ipc.active,
            edges: local_ipc.edges,
            _reserved: [0; 8],
        };
        let found = find_remote_anim_slot(&table, 3).expect("player 3 slot found");
        assert!(find_remote_anim_slot(&table, 2).is_none());
        let decoded = remote_ipc_slot_to_snapshot(found).expect("valid IPC slot decodes cleanly");
        assert_eq!(decoded, snap_reload);

        // Repeated poll of the exact same `(epoch, seq)` skips redundant ingest without resetting state!
        let mut rx = LayeredAnimController::new(99);
        let o1 = rx.step(true, 545.0, &wire_input(0, found.seq, found.transit_ms, &decoded, &[0x010, TASK_RELOAD], &[]));
        assert_eq!(o1.ingest_outcome, Some(IngestOutcome::Accepted));
        assert_eq!(o1.actuation.effective_clipset_hash, 0x1122_3344);
        assert!(o1.actuation.trigger_reload);
        let o2 = rx.step(true, 561.0, &wire_input(0, found.seq, found.transit_ms, &decoded, &[0x010, TASK_RELOAD], &[]));
        assert_eq!(o2.ingest_outcome, None, "unchanged (epoch, seq) skips duplicate ingest");
        assert!(!o2.actuation.trigger_reload, "no duplicate reload trigger on unchanged poll");
        assert_eq!(o2.actuation.effective_clipset_hash, 0x1122_3344);

        // Dominance check: 4-layer snapshot with MeleeSwing suppresses concurrent Reload while preserving Clipset!
        let (_, snap_4) = prod.step(
            600.0,
            &LocalNativeSample {
                moving: true,
                live_clipset: 0x1122_3344,
                weapon_hash: 0x362c_337e,
                reloading: true,
                melee_active: true,
                live_melee_hash: 0x22f2_c915,
                tasks: &[0x010, TASK_RELOAD, 0x089, 0x08b],
                ..LocalNativeSample::default()
            },
        );
        let ipc4 = snapshot_to_local_ipc_slot(&snap_4, 600, 13);
        assert_eq!(ipc4.active_len, 4);
        let o3 = rx.step(true, 645.0, &wire_input(pflag::MELEE, 13, 45, &snap_4, &[0x089, 0x08b], &[]));
        assert_eq!(o3.actuation.effective_clipset_hash, 0x1122_3344);
        assert!(o3.actuation.trigger_melee.is_some());
        assert!(!o3.actuation.trigger_reload, "FullBody MeleeSwing dominates concurrent UpperBody Reload");

        // Reject arbitrary / unknown ActionKind (`kind = 250`) -> returns None (safe Fallback A).
        let mut bad_kind = *found;
        bad_kind.active[0].kind = 250;
        assert!(remote_ipc_slot_to_snapshot(&bad_kind).is_none());

        // Reject duplicate layer in active -> returns None.
        let mut dup_layer = *found;
        dup_layer.active[1].layer = dup_layer.active[0].layer;
        assert!(remote_ipc_slot_to_snapshot(&dup_layer).is_none());

        // Reject valid == 0 (Fallback A peer).
        let mut fallback_a = *found;
        fallback_a.valid = 0;
        assert!(remote_ipc_slot_to_snapshot(&fallback_a).is_none());
    }

    /// End-to-end comparative session test (Beta.1 vs Option B via IPC v26 slots):
    /// drives both pipelines through a realistic combat/traversal sequence with packet drops,
    /// concurrent clipset + crouch + aim + reload + melee, brief vaults/jumps, and abrupt scenario
    /// cancellation, proving measurable wins over Beta.1 with zero regressions or duplicates.
    #[test]
    fn comparative_beta1_vs_option_b_end_to_end_session_with_loss_and_overlaps() {
        let mut producer = LocalAnimProducer::new(77);
        let mut b2_ctrl = LayeredAnimController::new(77);
        let mut b1_ctrl = LayeredAnimController::new(77);
        let mut b2_clip = ClipsetSync::default();
        let mut b1_clip = ClipsetSync::default();
        let mut b2_melee = MeleeSwingWatch::default();
        let mut b1_melee = MeleeSwingWatch::default();
        let mut b2_reload = ReloadMirror::default();
        let mut b1_reload = ReloadMirror::default();

        // Metrics to compare directly:
        let (mut b1_clip_preserved_during_melee, mut b2_clip_preserved_during_melee) = (0u32, 0u32);
        let (mut b1_brief_vaults, mut b2_brief_vaults) = (0u32, 0u32);
        let (mut b1_melee_triggers, mut b2_melee_triggers) = (0u32, 0u32);
        let (mut b1_reload_triggers, mut b2_reload_triggers) = (0u32, 0u32);
        let (mut b1_abrupt_cancels, mut b2_abrupt_cancels) = (0u32, 0u32);

        // Timeline: (t_ms, dropped_pkt, sample, beta1_flags, beta1_move_sub, beta1_scenario_hash)
        let clip_hash = 0x55aa_1234;
        let punch_hash = 0x22f2_c915;
        let scen_hash = 0xe6b7_7638;
        let gun_hash = 0x362c_337e;

        let timeline: Vec<(f64, bool, LocalNativeSample<'_>, u16, u8, u32)> = vec![
            // 1. Walk with clipset + aim
            (100.0, false, LocalNativeSample { moving: true, live_clipset: clip_hash, weapon_hash: gun_hash, aiming: true, tasks: &[0x010, 0x152], ..Default::default() }, pflag::AIM, mflag::CLIPSET, clip_hash),
            // 2. Melee swing #1 while clipset stays active (Beta.1 drops clipset due to scenario_hash collision)
            (200.0, false, LocalNativeSample { moving: true, live_clipset: clip_hash, melee_active: true, live_melee_hash: punch_hash, tasks: &[0x089, 0x08b], ..Default::default() }, pflag::MELEE, 0, punch_hash),
            // 3. Dropped idle gap between swings
            (400.0, true, LocalNativeSample { moving: true, live_clipset: clip_hash, tasks: &[0x010], ..Default::default() }, 0, mflag::CLIPSET, clip_hash),
            // 4. Melee swing #2 with SAME hash arrives (Beta.1 misses re-entry!)
            (550.0, false, LocalNativeSample { moving: true, live_clipset: clip_hash, melee_active: true, live_melee_hash: punch_hash, tasks: &[0x089, 0x08b], ..Default::default() }, pflag::MELEE, 0, punch_hash),
            // 5. Dropped brief Vault + brief Reload pulse
            (900.0, true, LocalNativeSample { moving: true, live_clipset: clip_hash, vaulting: true, weapon_hash: gun_hash, reloading: true, tasks: &[0x1b7, TASK_RELOAD], ..Default::default() }, pflag::CLIMBING, mflag::VAULTING, 0),
            // 6. Packet after brief Vault+Reload (raw flags already back to 0, edges survive in Option B!)
            (1_000.0, false, LocalNativeSample { moving: true, live_clipset: clip_hash, weapon_hash: gun_hash, tasks: &[0x010], ..Default::default() }, 0, mflag::CLIPSET, clip_hash),
            // 7. Scenario starts
            (1_200.0, false, LocalNativeSample { scenario_active: true, scenario_hash: scen_hash, tasks: &[0x072], ..Default::default() }, pflag::SCENARIO, 0, scen_hash),
            // 8. Abrupt scenario cancel directly into Aim + Sprint
            (1_500.0, false, LocalNativeSample { moving: true, sprinting: true, weapon_hash: gun_hash, aiming: true, tasks: &[0x010, 0x152], ..Default::default() }, pflag::AIM | pflag::SPRINT, 0, 0),
        ];

        let mut seq = 0u32;
        for (t_ms, dropped, sample, b1_flags, b1_sub, b1_hash) in timeline {
            let (_obs, snap) = producer.step(t_ms, &sample);
            if dropped {
                continue;
            }
            seq += 1;
            let recv_ms = t_ms + 40.0;
            // Roundtrip through real IPC v26 LocalAnimSlot -> RemoteAnimSlot!
            let local_ipc = snapshot_to_local_ipc_slot(&snap, t_ms as u32, seq);
            let remote_ipc = RemoteAnimSlot {
                active_peer: 1,
                valid: local_ipc.valid,
                player_id: 2,
                snap_flags: local_ipc.snap_flags,
                active_len: local_ipc.active_len,
                edge_len: local_ipc.edge_len,
                transit_ms: 40,
                epoch: local_ipc.epoch,
                seq: local_ipc.seq,
                age_ms: 0,
                time_ms: local_ipc.time_ms,
                active: local_ipc.active,
                edges: local_ipc.edges,
                _reserved: [0; 8],
            };
            let decoded = remote_ipc_slot_to_snapshot(&remote_ipc).expect("valid IPC v26 roundtrip");

            // Beta.1 pipeline (`enabled = false`):
            let mut b1_in = base_input(b1_flags, t_ms as u32, sample.tasks, &[]);
            b1_in.on_foot.move_sub = b1_sub;
            b1_in.scenario_hash = b1_hash;
            let o1 = b1_ctrl.step(false, recv_ms, &b1_in);
            let _ = b1_clip.step(b1_flags, b1_sub, b1_hash, 0, true);
            if b1_flags & pflag::MELEE != 0 && b1_clip.applied() == clip_hash {
                b1_clip_preserved_during_melee += 1;
            }
            let b1_m = b1_melee.step_swing_with_motion(b1_flags & pflag::MELEE != 0, b1_hash, true, true, true, false, false, recv_ms);
            if b1_m.clear_first && b1_m.issue_task {
                b1_melee_triggers += 1;
            }
            if b1_reload.step(sample.tasks, true, recv_ms) == ReloadStep::Start {
                b1_reload_triggers += 1;
            }
            if b1_flags & pflag::CLIMBING != 0 && b1_sub & mflag::VAULTING != 0 {
                b1_brief_vaults += 1;
            }
            if o1.abrupt_cancel_scenario {
                b1_abrupt_cancels += 1;
            }

            // Beta.2 Option B pipeline (`enabled = true`, real IPC v26 snapshot):
            let mut b2_in = wire_input(b1_flags, seq, 40, &decoded, sample.tasks, &[]);
            b2_in.on_foot.move_sub = b1_sub;
            b2_in.scenario_hash = b1_hash;
            let o2 = b2_ctrl.step(true, recv_ms, &b2_in);
            let _ = b2_clip.step_layered(b1_flags, b1_sub, b1_hash, 0, o2.actuation.effective_clipset_hash, true);
            if b1_flags & pflag::MELEE != 0 && b2_clip.applied() == clip_hash {
                b2_clip_preserved_during_melee += 1;
            }
            let trig = o2.actuation.trigger_melee.map(|m| (m.instance_id, m.action_hash));
            let b2_m = b2_melee.step_swing_layered(
                b1_flags & pflag::MELEE != 0 || trig.is_some(),
                b1_hash,
                trig,
                o2.actuation.cancel_melee,
                true,
                true,
                true,
                false,
                false,
                recv_ms,
            );
            if b2_m.clear_first && b2_m.issue_task {
                b2_melee_triggers += 1;
            }
            if b2_reload.step_layered(sample.tasks, true, false, o2.actuation.trigger_reload, o2.actuation.cancel_reload, recv_ms)
                == ReloadStep::Start
            {
                b2_reload_triggers += 1;
            }
            if o2.actuation.trigger_climb == Some(ClimbDirective::Vault) {
                b2_brief_vaults += 1;
            }
            if o2.actuation.abrupt_cancel_scenario {
                b2_abrupt_cancels += 1;
            }
        }

        // Strict comparative proof: Option B beats Beta.1 on every single demonstrated gap!
        assert_eq!(b1_clip_preserved_during_melee, 0);
        assert_eq!(b2_clip_preserved_during_melee, 2);
        assert_eq!(b1_melee_triggers, 1);
        assert_eq!(b2_melee_triggers, 2);
        assert_eq!(b1_brief_vaults, 0);
        assert_eq!(b2_brief_vaults, 1);
        assert_eq!(b1_reload_triggers, 0);
        assert_eq!(b2_reload_triggers, 1);
        assert_eq!(b1_abrupt_cancels, 0);
        assert_eq!(b2_abrupt_cancels, 1);
    }

    #[test]
    fn jump_does_not_double_trigger_when_flag_overlaps_or_flickers_with_wire_snapshot() {
        let mut prod = LocalAnimProducer::new(30);
        let mut ctrl = LayeredAnimController::default();
        let mut jc = crate::loco::JumpController::default();
        let gate = crate::loco::TaskGate { present: true, ..Default::default() };

        let mut triggers = 0u32;

        // Tick 1: pflag::JUMPING arrives 1 tick early while wire snapshot is still idle -> no early trigger, stays Locomotion.
        let (_, s1) = prod.step(1_000.0, &LocalNativeSample::default());
        let o1 = ctrl.step(true, 1_000.0, &wire_input(pflag::JUMPING, 1, 20, &s1, &[], &[]));
        assert_eq!(o1.decision.mode, OnFootMode::Locomotion, "lagging pflag::JUMPING without wire jump must not stall locomotion");
        assert!(!o1.actuation.trigger_jump && o1.actuation.trigger_jump_id.is_none());
        jc.observe_remote_layered(true, o1.actuation.jump_active_from_wire);

        // Tick 2: real wire Jump starts alongside pflag::JUMPING -> triggers strictly ONCE.
        let (_, s2) = prod.step(1_050.0, &LocalNativeSample { jumping: true, tasks: &[0x010, 0x05a], ..Default::default() });
        let o2 = ctrl.step(true, 1_050.0, &wire_input(pflag::JUMPING, 2, 20, &s2, &[0x05a], &[]));
        assert_eq!(o2.decision.mode, OnFootMode::Jump);
        assert!(o2.actuation.trigger_jump && o2.actuation.trigger_jump_id.is_some());
        let a2 = jc.step_layered(true, o2.actuation.wire_mode, o2.actuation.trigger_jump_id, o2.actuation.jump_active_from_wire, true, gate, 1_050.0);
        if a2.trigger {
            triggers += 1;
        }

        // Tick 3-5: pflag::JUMPING flickers 0 -> 1 while same jump is active and after it ends past cooldown -> ZERO extra triggers.
        let (_, s3) = prod.step(1_200.0, &LocalNativeSample { jumping: true, tasks: &[0x010, 0x05a], ..Default::default() });
        let o3 = ctrl.step(true, 1_200.0, &wire_input(0, 3, 20, &s3, &[0x05a], &[]));
        let a3 = jc.step_layered(false, o3.actuation.wire_mode, o3.actuation.trigger_jump_id, o3.actuation.jump_active_from_wire, true, gate, 1_200.0);
        if a3.trigger {
            triggers += 1;
        }
        let (_, s4) = prod.step(1_500.0, &LocalNativeSample { jumping: true, tasks: &[0x010, 0x05a], ..Default::default() });
        let o4 = ctrl.step(true, 1_500.0, &wire_input(pflag::JUMPING, 4, 20, &s4, &[0x05a], &[]));
        let a4 = jc.step_layered(true, o4.actuation.wire_mode, o4.actuation.trigger_jump_id, o4.actuation.jump_active_from_wire, true, gate, 1_500.0);
        if a4.trigger {
            triggers += 1;
        }
        let (_, s5) = prod.step(2_000.0, &LocalNativeSample::default());
        let o5 = ctrl.step(true, 2_000.0, &wire_input(pflag::JUMPING, 5, 20, &s5, &[], &[]));
        assert_eq!(o5.decision.mode, OnFootMode::Locomotion, "trailing pflag::JUMPING after wire Jump ended must be stripped");
        let a5 = jc.step_layered(true, o5.actuation.wire_mode, o5.actuation.trigger_jump_id, o5.actuation.jump_active_from_wire, true, gate, 2_000.0);
        if a5.trigger {
            triggers += 1;
        }

        assert_eq!(triggers, 1, "single jump with overlapping/flickering pflag::JUMPING must trigger TASK_JUMP exactly once");
    }

    #[test]
    fn clipset_clears_cleanly_on_cancel_never_resurrects_during_melee_and_clears_on_crouch() {
        let clip_hash = 0xCAFE_1122u32;
        let melee_hash = 0xBEEF_3344u32;

        // Part A: Option B WireSnapshot cancel during MELEE and Clipset -> Crouch transition.
        let mut prod = LocalAnimProducer::new(40);
        let mut ctrl = LayeredAnimController::default();
        let mut tracker = ClipsetSync::default();

        // Active custom clipset.
        let (_, s1) = prod.step(1_000.0, &LocalNativeSample { live_clipset: clip_hash, moving: true, ..Default::default() });
        let o1 = ctrl.step(true, 1_000.0, &wire_input(0, 1, 20, &s1, &[], &[]));
        assert_eq!(o1.actuation.effective_clipset_hash, clip_hash);
        assert!(!o1.actuation.clear_clipset);
        assert_eq!(tracker.step_layered(0, mflag::CLIPSET, clip_hash, 0, o1.actuation.effective_clipset_hash, true), crate::ped_anim::ClipsetAction::Apply(clip_hash));

        // Clipset cancelled on the exact tick a melee swing starts -> MUST clear and NEVER resurrect during melee!
        let (_, s2) = prod.step(1_100.0, &LocalNativeSample { live_clipset: 0, melee_active: true, live_melee_hash: melee_hash, ..Default::default() });
        let o2 = ctrl.step(true, 1_100.0, &wire_input(pflag::MELEE, 2, 20, &s2, &[0x035], &[]));
        assert_eq!(o2.actuation.effective_clipset_hash, 0, "cancelled clipset must not be resurrected during melee");
        assert!(o2.actuation.clear_clipset, "cancelling an active clipset must request immediate ResetPedMovementClipset");
        if o2.actuation.clear_clipset && tracker.has_active() {
            tracker.reset();
        }
        assert!(!tracker.has_active());

        // Subsequent melee tick still has zero clipset.
        let (_, s3) = prod.step(1_200.0, &LocalNativeSample { live_clipset: 0, melee_active: true, live_melee_hash: melee_hash, ..Default::default() });
        let o3 = ctrl.step(true, 1_200.0, &wire_input(pflag::MELEE, 3, 20, &s3, &[0x035], &[]));
        assert_eq!(o3.actuation.effective_clipset_hash, 0);

        // Re-apply clipset, then transition directly from Clipset -> Crouch -> MUST clear the old clipset!
        let (_, s4) = prod.step(1_400.0, &LocalNativeSample { live_clipset: clip_hash, ..Default::default() });
        let o4 = ctrl.step(true, 1_400.0, &wire_input(0, 4, 20, &s4, &[], &[]));
        assert_eq!(o4.actuation.effective_clipset_hash, clip_hash);
        let _ = tracker.step_layered(0, 0, 0, 0, o4.actuation.effective_clipset_hash, true);
        assert!(tracker.has_active());

        let (_, s5) = prod.step(1_500.0, &LocalNativeSample { crouched: true, live_clipset: 0, ..Default::default() });
        let o5 = ctrl.step(true, 1_500.0, &wire_input(pflag::CROUCH, 5, 20, &s5, &[], &[]));
        assert_eq!(o5.actuation.want_crouch_override, Some(true));
        assert_eq!(o5.actuation.effective_clipset_hash, 0);
        assert!(o5.actuation.clear_clipset, "Clipset -> Crouch must clear previous movement clipset");

        // Part B: Beta1Fallback cancel followed by MELEE never resurrects the cancelled clipset.
        let mut fb_ctrl = LayeredAnimController::default();
        let mut fb1 = base_input(0, 100, &[], &[]);
        fb1.on_foot.move_sub = mflag::CLIPSET;
        fb1.scenario_hash = clip_hash;
        let fo1 = fb_ctrl.step(true, 100.0, &fb1);
        assert_eq!(fo1.actuation.effective_clipset_hash, clip_hash);

        // Peer cancels clipset cleanly while idle.
        let fb2 = base_input(0, 200, &[], &[]);
        let fo2 = fb_ctrl.step(true, 200.0, &fb2);
        assert_eq!(fo2.actuation.effective_clipset_hash, 0);
        assert!(fo2.actuation.clear_clipset);

        // Peer swings melee later -> must NOT resurrect the previously cancelled clipset!
        let mut fb3 = base_input(pflag::MELEE, 300, &[0x035], &[]);
        fb3.scenario_hash = melee_hash;
        let fo3 = fb_ctrl.step(true, 300.0, &fb3);
        assert_eq!(fo3.actuation.effective_clipset_hash, 0);
    }

    #[test]
    fn same_slot_reconnection_resets_dedup_state_and_accepts_fresh_actions() {
        assert_ne!(seed_anim_epoch(1234, 9_999), 0);
        assert_ne!(seed_anim_epoch(1234, 9_999), seed_anim_epoch(1234, 10_000));

        let mut ctrl = LayeredAnimController::default();
        let mut jc = crate::loco::JumpController::default();
        let gate = crate::loco::TaskGate { present: true, ..Default::default() };

        // Session 1 on player slot #2 (epoch 77): peer advances to seq 50 and jumps (instance_id = 1).
        let mut p1 = LocalAnimProducer::new(77);
        let (_, s1) = p1.step(1_000.0, &LocalNativeSample { jumping: true, live_clipset: 0x1111_2222, tasks: &[0x05a], ..Default::default() });
        let o1 = ctrl.step(true, 1_000.0, &wire_input(pflag::JUMPING, 50, 20, &s1, &[0x05a], &[]));
        assert_eq!(o1.ingest_outcome, Some(IngestOutcome::Accepted));
        assert!(jc.step_layered(true, true, o1.actuation.trigger_jump_id, o1.actuation.jump_active_from_wire, true, gate, 1_000.0).trigger);

        // Case 1a: Reconnect on same slot with SAME epoch (e.g. bot/restart) restarting at seq 1.
        let mut p2 = LocalAnimProducer::new(77);
        let (_, s2) = p2.step(2_000.0, &LocalNativeSample { jumping: true, tasks: &[0x05a], ..Default::default() });
        let o2 = ctrl.step(true, 2_000.0, &wire_input(pflag::JUMPING, 1, 20, &s2, &[0x05a], &[]));
        assert_eq!(o2.ingest_outcome, Some(IngestOutcome::Accepted), "same-epoch seq=1 reconnect must NOT be dropped out-of-order");
        assert!(o2.actuation.reset_jump_dedup, "same-slot reconnect must clear JumpController wire dedup");
        assert!(o2.actuation.clear_clipset, "stale clipset from prior session must be cleared on reconnect");
        if o2.actuation.reset_jump_dedup {
            jc.clear_wire_dedup();
        }
        assert!(
            jc.step_layered(true, true, o2.actuation.trigger_jump_id, o2.actuation.jump_active_from_wire, true, gate, 2_000.0).trigger,
            "first jump after same-slot reconnect must trigger even with reused instance_id == 1"
        );

        // Case 1b: Same-epoch INITIAL_SNAPSHOT (e.g. server resend on reconnect) at lower seq -> accepted cleanly.
        let mut p2b = LocalAnimProducer::new(77);
        let (_, raw_s2b) = p2b.step(2_400.0, &LocalNativeSample { live_clipset: 0x3333_4444, ..Default::default() });
        let s2b = raw_s2b.aged_for_initial_snapshot(20);
        assert!(s2b.is_initial_snapshot());
        let o2b = ctrl.step(true, 2_400.0, &wire_input(0, 1, 20, &s2b, &[], &[]));
        assert_eq!(o2b.ingest_outcome, Some(IngestOutcome::Accepted));
        assert_eq!(o2b.actuation.effective_clipset_hash, 0x3333_4444);
        assert!(o2b.actuation.reset_jump_dedup);

        // Case 2: Reconnect on same slot with NEW epoch (78) and seq 1 -> EpochReset + clean jump trigger.
        let mut p3 = LocalAnimProducer::new(78);
        let (_, s3) = p3.step(3_000.0, &LocalNativeSample { jumping: true, tasks: &[0x05a], ..Default::default() });
        let o3 = ctrl.step(true, 3_000.0, &wire_input(pflag::JUMPING, 1, 20, &s3, &[0x05a], &[]));
        assert_eq!(o3.ingest_outcome, Some(IngestOutcome::EpochReset));
        assert!(o3.actuation.reset_jump_dedup);
        assert!(o3.actuation.clear_clipset, "epoch reset must clear clipset from prior session");
        jc.clear_wire_dedup();
        assert!(jc.step_layered(true, true, o3.actuation.trigger_jump_id, o3.actuation.jump_active_from_wire, true, gate, 3_000.0).trigger);
    }

    #[test]
    fn disappearing_remote_anim_slot_invalidates_state_and_falls_back_cleanly() {
        // 1. IPC lookup rejects valid==0 and unpaused stale slots (>= 5_000 ms), while keeping paused stale slots.
        let mut table = coop_ipc::RemoteAnimTable::default();
        let mut prod = LocalAnimProducer::new(55);
        let (_, snap) = prod.step(1_000.0, &LocalNativeSample { live_clipset: 0xABCD_1234, melee_active: true, live_melee_hash: 0x5555_6666, ..Default::default() });
        let local = snapshot_to_local_ipc_slot(&snap, 1_000, 10);
        let mut rslot = RemoteAnimSlot {
            active_peer: 1,
            valid: local.valid,
            player_id: 2,
            snap_flags: local.snap_flags,
            active_len: local.active_len,
            edge_len: local.edge_len,
            transit_ms: 25,
            epoch: local.epoch,
            seq: local.seq,
            age_ms: 100,
            time_ms: local.time_ms,
            active: local.active,
            edges: local.edges,
            _reserved: [0; 8],
        };
        table.slots[0] = rslot;
        assert!(find_remote_anim_slot(&table, 2).is_some());

        // Stale unpaused slot -> treated as vanished/invalid!
        rslot.age_ms = REMOTE_ANIM_STALE_MS;
        table.slots[0] = rslot;
        assert!(find_remote_anim_slot(&table, 2).is_none(), "stale unpaused RemoteAnimSlot must be invalidated");

        // Stale PAUSED slot -> preserved while paused.
        rslot.snap_flags |= snap_flag::PAUSED;
        table.slots[0] = rslot;
        assert!(find_remote_anim_slot(&table, 2).is_some(), "paused RemoteAnimSlot must not expire prematurely");

        // valid == 0 -> invalidated.
        rslot.valid = 0;
        table.slots[0] = rslot;
        assert!(find_remote_anim_slot(&table, 2).is_none());

        // 2a. WireSnapshot -> Beta1Fallback during active Clipset + Reload clears both and accepts fallback packets.
        let mut ctrl = LayeredAnimController::default();
        let mut reload_prod = LocalAnimProducer::new(56);
        let (_, reload_snap) = reload_prod.step(
            1_100.0,
            &LocalNativeSample {
                live_clipset: 0xABCD_1234,
                reloading: true,
                weapon_hash: 0x1B06_D571,
                tasks: &[task_mirror::TASK_RELOAD],
                ..Default::default()
            },
        );
        let o_wire = ctrl.step(true, 1_100.0, &wire_input(0, 99, 25, &reload_snap, &[task_mirror::TASK_RELOAD], &[]));
        assert_eq!(o_wire.actuation.effective_clipset_hash, 0xABCD_1234);
        assert!(o_wire.actuation.trigger_reload);

        // RemoteAnimSlot disappears -> controller receives Beta1Fallback at idle.
        let o_vanished = ctrl.step(true, 1_500.0, &base_input(0, 1_500, &[], &[]));
        assert!(!o_vanished.actuation.wire_mode);
        assert_eq!(o_vanished.ingest_outcome, Some(IngestOutcome::Accepted), "fallback seq=1 after wire seq=99 must be accepted");
        assert!(o_vanished.actuation.clear_clipset, "disappearing wire slot must clear previously active clipset");
        assert!(o_vanished.actuation.cancel_reload, "disappearing wire slot must cancel previously active reload");
        assert!(o_vanished.actuation.reset_jump_dedup, "disappearing wire slot must reset wire jump dedup");
        assert_eq!(o_vanished.actuation.effective_clipset_hash, 0);

        // 2b. WireSnapshot -> Beta1Fallback during active Clipset + MeleeSwing clears both cleanly.
        let mut ctrl_melee = LayeredAnimController::default();
        let mut melee_prod = LocalAnimProducer::new(57);
        let (_, melee_snap) = melee_prod.step(
            1_600.0,
            &LocalNativeSample {
                live_clipset: 0xABCD_1234,
                melee_active: true,
                live_melee_hash: 0x5555_6666,
                tasks: &[0x035],
                ..Default::default()
            },
        );
        let o_melee = ctrl_melee.step(true, 1_600.0, &wire_input(pflag::MELEE, 77, 25, &melee_snap, &[0x035], &[]));
        assert_eq!(o_melee.actuation.effective_clipset_hash, 0xABCD_1234);
        assert!(o_melee.actuation.trigger_melee.is_some());
        let o_melee_vanished = ctrl_melee.step(true, 1_900.0, &base_input(0, 1_900, &[], &[]));
        assert!(o_melee_vanished.actuation.clear_clipset);
        assert!(o_melee_vanished.actuation.cancel_melee);
        assert!(o_melee_vanished.actuation.reset_jump_dedup);

        // 3. Kill-switch Beta.1 fallback (`enabled = false`) remains 100% pure Beta.1.
        let mut b1_ctrl = LayeredAnimController::default();
        let o_b1 = b1_ctrl.step(false, 2_000.0, &wire_input(pflag::JUMPING, 1, 20, &reload_snap, &[], &[]));
        assert!(o_b1.beta1_fallback_active);
        assert_eq!(o_b1.decision.mode, OnFootMode::Jump);
        assert_eq!(o_b1.actuation, PlaybackActuation::default());
    }
}
