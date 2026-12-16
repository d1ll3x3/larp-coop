//! Beta.2 concurrent animation layer & action lifecycle engine.
//!
//! Pure, deterministic, FFI-free, zero-`unsafe` synchronization logic shared
//! across `coop-proto`, `coop-client`, `coop-server`, and `larp-coop-dll`.
//!
//! Design guarantees:
//! - **Four orthogonal concurrent layers** (`BaseLocomotion`, `StanceModifier`,
//!   `UpperBodyAction`, `FullBodyAction`) with an explicit dominance/conflict
//!   matrix so simultaneous actions (e.g., crouch-walk + aim + reload, sprint +
//!   jump, vehicle seat + drive-by fire, crouch clipset + melee) never collapse
//!   into a single flat mode or clobber each other's parameters.
//! - **Closed semantic action vocabulary**: never executes arbitrary peer task
//!   IDs, clip names, or unverified engine internals; unknown codes are rejected
//!   and fall back cleanly to Beta.1.
//! - **Zero fabricated clip metadata**: never invents clip dictionary names,
//!   clip hashes, or normalized playback phases (`0.0..=1.0`).
//! - **Relative timing & lifecycle tracking**: monotonic wrap-safe `instance_id`
//!   per sender run, relative `elapsed_ms` (frozen while `PAUSED`), redundant
//!   windowed edge/cancel trail for UDP loss resilience, bounded coast expiry
//!   (eliminating 4.5 s stale action latches), late-join `AdoptHold`, and
//!   zero-duplicate start/cancel delivery.
//! - **Wire/IPC v27/v26 Option B native transport**: this module provides the
//!   fixed-capacity `Copy` [`AnimWireSnapshot`] carried inline in Wire `v27`
//!   `PlayerState` and reliably in `ReliableMsg::AnimSnapshot`, plus a complete
//!   Beta.1 / Option A `PlayerState` fallback adapter when Option B data is absent.

use std::collections::{BTreeMap, VecDeque};

use crate::{DecodeError, PlayerState, TaskSig, mflag, pflag, reliable::seq_gt};

/// Number of orthogonal concurrent animation layers.
pub const LAYER_COUNT: usize = 4;
/// Maximum recent transition/cancel edges carried redundantly per snapshot.
pub const MAX_RECENT_EDGES: usize = 4;
/// Maximum relative elapsed time encoded for an action (ms, saturating).
pub const MAX_ACTION_ELAPSED_MS: u16 = 60_000;
/// Redundancy window (ms) during which recent start/end/cancel edges stay attached
/// to outbound snapshots so burst UDP loss never drops brief activations or cancels.
pub const EDGE_REDUNDANCY_MS: u64 = 320;
/// Maximum recently seen started/closed instance IDs remembered per layer.
pub const MAX_SEEN_IDS: usize = 16;
/// Hard byte ceiling of an encoded compact [`AnimLayerSnapshot`] (6 B header + 4×11 B active + 4×11 B edges = 94 B; well under 1100 B MTU).
pub const MAX_ANIM_WIRE_BYTES: usize = 94;
/// Verified build `1.0.2.1` reload task type ID (read-only observational signal).
pub const TASK_RELOAD_ID: u16 = 0x0154;
/// Verified build `1.0.2.1` melee combat task type ID (read-only observational signal).
pub const TASK_MELEE_COMBAT_ID: u16 = 0x0089;
/// Verified build `1.0.2.1` melee action task type ID (read-only observational signal).
pub const TASK_MELEE_ACTION_ID: u16 = 0x008b;
/// Verified build `1.0.2.1` aim-fire task type ID (read-only observational signal).
pub const TASK_AIM_FIRE_ID: u16 = 0x0152;
/// Verified build `1.0.2.1` scenario task type ID (read-only observational signal).
pub const TASK_SCENARIO_ID: u16 = 0x0072;
/// Minimum horizontal speed (m/s) counted as active ground locomotion in Beta.1 derivation.
pub const BETA1_MOVE_SPEED_EPS: f32 = 0.15;

/// Wrap-safe comparison in 16-bit sequence space (`a` strictly newer than `b`).
pub const fn seq16_gt(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

/// Allocates the next non-zero monotonic 16-bit action instance ID (`u16::MAX -> 1`).
pub const fn next_instance_id(prev: u16) -> u16 {
    let next = prev.wrapping_add(1);
    if next == 0 { 1 } else { next }
}

/// Orthogonal animation layer slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(u8)]
pub enum AnimLayer {
    /// Continuous base movement domain (walk/jog/sprint, swim, vehicle seat, on-deck, downed/ragdoll).
    #[default]
    BaseLocomotion = 0,
    /// Concurrent posture & movement clipset modifier (crouch, verified movement clipset, cover).
    StanceModifier = 1,
    /// Concurrent upper-body / secondary-tree action (aim, gunfire burst, reload, verified upper gesture).
    UpperBodyAction = 2,
    /// Exclusive full-body action (jump, vault, climb, ladder, melee swing, scenario, boarding/exit, hit react).
    FullBodyAction = 3,
}

impl AnimLayer {
    pub const ALL: [AnimLayer; LAYER_COUNT] = [
        AnimLayer::BaseLocomotion,
        AnimLayer::StanceModifier,
        AnimLayer::UpperBodyAction,
        AnimLayer::FullBodyAction,
    ];

    pub const fn from_u8(v: u8) -> Option<AnimLayer> {
        match v {
            0 => Some(AnimLayer::BaseLocomotion),
            1 => Some(AnimLayer::StanceModifier),
            2 => Some(AnimLayer::UpperBodyAction),
            3 => Some(AnimLayer::FullBodyAction),
            _ => None,
        }
    }

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            AnimLayer::BaseLocomotion => "base_locomotion",
            AnimLayer::StanceModifier => "stance_modifier",
            AnimLayer::UpperBodyAction => "upper_body",
            AnimLayer::FullBodyAction => "full_body",
        }
    }
}

/// Closed, validated semantic animation action vocabulary.
///
/// Remote peers may never request execution of arbitrary task IDs or clip strings;
/// every replicated action maps strictly to one variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(u8)]
pub enum ActionKind {
    #[default]
    None = 0,
    // ---- Layer 0: BaseLocomotion (1..=6) ----
    Move = 1,
    Swim = 2,
    VehicleSeat = 3,
    OnDeck = 4,
    Ragdoll = 5,
    Downed = 6,
    // ---- Layer 1: StanceModifier (16..=18) ----
    Crouch = 16,
    Clipset = 17,
    Cover = 18,
    // ---- Layer 2: UpperBodyAction (32..=35) ----
    Aim = 32,
    FireBurst = 33,
    Reload = 34,
    UpperGesture = 35,
    // ---- Layer 3: FullBodyAction (48..=57) ----
    Jump = 48,
    Vault = 49,
    Climb = 50,
    Ladder = 51,
    MeleeSwing = 52,
    Scenario = 53,
    VehicleEnter = 54,
    VehicleExit = 55,
    HitReaction = 56,
    Reviving = 57,
}

/// Lifecycle timing & expiry bounds for one [`ActionKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingPolicy {
    /// True if a long-running state can be adopted mid-stream (`AdoptHold`) on late join/reconnect.
    pub sustained: bool,
    /// Relative age threshold (ms) below which arrival triggers fresh `Start` vs. `AdoptHold`.
    pub onset_window_ms: u16,
    /// Maximum relative age (ms) at which a finite impulse is still worth triggering on arrival.
    pub max_start_age_ms: u16,
    /// Maximum silence without refresh (ms) before the receiver expires an active action into `Cancel`.
    pub coast_expiry_ms: u16,
    /// Maximum active wall-time cap (ms) for finite impulses (`0` = unbounded while refreshed).
    pub max_active_ms: u16,
}

impl ActionKind {
    pub const fn from_u8(v: u8) -> Option<ActionKind> {
        match v {
            0 => Some(ActionKind::None),
            1 => Some(ActionKind::Move),
            2 => Some(ActionKind::Swim),
            3 => Some(ActionKind::VehicleSeat),
            4 => Some(ActionKind::OnDeck),
            5 => Some(ActionKind::Ragdoll),
            6 => Some(ActionKind::Downed),
            16 => Some(ActionKind::Crouch),
            17 => Some(ActionKind::Clipset),
            18 => Some(ActionKind::Cover),
            32 => Some(ActionKind::Aim),
            33 => Some(ActionKind::FireBurst),
            34 => Some(ActionKind::Reload),
            35 => Some(ActionKind::UpperGesture),
            48 => Some(ActionKind::Jump),
            49 => Some(ActionKind::Vault),
            50 => Some(ActionKind::Climb),
            51 => Some(ActionKind::Ladder),
            52 => Some(ActionKind::MeleeSwing),
            53 => Some(ActionKind::Scenario),
            54 => Some(ActionKind::VehicleEnter),
            55 => Some(ActionKind::VehicleExit),
            56 => Some(ActionKind::HitReaction),
            57 => Some(ActionKind::Reviving),
            _ => None,
        }
    }

    pub const fn layer(self) -> Option<AnimLayer> {
        match self {
            ActionKind::None => None,
            ActionKind::Move
            | ActionKind::Swim
            | ActionKind::VehicleSeat
            | ActionKind::OnDeck
            | ActionKind::Ragdoll
            | ActionKind::Downed => Some(AnimLayer::BaseLocomotion),
            ActionKind::Crouch | ActionKind::Clipset | ActionKind::Cover => Some(AnimLayer::StanceModifier),
            ActionKind::Aim | ActionKind::FireBurst | ActionKind::Reload | ActionKind::UpperGesture => {
                Some(AnimLayer::UpperBodyAction)
            }
            ActionKind::Jump
            | ActionKind::Vault
            | ActionKind::Climb
            | ActionKind::Ladder
            | ActionKind::MeleeSwing
            | ActionKind::Scenario
            | ActionKind::VehicleEnter
            | ActionKind::VehicleExit
            | ActionKind::HitReaction
            | ActionKind::Reviving => Some(AnimLayer::FullBodyAction),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            ActionKind::None => "none",
            ActionKind::Move => "move",
            ActionKind::Swim => "swim",
            ActionKind::VehicleSeat => "vehicle_seat",
            ActionKind::OnDeck => "on_deck",
            ActionKind::Ragdoll => "ragdoll",
            ActionKind::Downed => "downed",
            ActionKind::Crouch => "crouch",
            ActionKind::Clipset => "clipset",
            ActionKind::Cover => "cover",
            ActionKind::Aim => "aim",
            ActionKind::FireBurst => "fire_burst",
            ActionKind::Reload => "reload",
            ActionKind::UpperGesture => "upper_gesture",
            ActionKind::Jump => "jump",
            ActionKind::Vault => "vault",
            ActionKind::Climb => "climb",
            ActionKind::Ladder => "ladder",
            ActionKind::MeleeSwing => "melee_swing",
            ActionKind::Scenario => "scenario",
            ActionKind::VehicleEnter => "vehicle_enter",
            ActionKind::VehicleExit => "vehicle_exit",
            ActionKind::HitReaction => "hit_reaction",
            ActionKind::Reviving => "reviving",
        }
    }

    /// Whether `param_hash` has a defined semantic meaning for this action kind.
    pub const fn accepts_param(self) -> bool {
        matches!(
            self,
            ActionKind::Swim
                | ActionKind::VehicleSeat
                | ActionKind::Clipset
                | ActionKind::Aim
                | ActionKind::FireBurst
                | ActionKind::Reload
                | ActionKind::UpperGesture
                | ActionKind::MeleeSwing
                | ActionKind::Scenario
        )
    }

    /// Whether changing `param_hash` while this kind remains active starts a fresh episode (`instance_id`).
    pub const fn param_change_reenters(self) -> bool {
        matches!(
            self,
            ActionKind::Clipset | ActionKind::Scenario | ActionKind::MeleeSwing | ActionKind::UpperGesture
        )
    }

    /// Whether this action is a short finite impulse whose completed edge (`Ending`)
    /// is still worth triggering once if it arrives inside `max_start_age_ms`.
    pub const fn trigger_brief_completed(self) -> bool {
        matches!(
            self,
            ActionKind::Jump
                | ActionKind::Vault
                | ActionKind::MeleeSwing
                | ActionKind::FireBurst
                | ActionKind::Reload
                | ActionKind::HitReaction
        )
    }

    pub const fn policy(self) -> TimingPolicy {
        match self {
            ActionKind::None => TimingPolicy {
                sustained: false,
                onset_window_ms: 0,
                max_start_age_ms: 0,
                coast_expiry_ms: 0,
                max_active_ms: 0,
            },
            // Sustained base locomotion & posture states.
            ActionKind::Move
            | ActionKind::Swim
            | ActionKind::VehicleSeat
            | ActionKind::OnDeck
            | ActionKind::Ragdoll
            | ActionKind::Downed
            | ActionKind::Crouch
            | ActionKind::Clipset
            | ActionKind::Cover
            | ActionKind::Aim
            | ActionKind::Ladder
            | ActionKind::Scenario
            | ActionKind::Reviving => TimingPolicy {
                sustained: true,
                onset_window_ms: 450,
                max_start_age_ms: MAX_ACTION_ELAPSED_MS,
                coast_expiry_ms: 4_500,
                max_active_ms: 0,
            },
            // Finite actions with strict bounded start-age and coast-expiry limits.
            ActionKind::Jump => TimingPolicy {
                sustained: false,
                onset_window_ms: 450,
                max_start_age_ms: 450,
                coast_expiry_ms: 350,
                max_active_ms: 1_800,
            },
            ActionKind::Vault => TimingPolicy {
                sustained: false,
                onset_window_ms: 600,
                max_start_age_ms: 600,
                coast_expiry_ms: 500,
                max_active_ms: 2_200,
            },
            ActionKind::Climb => TimingPolicy {
                sustained: false,
                onset_window_ms: 700,
                max_start_age_ms: 700,
                coast_expiry_ms: 550,
                max_active_ms: 2_600,
            },
            ActionKind::MeleeSwing => TimingPolicy {
                sustained: false,
                onset_window_ms: 550,
                max_start_age_ms: 550,
                coast_expiry_ms: 450,
                max_active_ms: 1_800,
            },
            ActionKind::FireBurst => TimingPolicy {
                sustained: false,
                onset_window_ms: 350,
                max_start_age_ms: 350,
                coast_expiry_ms: 300,
                max_active_ms: 600,
            },
            ActionKind::Reload => TimingPolicy {
                sustained: false,
                onset_window_ms: 1_200,
                max_start_age_ms: 1_200,
                coast_expiry_ms: 600,
                max_active_ms: 3_500,
            },
            ActionKind::UpperGesture => TimingPolicy {
                sustained: false,
                onset_window_ms: 600,
                max_start_age_ms: 600,
                coast_expiry_ms: 450,
                max_active_ms: 3_000,
            },
            ActionKind::VehicleEnter | ActionKind::VehicleExit => TimingPolicy {
                sustained: false,
                onset_window_ms: 900,
                max_start_age_ms: 900,
                coast_expiry_ms: 550,
                max_active_ms: 3_500,
            },
            ActionKind::HitReaction => TimingPolicy {
                sustained: false,
                onset_window_ms: 450,
                max_start_age_ms: 450,
                coast_expiry_ms: 400,
                max_active_ms: 1_500,
            },
        }
    }
}

/// Lifecycle phase of one replicated [`ActionRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ActionPhase {
    #[default]
    Active = 1,
    /// Graceful completion / natural exit (e.g., normal scenario exit, landing).
    Ending = 2,
    /// Abrupt interruption, preemption, or coast expiration.
    Cancelled = 3,
}

impl ActionPhase {
    pub const fn from_u8(v: u8) -> Option<ActionPhase> {
        match v {
            1 => Some(ActionPhase::Active),
            2 => Some(ActionPhase::Ending),
            3 => Some(ActionPhase::Cancelled),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, ActionPhase::Ending | ActionPhase::Cancelled)
    }
}

/// Auxiliary flags carried per [`ActionRecord`].
pub mod anim_flag {
    /// Action elapsed/expiry clock is frozen while the sender is `PAUSED`.
    pub const PAUSED_FROZEN: u8 = 1 << 0;
    /// Action may be cleanly preempted by higher-priority layers.
    pub const INTERRUPTIBLE: u8 = 1 << 1;
    /// Record was synthesized from Beta.1 `PlayerState` signals rather than direct Beta.2 capture.
    pub const BETA1_DERIVED: u8 = 1 << 2;
    /// Record was adopted from an initial join / reconnect snapshot.
    pub const FROM_SNAPSHOT: u8 = 1 << 3;
    /// Internal compact-wire bit indicating a non-zero `param_hash` follows on the wire.
    pub const HAS_PARAM: u8 = 1 << 4;
    pub const KNOWN: u8 = PAUSED_FROZEN | INTERRUPTIBLE | BETA1_DERIVED | FROM_SNAPSHOT | HAS_PARAM;
}

/// Snapshot-level flags on [`AnimLayerSnapshot`].
pub mod snap_flag {
    pub const PAUSED: u8 = 1 << 0;
    pub const BETA1_FALLBACK: u8 = 1 << 1;
    pub const INITIAL_SNAPSHOT: u8 = 1 << 2;
    pub const KNOWN: u8 = PAUSED | BETA1_FALLBACK | INITIAL_SNAPSHOT;
}

/// One validated, self-contained layer action record (no raw clips, no arbitrary task IDs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ActionRecord {
    pub layer: AnimLayer,
    pub kind: ActionKind,
    pub instance_id: u16,
    pub phase: ActionPhase,
    /// Relative elapsed time since local onset (ms, `0..=MAX_ACTION_ELAPSED_MS`), frozen while paused.
    pub elapsed_ms: u16,
    /// Semantic parameter scoped strictly to `kind` (`0` when unused).
    pub param_hash: u32,
    pub flags: u8,
}

impl ActionRecord {
    pub const fn is_well_formed(&self) -> bool {
        if matches!(self.kind, ActionKind::None) || self.instance_id == 0 || self.elapsed_ms > MAX_ACTION_ELAPSED_MS {
            return false;
        }
        if self.flags & !anim_flag::KNOWN != 0 {
            return false;
        }
        match self.kind.layer() {
            Some(l) if l as u8 == self.layer as u8 => {}
            _ => return false,
        }
        if self.param_hash != 0 && !self.kind.accepts_param() {
            return false;
        }
        true
    }
}

/// Fixed-capacity `Copy` wire representation of [`AnimLayerSnapshot`] carried inline
/// in Wire `v27` [`PlayerState`] and reliably in `ReliableMsg::AnimSnapshot`.
///
/// An all-zero (`is_empty() == true`) snapshot represents absent Option B data
/// (`0` extra bytes on the wire -> receiver falls back cleanly to Beta.1 / Option A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnimWireSnapshot {
    pub epoch: u32,
    pub flags: u8,
    pub active_len: u8,
    pub edge_len: u8,
    pub active: [ActionRecord; LAYER_COUNT],
    pub edges: [ActionRecord; MAX_RECENT_EDGES],
}

impl AnimWireSnapshot {
    pub const fn is_empty(&self) -> bool {
        self.epoch == 0 && self.flags == 0 && self.active_len == 0 && self.edge_len == 0
    }

    pub fn active_slice(&self) -> &[ActionRecord] {
        &self.active[..usize::from(self.active_len).min(LAYER_COUNT)]
    }

    pub fn edge_slice(&self) -> &[ActionRecord] {
        &self.edges[..usize::from(self.edge_len).min(MAX_RECENT_EDGES)]
    }

    pub fn is_paused(&self) -> bool {
        self.flags & snap_flag::PAUSED != 0
    }

    pub fn from_snapshot(snap: &AnimLayerSnapshot) -> Self {
        let mut out = Self {
            epoch: snap.epoch.max(1),
            flags: snap.flags & snap_flag::KNOWN,
            active_len: 0,
            edge_len: 0,
            active: [ActionRecord::default(); LAYER_COUNT],
            edges: [ActionRecord::default(); MAX_RECENT_EDGES],
        };
        for rec in snap.active.iter().copied().flatten() {
            let idx = usize::from(out.active_len);
            if idx < LAYER_COUNT {
                out.active[idx] = rec;
                out.active_len += 1;
            }
        }
        for &edge in snap.recent_edges.iter().take(MAX_RECENT_EDGES) {
            let idx = usize::from(out.edge_len);
            out.edges[idx] = edge;
            out.edge_len += 1;
        }
        out
    }

    pub fn to_snapshot(&self) -> AnimLayerSnapshot {
        if self.is_empty() {
            return AnimLayerSnapshot::default();
        }
        let mut active = [None; LAYER_COUNT];
        for &rec in self.active_slice() {
            active[rec.layer.index()] = Some(rec);
        }
        AnimLayerSnapshot {
            epoch: self.epoch,
            flags: self.flags,
            active,
            recent_edges: self.edge_slice().to_vec(),
        }
    }

    pub fn is_well_formed(&self) -> bool {
        if self.is_empty() {
            return true;
        }
        if self.epoch == 0
            || self.flags & !snap_flag::KNOWN != 0
            || usize::from(self.active_len) > LAYER_COUNT
            || usize::from(self.edge_len) > MAX_RECENT_EDGES
        {
            return false;
        }
        let mut seen_layers = 0u8;
        for &rec in self.active_slice() {
            if !rec.is_well_formed() || rec.phase != ActionPhase::Active {
                return false;
            }
            let bit = 1u8 << rec.layer.index();
            if seen_layers & bit != 0 {
                return false;
            }
            seen_layers |= bit;
        }
        let edges = self.edge_slice();
        for (idx, edge) in edges.iter().enumerate() {
            if !edge.is_well_formed() {
                return false;
            }
            if edges[..idx]
                .iter()
                .any(|o| o.layer == edge.layer && o.instance_id == edge.instance_id && o.phase == edge.phase)
            {
                return false;
            }
        }
        true
    }

    pub fn aged_for_initial_snapshot(&self, age_ms: u64) -> Self {
        if self.is_empty() {
            return Self::default();
        }
        Self::from_snapshot(&self.to_snapshot().aged_for_initial_snapshot(age_ms))
    }

    /// Sanitizes an unpaused snapshot when the local game freezes into `pflag::PAUSED`
    /// (e.g., script-thread pause via `pause::freeze` while `LocalAnimSlot` stopped updating):
    /// drops non-sustained finite impulses, clears `edges`, sets `snap_flag::PAUSED`, and marks
    /// remaining sustained layers `anim_flag::PAUSED_FROZEN` so pre-pause pulses never replay late.
    pub fn freeze_for_pause(&self) -> Self {
        if self.is_empty() || !self.is_well_formed() {
            return Self::default();
        }
        let mut out = Self {
            epoch: self.epoch,
            flags: (self.flags & snap_flag::KNOWN) | snap_flag::PAUSED,
            active_len: 0,
            edge_len: 0,
            active: [ActionRecord::default(); LAYER_COUNT],
            edges: [ActionRecord::default(); MAX_RECENT_EDGES],
        };
        for &rec in self.active_slice() {
            if rec.kind.policy().sustained {
                let mut frozen = rec;
                frozen.flags |= anim_flag::PAUSED_FROZEN;
                out.active[usize::from(out.active_len)] = frozen;
                out.active_len += 1;
            }
        }
        out
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.is_empty() || !self.is_well_formed() {
            return None;
        }
        encode_anim_snapshot(&self.to_snapshot())
    }

    pub fn decode_prefix(bytes: &[u8]) -> Result<(Self, usize), DecodeError> {
        let (snap, used) = decode_anim_snapshot_prefix(bytes)?;
        Ok((Self::from_snapshot(&snap), used))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let snap = decode_anim_snapshot(bytes)?;
        Ok(Self::from_snapshot(&snap))
    }
}

/// Compact concurrent animation layer snapshot + redundant recent edge/cancel trail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnimLayerSnapshot {
    /// Sender session/run epoch (changes on reconnect so `instance_id` restarts cleanly).
    pub epoch: u32,
    pub flags: u8,
    pub active: [Option<ActionRecord>; LAYER_COUNT],
    pub recent_edges: Vec<ActionRecord>,
}

impl AnimLayerSnapshot {
    pub fn is_paused(&self) -> bool {
        self.flags & snap_flag::PAUSED != 0
    }

    pub fn is_beta1_fallback(&self) -> bool {
        self.flags & snap_flag::BETA1_FALLBACK != 0
    }

    pub fn is_initial_snapshot(&self) -> bool {
        self.flags & snap_flag::INITIAL_SNAPSHOT != 0
    }

    pub fn active_count(&self) -> usize {
        self.active.iter().filter(|s| s.is_some()).count()
    }

    pub fn is_well_formed(&self) -> bool {
        if self.flags & !snap_flag::KNOWN != 0 || self.recent_edges.len() > MAX_RECENT_EDGES {
            return false;
        }
        for (i, slot) in self.active.iter().enumerate() {
            if let Some(rec) = slot
                && (!rec.is_well_formed() || rec.layer.index() != i || rec.phase != ActionPhase::Active)
            {
                return false;
            }
        }
        for (idx, edge) in self.recent_edges.iter().enumerate() {
            if !edge.is_well_formed() {
                return false;
            }
            if self.recent_edges[..idx]
                .iter()
                .any(|o| o.layer == edge.layer && o.instance_id == edge.instance_id && o.phase == edge.phase)
            {
                return false;
            }
        }
        true
    }

    /// Prepares a server-cached snapshot for late-join / reconnect delivery after `age_ms`
    /// of server-side residence: advances relative `elapsed_ms` (unless paused), drops finite
    /// impulses that have already expired, and marks `INITIAL_SNAPSHOT` + `FROM_SNAPSHOT`.
    pub fn aged_for_initial_snapshot(&self, age_ms: u64) -> AnimLayerSnapshot {
        let mut out = AnimLayerSnapshot {
            epoch: self.epoch,
            flags: (self.flags & snap_flag::KNOWN) | snap_flag::INITIAL_SNAPSHOT,
            active: [None; LAYER_COUNT],
            recent_edges: Vec::new(),
        };
        let add = if self.is_paused() {
            0u16
        } else {
            age_ms.min(u64::from(MAX_ACTION_ELAPSED_MS)) as u16
        };
        for (i, slot) in self.active.iter().enumerate() {
            let Some(mut rec) = *slot else { continue };
            let policy = rec.kind.policy();
            let new_elapsed = rec.elapsed_ms.saturating_add(add).min(MAX_ACTION_ELAPSED_MS);
            if !policy.sustained && (self.is_paused() || new_elapsed > policy.max_start_age_ms) {
                continue;
            }
            rec.elapsed_ms = new_elapsed;
            rec.flags |= anim_flag::FROM_SNAPSHOT;
            out.active[i] = Some(rec);
        }
        out
    }
}

/// Verified engine observation fed per tick into [`SenderAnimTracker`].
///
/// Contains strictly compact semantic layer states and read-only `TaskSig`
/// evidence — never clip strings, raw task pointers, or fabricated phase floats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalAnimObservation {
    pub base_kind: ActionKind,
    pub base_hash: u32,
    pub stance_kind: ActionKind,
    pub stance_hash: u32,
    pub upper_kind: ActionKind,
    pub upper_hash: u32,
    pub upper_retrigger: bool,
    pub full_kind: ActionKind,
    pub full_hash: u32,
    pub full_retrigger: bool,
    pub full_abrupt_cancel: bool,
    pub paused: bool,
    pub beta1_derived: bool,
    pub task_sig: TaskSig,
}

impl LocalAnimObservation {
    /// Derives a concurrent [`LocalAnimObservation`] strictly from Beta.1 [`PlayerState`]
    /// fields (`pflag`, `mflag`, `scenario_hash`, `weapon_hash`, `shots`, `move_speed`,
    /// and verified read-only `TASK_RELOAD_ID`) without inventing any missing signals.
    pub fn from_beta1_player_state(st: &PlayerState, prev_shots: Option<u8>) -> LocalAnimObservation {
        let paused = st.has(pflag::PAUSED);
        let in_veh = st.has(pflag::IN_VEHICLE);
        let on_deck = !in_veh && st.has(pflag::ON_DECK);
        let downed = st.has(pflag::DEAD);
        let ragdoll = !downed && st.has(pflag::RAGDOLL);
        let swimming = !in_veh && !on_deck && st.has(pflag::SWIMMING);
        let moving = !in_veh && (st.move_speed >= BETA1_MOVE_SPEED_EPS || st.vel[0].hypot(st.vel[1]) >= BETA1_MOVE_SPEED_EPS);

        let (base_kind, base_hash) = if downed {
            (ActionKind::Downed, 0)
        } else if ragdoll {
            (ActionKind::Ragdoll, 0)
        } else if in_veh {
            (ActionKind::VehicleSeat, u32::from(st.seat as u8))
        } else if on_deck {
            (ActionKind::OnDeck, 0)
        } else if swimming {
            let sub = u32::from(st.move_sub & (mflag::UNDERWATER | mflag::DIVING));
            (ActionKind::Swim, sub)
        } else if moving {
            (ActionKind::Move, 0)
        } else {
            (ActionKind::None, 0)
        };

        let (stance_kind, stance_hash) = if in_veh || downed || ragdoll || swimming {
            (ActionKind::None, 0)
        } else if st.move_sub & mflag::CLIPSET != 0 && st.flags & pflag::HASH_CARRIERS == 0 && st.scenario_hash != 0 {
            (ActionKind::Clipset, st.scenario_hash)
        } else if st.move_sub & mflag::IN_COVER != 0 {
            (ActionKind::Cover, 0)
        } else if st.has(pflag::CROUCH) {
            (ActionKind::Crouch, 0)
        } else {
            (ActionKind::None, 0)
        };

        let fired_new_shot = prev_shots.is_some_and(|p| p != st.shots);
        let reloading = !downed && !ragdoll && st.tasks.contains(TASK_RELOAD_ID);
        let (upper_kind, upper_hash, upper_retrigger) = if downed || ragdoll {
            (ActionKind::None, 0, false)
        } else if reloading {
            (ActionKind::Reload, st.weapon_hash, false)
        } else if fired_new_shot {
            (ActionKind::FireBurst, st.weapon_hash, true)
        } else if st.has(pflag::AIM) {
            (ActionKind::Aim, st.weapon_hash, false)
        } else {
            (ActionKind::None, 0, false)
        };

        let climbing = !in_veh && !on_deck && st.has(pflag::CLIMBING);
        let (full_kind, full_hash) = if downed || ragdoll || in_veh || on_deck {
            (ActionKind::None, 0)
        } else if climbing && st.move_sub & mflag::LADDER != 0 {
            (ActionKind::Ladder, 0)
        } else if climbing && st.move_sub & mflag::VAULTING != 0 {
            (ActionKind::Vault, 0)
        } else if climbing {
            (ActionKind::Climb, 0)
        } else if st.has(pflag::MELEE) {
            (ActionKind::MeleeSwing, st.scenario_hash)
        } else if st.has(pflag::SCENARIO) {
            (ActionKind::Scenario, st.scenario_hash)
        } else if st.has(pflag::JUMPING) {
            (ActionKind::Jump, 0)
        } else {
            (ActionKind::None, 0)
        };

        LocalAnimObservation {
            base_kind,
            base_hash,
            stance_kind,
            stance_hash,
            upper_kind,
            upper_hash,
            upper_retrigger,
            full_kind,
            full_hash,
            full_retrigger: false,
            full_abrupt_cancel: downed || ragdoll,
            paused,
            beta1_derived: true,
            task_sig: st.tasks,
        }
    }

    fn layer_spec(&self, layer: AnimLayer) -> (ActionKind, u32, bool, bool) {
        match layer {
            AnimLayer::BaseLocomotion => (self.base_kind, self.base_hash, false, false),
            AnimLayer::StanceModifier => (self.stance_kind, self.stance_hash, false, false),
            AnimLayer::UpperBodyAction => (self.upper_kind, self.upper_hash, self.upper_retrigger, false),
            AnimLayer::FullBodyAction => (self.full_kind, self.full_hash, self.full_retrigger, self.full_abrupt_cancel),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TrackedSenderSlot {
    record: ActionRecord,
    accum_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct RecentEdge {
    record: ActionRecord,
    recorded_at_ms: u64,
    onset_accum_ms: u64,
}

/// Local sender-side tracker converting verified per-tick engine observations into
/// monotonic `instance_id`s, pause-frozen relative `elapsed_ms`, and a redundant
/// windowed edge/cancel trail for UDP loss resilience.
#[derive(Debug, Clone)]
pub struct SenderAnimTracker {
    epoch: u32,
    next_id: u16,
    last_now_ms: Option<u64>,
    slots: [Option<TrackedSenderSlot>; LAYER_COUNT],
    edges: VecDeque<RecentEdge>,
}

impl SenderAnimTracker {
    pub fn new(epoch: u32) -> SenderAnimTracker {
        SenderAnimTracker {
            epoch: epoch.max(1),
            next_id: 1,
            last_now_ms: None,
            slots: [None; LAYER_COUNT],
            edges: VecDeque::with_capacity(MAX_RECENT_EDGES * 2),
        }
    }

    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    pub fn reset(&mut self, new_epoch: u32) {
        *self = SenderAnimTracker::new(new_epoch);
    }

    fn alloc_id(&mut self) -> u16 {
        let id = self.next_id;
        self.next_id = next_instance_id(self.next_id);
        id
    }

    fn push_edge(&mut self, now_ms: u64, record: ActionRecord, onset_accum_ms: u64) {
        // Deduplicate exact (layer, instance_id, phase) while keeping newest timestamp.
        self.edges
            .retain(|e| !(e.record.layer == record.layer && e.record.instance_id == record.instance_id && e.record.phase == record.phase));
        while self.edges.len() >= MAX_RECENT_EDGES {
            self.edges.pop_front();
        }
        self.edges.push_back(RecentEdge { record, recorded_at_ms: now_ms, onset_accum_ms });
    }

    /// Advances sender tracking for one tick and emits a compact [`AnimLayerSnapshot`].
    pub fn step(&mut self, now_ms: u64, obs: &LocalAnimObservation) -> AnimLayerSnapshot {
        let dt_ms = self.last_now_ms.map_or(0, |prev| now_ms.saturating_sub(prev));
        self.last_now_ms = Some(now_ms);
        let active_dt = if obs.paused { 0 } else { dt_ms };

        let abrupt_global = matches!(obs.base_kind, ActionKind::Downed | ActionKind::Ragdoll);

        for layer in AnimLayer::ALL {
            let idx = layer.index();
            let (raw_kind, raw_hash, retrigger, abrupt_layer) = obs.layer_spec(layer);
            // Enforce strict layer ownership: ignore mismatched kinds safely.
            let desired_kind = if raw_kind.layer() == Some(layer) { raw_kind } else { ActionKind::None };
            let desired_hash = if desired_kind.accepts_param() { raw_hash } else { 0 };
            let base_flags = (if obs.paused { anim_flag::PAUSED_FROZEN } else { 0 })
                | (if obs.beta1_derived { anim_flag::BETA1_DERIVED } else { 0 })
                | anim_flag::INTERRUPTIBLE
                | (if desired_hash != 0 { anim_flag::HAS_PARAM } else { 0 });

            match (self.slots[idx], desired_kind) {
                (None, ActionKind::None) => {}
                (None, kind) => {
                    let id = self.alloc_id();
                    let rec = ActionRecord {
                        layer,
                        kind,
                        instance_id: id,
                        phase: ActionPhase::Active,
                        elapsed_ms: 0,
                        param_hash: desired_hash,
                        flags: base_flags,
                    };
                    self.slots[idx] = Some(TrackedSenderSlot { record: rec, accum_ms: 0 });
                    // Only brief/finite impulses need an Active onset edge in `recent_edges`;
                    // sustained actions stay visible in `active[]` and emit terminal edges on exit.
                    if !kind.policy().sustained {
                        self.push_edge(now_ms, rec, 0);
                    }
                }
                (Some(mut cur), ActionKind::None) => {
                    cur.accum_ms = cur.accum_ms.saturating_add(active_dt);
                    let elapsed_ms = cur.accum_ms.min(u64::from(MAX_ACTION_ELAPSED_MS)) as u16;
                    let phase = if abrupt_global || abrupt_layer { ActionPhase::Cancelled } else { ActionPhase::Ending };
                    let term = ActionRecord {
                        phase,
                        elapsed_ms,
                        flags: (cur.record.flags & !anim_flag::PAUSED_FROZEN)
                            | if obs.paused { anim_flag::PAUSED_FROZEN } else { 0 },
                        ..cur.record
                    };
                    self.slots[idx] = None;
                    self.push_edge(now_ms, term, cur.accum_ms);
                }
                (Some(mut cur), kind) => {
                    let param_reentry = cur.record.kind == kind
                        && kind.param_change_reenters()
                        && cur.record.param_hash != desired_hash;
                    if cur.record.kind == kind && !retrigger && !param_reentry {
                        cur.accum_ms = cur.accum_ms.saturating_add(active_dt);
                        cur.record.elapsed_ms = cur.accum_ms.min(u64::from(MAX_ACTION_ELAPSED_MS)) as u16;
                        cur.record.param_hash = desired_hash;
                        cur.record.flags = base_flags;
                        self.slots[idx] = Some(cur);
                    } else {
                        // Terminate prior episode and start a fresh monotonic instance_id.
                        cur.accum_ms = cur.accum_ms.saturating_add(active_dt);
                        let old_elapsed = cur.accum_ms.min(u64::from(MAX_ACTION_ELAPSED_MS)) as u16;
                        let end_phase = if abrupt_global || abrupt_layer { ActionPhase::Cancelled } else { ActionPhase::Ending };
                        let term = ActionRecord {
                            phase: end_phase,
                            elapsed_ms: old_elapsed,
                            ..cur.record
                        };
                        self.push_edge(now_ms, term, cur.accum_ms);

                        let id = self.alloc_id();
                        let rec = ActionRecord {
                            layer,
                            kind,
                            instance_id: id,
                            phase: ActionPhase::Active,
                            elapsed_ms: 0,
                            param_hash: desired_hash,
                            flags: base_flags,
                        };
                        self.slots[idx] = Some(TrackedSenderSlot { record: rec, accum_ms: 0 });
                        if !kind.policy().sustained {
                            self.push_edge(now_ms, rec, 0);
                        }
                    }
                }
            }
        }

        // Advance recent edge ages while running; clear pre-pause transient edges while paused
        // so frozen time can NEVER hold a brief impulse across a long pause and replay it late.
        if !obs.paused {
            for e in &mut self.edges {
                e.onset_accum_ms = e.onset_accum_ms.saturating_add(active_dt);
            }
            self.edges
                .retain(|e| now_ms.saturating_sub(e.recorded_at_ms) <= EDGE_REDUNDANCY_MS);
        } else {
            self.edges.clear();
        }

        let mut active = [None; LAYER_COUNT];
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(s) = slot {
                active[i] = Some(s.record);
            }
        }
        let recent_edges: Vec<ActionRecord> = self
            .edges
            .iter()
            .take(MAX_RECENT_EDGES)
            .map(|e| {
                let mut rec = e.record;
                rec.elapsed_ms = e.onset_accum_ms.min(u64::from(MAX_ACTION_ELAPSED_MS)) as u16;
                if obs.paused {
                    rec.flags |= anim_flag::PAUSED_FROZEN;
                } else {
                    rec.flags &= !anim_flag::PAUSED_FROZEN;
                }
                rec
            })
            .collect();

        let mut flags = 0u8;
        if obs.paused {
            flags |= snap_flag::PAUSED;
        }
        if obs.beta1_derived {
            flags |= snap_flag::BETA1_FALLBACK;
        }
        AnimLayerSnapshot { epoch: self.epoch, flags, active, recent_edges }
    }

    /// Convenience adapter driving [`SenderAnimTracker::step`] directly from Beta.1 [`PlayerState`].
    pub fn step_from_beta1(&mut self, now_ms: u64, st: &PlayerState, prev_shots: Option<u8>) -> AnimLayerSnapshot {
        let obs = LocalAnimObservation::from_beta1_player_state(st, prev_shots);
        self.step(now_ms, &obs)
    }
}

/// Result of ingesting one [`AnimLayerSnapshot`] into [`ReceiverAnimReconciler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    Accepted,
    EpochReset,
    DroppedInvalid,
    DroppedOutOfOrder,
}

/// Per-layer command emitted to the DLL / native controller layer by [`ReceiverAnimReconciler::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayerCommand {
    #[default]
    Idle,
    /// Fresh onset: trigger the native action/transition once.
    Start(ActionRecord),
    /// Late-join / reconnect steady state: enter hold directly without stale onset impulse.
    AdoptHold(ActionRecord),
    /// Maintain active layer (and apply any continuous parameter update).
    Keep(ActionRecord),
    /// Graceful completion / natural exit.
    End(ActionRecord),
    /// Abrupt cancellation, dominance preemption, or bounded coast expiry.
    Cancel(ActionRecord),
}

impl LayerCommand {
    pub fn record(&self) -> Option<ActionRecord> {
        match *self {
            LayerCommand::Idle => None,
            LayerCommand::Start(r)
            | LayerCommand::AdoptHold(r)
            | LayerCommand::Keep(r)
            | LayerCommand::End(r)
            | LayerCommand::Cancel(r) => Some(r),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, LayerCommand::Start(_) | LayerCommand::AdoptHold(_) | LayerCommand::Keep(_))
    }
}

/// Resolved per-tick concurrent commands for all 4 layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayerDirectives {
    pub base: LayerCommand,
    pub stance: LayerCommand,
    pub upper: LayerCommand,
    pub full: LayerCommand,
    pub paused: bool,
    pub beta1_fallback_active: bool,
}

impl LayerDirectives {
    pub const fn for_layer(&self, layer: AnimLayer) -> LayerCommand {
        match layer {
            AnimLayer::BaseLocomotion => self.base,
            AnimLayer::StanceModifier => self.stance,
            AnimLayer::UpperBodyAction => self.upper,
            AnimLayer::FullBodyAction => self.full,
        }
    }

    pub fn active_layer_count(&self) -> usize {
        AnimLayer::ALL.iter().filter(|&&l| self.for_layer(l).is_active()).count()
    }
}

#[derive(Debug, Clone, Copy)]
struct ActiveRemoteSlot {
    record: ActionRecord,
    last_refresh_ms: u64,
    active_accum_ms: u64,
    started_emitted: bool,
    adopted: bool,
}

#[derive(Debug, Clone, Default)]
struct ReceiverLayerState {
    current: Option<ActiveRemoteSlot>,
    highest_id: Option<u16>,
    seen_started: VecDeque<u16>,
    seen_closed: VecDeque<u16>,
    queued_cmds: VecDeque<LayerCommand>,
}

impl ReceiverLayerState {
    fn has_started(&self, id: u16) -> bool {
        self.seen_started.contains(&id)
    }

    fn has_closed(&self, id: u16) -> bool {
        self.seen_closed.contains(&id)
    }

    fn mark_started(&mut self, id: u16) {
        if !self.has_started(id) {
            if self.seen_started.len() >= MAX_SEEN_IDS {
                self.seen_started.pop_front();
            }
            self.seen_started.push_back(id);
        }
        if self.highest_id.is_none_or(|h| seq16_gt(id, h)) {
            self.highest_id = Some(id);
        }
    }

    fn mark_closed(&mut self, id: u16) {
        if !self.has_closed(id) {
            if self.seen_closed.len() >= MAX_SEEN_IDS {
                self.seen_closed.pop_front();
            }
            self.seen_closed.push_back(id);
        }
        if self.highest_id.is_none_or(|h| seq16_gt(id, h)) {
            self.highest_id = Some(id);
        }
    }

    fn is_stale_id(&self, id: u16) -> bool {
        if self.has_closed(id) {
            return true;
        }
        if let Some(cur) = self.current
            && cur.record.instance_id == id
        {
            return false;
        }
        self.highest_id.is_some_and(|h| id == h || seq16_gt(h, id))
    }

    fn enqueue_cmd(&mut self, cmd: LayerCommand) {
        if self.queued_cmds.len() >= 8 {
            self.queued_cmds.pop_front();
        }
        self.queued_cmds.push_back(cmd);
    }
}

/// Remote receiver-side concurrent layer reconciler.
///
/// Handles packet ordering, epoch resets on reconnect, deduplication by
/// `(epoch, layer, instance_id)`, brief activation survival via `recent_edges`,
/// late-join `AdoptHold`, pause-frozen timers, bounded coast expiry, and explicit
/// cross-layer dominance resolution.
#[derive(Debug, Clone, Default)]
pub struct ReceiverAnimReconciler {
    epoch: Option<u32>,
    last_pkt_num: Option<u32>,
    last_step_ms: Option<u64>,
    paused: bool,
    beta1_fallback: bool,
    layers: [ReceiverLayerState; LAYER_COUNT],
}

impl ReceiverAnimReconciler {
    pub fn new() -> ReceiverAnimReconciler {
        ReceiverAnimReconciler::default()
    }

    pub fn reset(&mut self) {
        *self = ReceiverAnimReconciler::default();
    }

    pub fn epoch(&self) -> Option<u32> {
        self.epoch
    }

    /// Ingests one compact [`AnimLayerSnapshot`] with optional server packet number
    /// and estimated one-way transit+jitter latency (`est_one_way_ms`).
    pub fn ingest(
        &mut self,
        pkt_num: Option<u32>,
        recv_ms: u64,
        est_one_way_ms: u16,
        snap: &AnimLayerSnapshot,
    ) -> IngestOutcome {
        if !snap.is_well_formed() {
            return IngestOutcome::DroppedInvalid;
        }

        let mut outcome = IngestOutcome::Accepted;
        if self.epoch != Some(snap.epoch) {
            if self.epoch.is_some() {
                // Epoch changed (sender reconnected with a fresh run): close prior live layers cleanly once.
                for layer in AnimLayer::ALL {
                    let st = &mut self.layers[layer.index()];
                    let prev_cur = st.current.take();
                    st.highest_id = None;
                    st.seen_started.clear();
                    st.seen_closed.clear();
                    st.queued_cmds.clear();
                    if let Some(cur) = prev_cur {
                        let cancel_rec = ActionRecord { phase: ActionPhase::Cancelled, ..cur.record };
                        st.enqueue_cmd(LayerCommand::Cancel(cancel_rec));
                    }
                }
                outcome = IngestOutcome::EpochReset;
            }
            self.epoch = Some(snap.epoch);
            self.last_pkt_num = pkt_num;
        } else if let (Some(p), Some(prev)) = (pkt_num, self.last_pkt_num) {
            if !seq_gt(p, prev) {
                return IngestOutcome::DroppedOutOfOrder;
            }
            self.last_pkt_num = Some(p);
        } else if pkt_num.is_some() {
            self.last_pkt_num = pkt_num;
        }

        self.paused = snap.is_paused();
        self.beta1_fallback = snap.is_beta1_fallback();
        let initial = snap.is_initial_snapshot();

        // 1. Pre-scan recent_edges to detect cancelled instances BEFORE starting them,
        //    and recover brief impulses that started+ended during packet loss.
        let mut cancelled_in_batch: Vec<(AnimLayer, u16)> = Vec::new();
        let mut ended_in_batch: Vec<(AnimLayer, ActionRecord)> = Vec::new();
        for edge in &snap.recent_edges {
            if edge.phase == ActionPhase::Cancelled {
                cancelled_in_batch.push((edge.layer, edge.instance_id));
            } else if edge.phase == ActionPhase::Ending {
                ended_in_batch.push((edge.layer, *edge));
            }
        }

        for edge in &snap.recent_edges {
            let st = &mut self.layers[edge.layer.index()];
            let eff_age = edge.elapsed_ms.saturating_add(est_one_way_ms).min(MAX_ACTION_ELAPSED_MS);
            let policy = edge.kind.policy();
            match edge.phase {
                ActionPhase::Active => {
                    let aborted_now = cancelled_in_batch.contains(&(edge.layer, edge.instance_id));
                    if aborted_now {
                        // Aborted before receiver ever started it: mark closed with zero phantom start.
                        if !st.has_started(edge.instance_id) && !st.has_closed(edge.instance_id) {
                            st.mark_closed(edge.instance_id);
                        }
                        continue;
                    }
                    // If this brief impulse is NOT currently active in `snap.active` (already ended
                    // during packet loss), recover it once if still fresh and triggerable!
                    let in_active_now = snap.active[edge.layer.index()]
                        .is_some_and(|a| a.instance_id == edge.instance_id);
                    if !in_active_now && !st.has_started(edge.instance_id) && !st.has_closed(edge.instance_id) {
                        if !initial
                            && !snap.is_paused()
                            && edge.kind.trigger_brief_completed()
                            && eff_age <= policy.max_start_age_ms
                        {
                            let mut start_rec = *edge;
                            start_rec.elapsed_ms = eff_age;
                            st.mark_started(edge.instance_id);
                            st.enqueue_cmd(LayerCommand::Start(start_rec));
                            if let Some((_, end_rec)) = ended_in_batch
                                .iter()
                                .find(|(l, r)| *l == edge.layer && r.instance_id == edge.instance_id)
                            {
                                st.mark_closed(edge.instance_id);
                                st.enqueue_cmd(LayerCommand::End(*end_rec));
                            }
                        } else {
                            // Expired brief edge (e.g., stale or non-triggerable): mark closed without replay.
                            st.mark_closed(edge.instance_id);
                        }
                    }
                }
                ActionPhase::Ending | ActionPhase::Cancelled => {
                    if st.has_closed(edge.instance_id) {
                        continue;
                    }
                    if let Some(cur) = st.current
                        && cur.record.instance_id == edge.instance_id
                    {
                        st.current = None;
                        st.mark_closed(edge.instance_id);
                        if !cur.started_emitted {
                            if edge.phase == ActionPhase::Ending && cur.record.kind.trigger_brief_completed() {
                                st.enqueue_cmd(LayerCommand::Start(cur.record));
                                st.enqueue_cmd(LayerCommand::End(*edge));
                            }
                            // Aborted (Cancelled) before Start ever emitted: drop silently with zero phantom start.
                        } else {
                            let cmd = if edge.phase == ActionPhase::Cancelled {
                                LayerCommand::Cancel(*edge)
                            } else {
                                LayerCommand::End(*edge)
                            };
                            st.enqueue_cmd(cmd);
                        }
                    } else if edge.phase == ActionPhase::Ending
                        && !initial
                        && !snap.is_paused()
                        && !st.has_started(edge.instance_id)
                        && !cancelled_in_batch.contains(&(edge.layer, edge.instance_id))
                        && edge.kind.trigger_brief_completed()
                        && eff_age <= policy.max_start_age_ms
                    {
                        // Only the Ending edge survived in recent_edges (Active edge aged out of 4-slot cap):
                        // recover brief impulse once, then immediately close it.
                        let mut start_rec = *edge;
                        start_rec.phase = ActionPhase::Active;
                        start_rec.elapsed_ms = eff_age;
                        st.mark_started(edge.instance_id);
                        st.mark_closed(edge.instance_id);
                        st.enqueue_cmd(LayerCommand::Start(start_rec));
                        st.enqueue_cmd(LayerCommand::End(*edge));
                    } else {
                        st.mark_closed(edge.instance_id);
                    }
                }
            }
        }

        // 2. Reconcile active slots across all 4 concurrent layers.
        for layer in AnimLayer::ALL {
            let idx = layer.index();
            let st = &mut self.layers[idx];
            match snap.active[idx] {
                Some(mut incoming) => {
                    let eff_age = if snap.is_paused() {
                        incoming.elapsed_ms
                    } else {
                        incoming.elapsed_ms.saturating_add(est_one_way_ms).min(MAX_ACTION_ELAPSED_MS)
                    };
                    incoming.elapsed_ms = eff_age;
                    let policy = incoming.kind.policy();

                    // Same active instance continuing: refresh without re-triggering Start!
                    if let Some(mut cur) = st.current
                        && cur.record.instance_id == incoming.instance_id
                    {
                        cur.record.param_hash = incoming.param_hash;
                        cur.record.flags = incoming.flags;
                        cur.record.elapsed_ms = eff_age;
                        cur.last_refresh_ms = recv_ms;
                        st.current = Some(cur);
                        continue;
                    }

                    // Already closed or older than high-water mark: ignore (zero duplicates/resurrections).
                    if st.is_stale_id(incoming.instance_id) {
                        continue;
                    }

                    // If a different older action was active on this layer, close it once cleanly.
                    if let Some(prev_cur) = st.current.take()
                        && !st.has_closed(prev_cur.record.instance_id)
                    {
                        st.mark_closed(prev_cur.record.instance_id);
                        if !prev_cur.started_emitted {
                            if prev_cur.record.kind.trigger_brief_completed() {
                                st.enqueue_cmd(LayerCommand::Start(prev_cur.record));
                                let end_rec = ActionRecord { phase: ActionPhase::Ending, ..prev_cur.record };
                                st.enqueue_cmd(LayerCommand::End(end_rec));
                            }
                        } else {
                            let end_rec = ActionRecord { phase: ActionPhase::Ending, ..prev_cur.record };
                            st.enqueue_cmd(LayerCommand::End(end_rec));
                        }
                    }

                    // Decide Start vs. AdoptHold vs. Suppress Stale/Paused Finite Impulse.
                    if !policy.sustained && (snap.is_paused() || eff_age > policy.max_start_age_ms) {
                        st.mark_closed(incoming.instance_id);
                        continue;
                    }
                    let adopt = policy.sustained && (initial || snap.is_paused() || eff_age > policy.onset_window_ms);
                    if adopt {
                        incoming.flags |= anim_flag::FROM_SNAPSHOT;
                    }
                    st.mark_started(incoming.instance_id);
                    st.current = Some(ActiveRemoteSlot {
                        record: incoming,
                        last_refresh_ms: recv_ms,
                        active_accum_ms: u64::from(eff_age),
                        started_emitted: false,
                        adopted: adopt,
                    });
                }
                None => {
                    // Sender reports layer idle; close any still-open local layer once.
                    if let Some(prev_cur) = st.current.take()
                        && !st.has_closed(prev_cur.record.instance_id)
                    {
                        st.mark_closed(prev_cur.record.instance_id);
                        if !prev_cur.started_emitted {
                            if prev_cur.record.kind.trigger_brief_completed() {
                                st.enqueue_cmd(LayerCommand::Start(prev_cur.record));
                                let end_rec = ActionRecord { phase: ActionPhase::Ending, ..prev_cur.record };
                                st.enqueue_cmd(LayerCommand::End(end_rec));
                            }
                        } else {
                            let end_rec = ActionRecord { phase: ActionPhase::Ending, ..prev_cur.record };
                            st.enqueue_cmd(LayerCommand::End(end_rec));
                        }
                    }
                }
            }
        }

        outcome
    }

    /// Evaluates timers (frozen while paused), bounded coast expiration, and
    /// cross-layer dominance/conflict rules, returning one directive per layer.
    pub fn step(&mut self, now_ms: u64) -> LayerDirectives {
        let dt_ms = self.last_step_ms.map_or(0, |prev| now_ms.saturating_sub(prev));
        self.last_step_ms = Some(now_ms);

        let mut raw = [LayerCommand::Idle; LAYER_COUNT];

        for layer in AnimLayer::ALL {
            let idx = layer.index();
            let st = &mut self.layers[idx];

            // Drain one queued transition/brief command first so rapid transitions never get overwritten.
            if let Some(queued) = st.queued_cmds.pop_front() {
                raw[idx] = queued;
                // Keep active slot clock fresh while paused even on queued ticks.
                if let Some(cur) = st.current.as_mut()
                    && self.paused
                {
                    cur.last_refresh_ms = cur.last_refresh_ms.saturating_add(dt_ms);
                }
                continue;
            }

            let Some(mut cur) = st.current else {
                raw[idx] = LayerCommand::Idle;
                continue;
            };

            let policy = cur.record.kind.policy();
            if self.paused {
                cur.last_refresh_ms = cur.last_refresh_ms.saturating_add(dt_ms);
                cur.record.flags |= anim_flag::PAUSED_FROZEN;
            } else {
                cur.record.flags &= !anim_flag::PAUSED_FROZEN;
                cur.active_accum_ms = cur.active_accum_ms.saturating_add(dt_ms);
                cur.record.elapsed_ms = cur.active_accum_ms.min(u64::from(MAX_ACTION_ELAPSED_MS)) as u16;
                let silent_ms = now_ms.saturating_sub(cur.last_refresh_ms);
                let coast_expired = silent_ms >= u64::from(policy.coast_expiry_ms);
                let max_cap_expired = policy.max_active_ms > 0 && cur.active_accum_ms >= u64::from(policy.max_active_ms);
                if coast_expired || max_cap_expired {
                    st.current = None;
                    if !st.has_closed(cur.record.instance_id) {
                        st.mark_closed(cur.record.instance_id);
                        let cancel_rec = ActionRecord { phase: ActionPhase::Cancelled, ..cur.record };
                        raw[idx] = LayerCommand::Cancel(cancel_rec);
                    } else {
                        raw[idx] = LayerCommand::Idle;
                    }
                    continue;
                }
            }

            if !cur.started_emitted {
                cur.started_emitted = true;
                raw[idx] = if cur.adopted {
                    LayerCommand::AdoptHold(cur.record)
                } else {
                    LayerCommand::Start(cur.record)
                };
            } else {
                raw[idx] = LayerCommand::Keep(cur.record);
            }
            st.current = Some(cur);
        }

        let resolved = resolve_layer_conflicts(raw);
        // Commit any conflict-induced cancellations back into layer state so subsequent
        // ticks never emit duplicate `Cancel` commands for the same instance_id.
        for layer in AnimLayer::ALL {
            let idx = layer.index();
            if raw[idx].is_active()
                && let LayerCommand::Cancel(cancel_rec) = resolved[idx]
            {
                let st = &mut self.layers[idx];
                if st.current.is_some_and(|c| c.record.instance_id == cancel_rec.instance_id) {
                    st.current = None;
                }
                st.mark_closed(cancel_rec.instance_id);
            }
        }
        LayerDirectives {
            base: resolved[AnimLayer::BaseLocomotion.index()],
            stance: resolved[AnimLayer::StanceModifier.index()],
            upper: resolved[AnimLayer::UpperBodyAction.index()],
            full: resolved[AnimLayer::FullBodyAction.index()],
            paused: self.paused,
            beta1_fallback_active: self.beta1_fallback,
        }
    }
}

/// Pure, explicit cross-layer dominance and conflict resolver.
///
/// Guarantees single clear ownership whenever two layers conflict while
/// preserving orthogonal concurrency (e.g., `Move + Crouch + Aim/Reload`,
/// `VehicleSeat + Aim/FireBurst`, `Move + Jump`, `Crouch + MeleeSwing`).
pub fn resolve_layer_conflicts(mut cmds: [LayerCommand; LAYER_COUNT]) -> [LayerCommand; LAYER_COUNT] {
    let active_kind = |c: LayerCommand| -> Option<ActionKind> {
        if c.is_active() { c.record().map(|r| r.kind) } else { None }
    };
    let suppress = |c: &mut LayerCommand| {
        if let Some(rec) = c.record()
            && c.is_active()
        {
            *c = LayerCommand::Cancel(ActionRecord { phase: ActionPhase::Cancelled, ..rec });
        }
    };

    let base_k = active_kind(cmds[AnimLayer::BaseLocomotion.index()]);
    let full_k = active_kind(cmds[AnimLayer::FullBodyAction.index()]);

    // 1. Downed or Ragdoll dominates all upper, full-body, and ground stance layers.
    if matches!(base_k, Some(ActionKind::Downed | ActionKind::Ragdoll)) {
        suppress(&mut cmds[AnimLayer::StanceModifier.index()]);
        suppress(&mut cmds[AnimLayer::UpperBodyAction.index()]);
        suppress(&mut cmds[AnimLayer::FullBodyAction.index()]);
        return cmds;
    }

    // 2. Seated in a vehicle suppresses ground stances and ground full-body actions,
    //    while ALLOWING concurrent upper-body drive-by (`Aim`, `FireBurst`, `Reload`).
    if matches!(base_k, Some(ActionKind::VehicleSeat)) {
        suppress(&mut cmds[AnimLayer::StanceModifier.index()]);
        if !matches!(full_k, Some(ActionKind::VehicleEnter | ActionKind::VehicleExit)) {
            suppress(&mut cmds[AnimLayer::FullBodyAction.index()]);
        }
        return cmds;
    }

    // 3. Swimming or climbing a ladder suppresses ground clipsets/crouch and ground melee/scenario.
    if matches!(base_k, Some(ActionKind::Swim)) || matches!(full_k, Some(ActionKind::Ladder)) {
        suppress(&mut cmds[AnimLayer::StanceModifier.index()]);
        if matches!(full_k, Some(ActionKind::MeleeSwing | ActionKind::Scenario)) {
            suppress(&mut cmds[AnimLayer::FullBodyAction.index()]);
        }
        if matches!(base_k, Some(ActionKind::Swim)) || matches!(full_k, Some(ActionKind::Ladder)) {
            suppress(&mut cmds[AnimLayer::UpperBodyAction.index()]);
        }
        return cmds;
    }

    // 4. Full-body melee, scenario, vault, climb, or hit reaction preempts upper-body firearm aim/reload
    //    while preserving `StanceModifier` (crouch / movement clipset).
    if matches!(
        full_k,
        Some(
            ActionKind::MeleeSwing
                | ActionKind::Scenario
                | ActionKind::Vault
                | ActionKind::Climb
                | ActionKind::HitReaction
                | ActionKind::Reviving
        )
    ) {
        suppress(&mut cmds[AnimLayer::UpperBodyAction.index()]);
    }

    cmds
}

// ---- Compact binary codec (Wire v27: 6 B header with u32 epoch + <= 4 active + <= 4 edges = <= 94 B) ----

/// Encodes one validated [`AnimLayerSnapshot`] into a compact byte vector (`6..=MAX_ANIM_WIRE_BYTES`).
/// Returns `None` if `snap.epoch == 0` or the snapshot violates structural invariants.
pub fn encode_anim_snapshot(snap: &AnimLayerSnapshot) -> Option<Vec<u8>> {
    if snap.epoch == 0 || !snap.is_well_formed() {
        return None;
    }
    let active_list: Vec<ActionRecord> = snap.active.iter().copied().flatten().collect();
    let active_n = active_list.len();
    let edge_n = snap.recent_edges.len();
    let mut out = Vec::with_capacity(6 + active_n * 11 + edge_n * 7);
    out.push(snap.flags & snap_flag::KNOWN);
    out.push(((active_n as u8) & 0x0f) | (((edge_n as u8) & 0x0f) << 4));
    out.extend_from_slice(&snap.epoch.to_le_bytes());
    for rec in active_list {
        let has_param = rec.param_hash != 0;
        let lp = (rec.layer as u8) | ((rec.phase as u8) << 4);
        let flags = (rec.flags & !anim_flag::HAS_PARAM) | if has_param { anim_flag::HAS_PARAM } else { 0 };
        out.push(lp);
        out.push(rec.kind as u8);
        out.extend_from_slice(&rec.instance_id.to_le_bytes());
        out.extend_from_slice(&rec.elapsed_ms.to_le_bytes());
        out.push(flags);
        if has_param {
            out.extend_from_slice(&rec.param_hash.to_le_bytes());
        }
    }
    for edge in &snap.recent_edges {
        let has_param = edge.param_hash != 0;
        let lp = (edge.layer as u8) | ((edge.phase as u8) << 4);
        let flags = (edge.flags & !anim_flag::HAS_PARAM) | if has_param { anim_flag::HAS_PARAM } else { 0 };
        out.push(lp);
        out.push(edge.kind as u8);
        out.extend_from_slice(&edge.instance_id.to_le_bytes());
        out.extend_from_slice(&edge.elapsed_ms.to_le_bytes());
        out.push(flags);
        if has_param {
            out.extend_from_slice(&edge.param_hash.to_le_bytes());
        }
    }
    debug_assert!(out.len() <= MAX_ANIM_WIRE_BYTES);
    Some(out)
}

/// Decodes one compact [`AnimLayerSnapshot`] prefix from `bytes`, returning `(snapshot, bytes_consumed)`.
pub fn decode_anim_snapshot_prefix(bytes: &[u8]) -> Result<(AnimLayerSnapshot, usize), DecodeError> {
    if bytes.len() < 6 {
        return Err(DecodeError::Truncated);
    }
    let flags = bytes[0];
    let counts = bytes[1];
    let active_n = usize::from(counts & 0x0f);
    let edge_n = usize::from(counts >> 4);
    let epoch = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
    if epoch == 0 || flags & !snap_flag::KNOWN != 0 || active_n > LAYER_COUNT || edge_n > MAX_RECENT_EDGES {
        return Err(DecodeError::InvalidValue);
    }
    let mut pos = 6usize;
    let mut take = |n: usize| -> Result<&[u8], DecodeError> {
        let end = pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        if end > bytes.len() {
            return Err(DecodeError::Truncated);
        }
        if end > MAX_ANIM_WIRE_BYTES {
            return Err(DecodeError::InvalidValue);
        }
        let s = &bytes[pos..end];
        pos = end;
        Ok(s)
    };

    let mut active = [None; LAYER_COUNT];
    for _ in 0..active_n {
        let h = take(7)?;
        let layer = AnimLayer::from_u8(h[0] & 0x0f).ok_or(DecodeError::InvalidValue)?;
        let phase = ActionPhase::from_u8(h[0] >> 4).ok_or(DecodeError::InvalidValue)?;
        let kind = ActionKind::from_u8(h[1]).ok_or(DecodeError::InvalidValue)?;
        let instance_id = u16::from_le_bytes([h[2], h[3]]);
        let elapsed_ms = u16::from_le_bytes([h[4], h[5]]);
        let rflags = h[6];
        let param_hash = if rflags & anim_flag::HAS_PARAM != 0 {
            let p = take(4)?;
            let val = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            if val == 0 {
                return Err(DecodeError::InvalidValue);
            }
            val
        } else {
            0
        };
        let rec = ActionRecord { layer, kind, instance_id, phase, elapsed_ms, param_hash, flags: rflags };
        if !rec.is_well_formed() || phase != ActionPhase::Active || active[layer.index()].is_some() {
            return Err(DecodeError::InvalidValue);
        }
        active[layer.index()] = Some(rec);
    }

    let mut recent_edges = Vec::with_capacity(edge_n);
    for _ in 0..edge_n {
        let h = take(7)?;
        let layer = AnimLayer::from_u8(h[0] & 0x0f).ok_or(DecodeError::InvalidValue)?;
        let phase = ActionPhase::from_u8(h[0] >> 4).ok_or(DecodeError::InvalidValue)?;
        let kind = ActionKind::from_u8(h[1]).ok_or(DecodeError::InvalidValue)?;
        let instance_id = u16::from_le_bytes([h[2], h[3]]);
        let elapsed_ms = u16::from_le_bytes([h[4], h[5]]);
        let rflags = h[6];
        let param_hash = if rflags & anim_flag::HAS_PARAM != 0 {
            let p = take(4)?;
            let val = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            if val == 0 {
                return Err(DecodeError::InvalidValue);
            }
            val
        } else {
            0
        };
        let rec = ActionRecord { layer, kind, instance_id, phase, elapsed_ms, param_hash, flags: rflags };
        if !rec.is_well_formed() {
            return Err(DecodeError::InvalidValue);
        }
        recent_edges.push(rec);
    }

    let snap = AnimLayerSnapshot { epoch, flags, active, recent_edges };
    if !snap.is_well_formed() {
        return Err(DecodeError::InvalidValue);
    }
    Ok((snap, pos))
}

/// Decodes one complete compact [`AnimLayerSnapshot`] (rejects trailing bytes).
pub fn decode_anim_snapshot(bytes: &[u8]) -> Result<AnimLayerSnapshot, DecodeError> {
    if bytes.len() > MAX_ANIM_WIRE_BYTES {
        return Err(DecodeError::InvalidValue);
    }
    let (snap, pos) = decode_anim_snapshot_prefix(bytes)?;
    if pos != bytes.len() {
        return Err(DecodeError::Trailing);
    }
    Ok(snap)
}

// ---- Deterministic coverage & lifecycle telemetry meter ----

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KindCoverage {
    pub sent_episodes: u32,
    pub delivered_episodes: u32,
    pub brief_sent: u32,
    pub brief_delivered: u32,
    pub active_ticks_sent: u32,
    pub active_ticks_matched: u32,
}

#[derive(Debug, Clone, Copy)]
struct EpisodeTrack {
    kind: ActionKind,
    sent_start_ms: u64,
    sent_end_ms: Option<u64>,
    recv_start_ms: Option<u64>,
    recv_end_ms: Option<u64>,
    start_emissions: u32,
    close_emissions: u32,
}

/// Deterministic coverage and invariant evaluator for offline QA & network tests.
///
/// Tracks per-kind episode coverage, brief activation survival (`<= 180 ms`),
/// simultaneous multi-layer overlap, onset/cancel latency, duplicate emission
/// count (must be `0`), and stale finite-action latch count (must be `0`).
#[derive(Debug, Clone, Default)]
pub struct AnimCoverageMeter {
    episodes: BTreeMap<(u32, AnimLayer, u16), EpisodeTrack>,
    pub concurrent_ticks_sent: u32,
    pub concurrent_ticks_matched: u32,
    pub stale_latches: u32,
    pub onset_latencies_ms: Vec<u64>,
    pub cancel_latencies_ms: Vec<u64>,
    pub per_kind: BTreeMap<ActionKind, KindCoverage>,
}

/// Brief-activation threshold (ms) for dedicated brief-pulse coverage reporting.
pub const BRIEF_ACTIVATION_MAX_MS: u64 = 180;

impl AnimCoverageMeter {
    pub fn record_sender(&mut self, now_ms: u64, snap: &AnimLayerSnapshot) {
        if snap.active_count() >= 2 {
            self.concurrent_ticks_sent = self.concurrent_ticks_sent.saturating_add(1);
        }
        for rec in snap.active.iter().flatten() {
            let key = (snap.epoch, rec.layer, rec.instance_id);
            let is_new = !self.episodes.contains_key(&key);
            self.episodes.entry(key).or_insert(EpisodeTrack {
                kind: rec.kind,
                sent_start_ms: now_ms,
                sent_end_ms: None,
                recv_start_ms: None,
                recv_end_ms: None,
                start_emissions: 0,
                close_emissions: 0,
            });
            let kc = self.per_kind.entry(rec.kind).or_default();
            if is_new {
                kc.sent_episodes = kc.sent_episodes.saturating_add(1);
            }
            kc.active_ticks_sent = kc.active_ticks_sent.saturating_add(1);
        }
        for edge in &snap.recent_edges {
            let key = (snap.epoch, edge.layer, edge.instance_id);
            if let std::collections::btree_map::Entry::Vacant(vacant) = self.episodes.entry(key) {
                vacant.insert(EpisodeTrack {
                    kind: edge.kind,
                    sent_start_ms: now_ms.saturating_sub(u64::from(edge.elapsed_ms)),
                    sent_end_ms: None,
                    recv_start_ms: None,
                    recv_end_ms: None,
                    start_emissions: 0,
                    close_emissions: 0,
                });
                let kc = self.per_kind.entry(edge.kind).or_default();
                kc.sent_episodes = kc.sent_episodes.saturating_add(1);
            }
            if edge.phase.is_terminal()
                && let Some(ep) = self.episodes.get_mut(&key)
                && ep.sent_end_ms.is_none()
            {
                ep.sent_end_ms = Some(now_ms);
                if now_ms.saturating_sub(ep.sent_start_ms) <= BRIEF_ACTIVATION_MAX_MS {
                    let kc = self.per_kind.entry(ep.kind).or_default();
                    kc.brief_sent = kc.brief_sent.saturating_add(1);
                    if ep.recv_start_ms.is_some() {
                        kc.brief_delivered = kc.brief_delivered.saturating_add(1);
                    }
                }
            }
        }
    }

    pub fn record_receiver(&mut self, now_ms: u64, epoch: u32, dirs: &LayerDirectives) {
        if dirs.active_layer_count() >= 2 {
            self.concurrent_ticks_matched = self.concurrent_ticks_matched.saturating_add(1);
        }
        for layer in AnimLayer::ALL {
            let cmd = dirs.for_layer(layer);
            match cmd {
                LayerCommand::Start(rec) | LayerCommand::AdoptHold(rec) => {
                    let key = (epoch, layer, rec.instance_id);
                    if let Some(ep) = self.episodes.get_mut(&key) {
                        ep.start_emissions = ep.start_emissions.saturating_add(1);
                        if ep.recv_start_ms.is_none() {
                            ep.recv_start_ms = Some(now_ms);
                            self.onset_latencies_ms.push(now_ms.saturating_sub(ep.sent_start_ms));
                            let kc = self.per_kind.entry(ep.kind).or_default();
                            kc.delivered_episodes = kc.delivered_episodes.saturating_add(1);
                            if ep.sent_end_ms.is_some_and(|e| e.saturating_sub(ep.sent_start_ms) <= BRIEF_ACTIVATION_MAX_MS) {
                                kc.brief_delivered = kc.brief_delivered.saturating_add(1);
                            }
                        }
                    }
                    self.per_kind.entry(rec.kind).or_default().active_ticks_matched += 1;
                }
                LayerCommand::Keep(rec) => {
                    self.per_kind.entry(rec.kind).or_default().active_ticks_matched += 1;
                    let policy = rec.kind.policy();
                    if !policy.sustained
                        && !dirs.paused
                        && policy.max_active_ms > 0
                        && u32::from(rec.elapsed_ms) > u32::from(policy.max_active_ms) + u32::from(policy.coast_expiry_ms)
                    {
                        self.stale_latches = self.stale_latches.saturating_add(1);
                    }
                }
                LayerCommand::End(rec) | LayerCommand::Cancel(rec) => {
                    let key = (epoch, layer, rec.instance_id);
                    if let Some(ep) = self.episodes.get_mut(&key) {
                        ep.close_emissions = ep.close_emissions.saturating_add(1);
                        if ep.recv_end_ms.is_none() {
                            ep.recv_end_ms = Some(now_ms);
                            if let Some(sent_end) = ep.sent_end_ms {
                                self.cancel_latencies_ms.push(now_ms.saturating_sub(sent_end));
                            }
                        }
                    }
                }
                LayerCommand::Idle => {}
            }
        }
    }

    pub fn duplicate_starts(&self) -> u32 {
        self.episodes.values().map(|e| e.start_emissions.saturating_sub(1)).sum()
    }

    pub fn duplicate_closes(&self) -> u32 {
        self.episodes.values().map(|e| e.close_emissions.saturating_sub(1)).sum()
    }

    pub fn total_sent_episodes(&self) -> u32 {
        self.episodes.len() as u32
    }

    pub fn total_delivered_episodes(&self) -> u32 {
        self.episodes.values().filter(|e| e.recv_start_ms.is_some()).count() as u32
    }

    pub fn p95_onset_latency_ms(&self) -> u64 {
        percentile_u64(&self.onset_latencies_ms, 0.95)
    }
}

fn percentile_u64(values: &[u64], p: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_wire_codec_roundtrips_worst_case_under_budget_and_rejects_malformed() {
        let snap = AnimLayerSnapshot {
            epoch: 77,
            flags: snap_flag::PAUSED | snap_flag::INITIAL_SNAPSHOT,
            active: [
                Some(ActionRecord {
                    layer: AnimLayer::BaseLocomotion,
                    kind: ActionKind::Swim,
                    instance_id: 1,
                    phase: ActionPhase::Active,
                    elapsed_ms: 420,
                    param_hash: u32::from(mflag::UNDERWATER),
                    flags: anim_flag::PAUSED_FROZEN | anim_flag::HAS_PARAM,
                }),
                Some(ActionRecord {
                    layer: AnimLayer::StanceModifier,
                    kind: ActionKind::Clipset,
                    instance_id: 2,
                    phase: ActionPhase::Active,
                    elapsed_ms: 1200,
                    param_hash: 0x1122_3344,
                    flags: anim_flag::HAS_PARAM,
                }),
                Some(ActionRecord {
                    layer: AnimLayer::UpperBodyAction,
                    kind: ActionKind::Reload,
                    instance_id: 3,
                    phase: ActionPhase::Active,
                    elapsed_ms: 350,
                    param_hash: 0x362c_337e,
                    flags: anim_flag::HAS_PARAM,
                }),
                Some(ActionRecord {
                    layer: AnimLayer::FullBodyAction,
                    kind: ActionKind::Scenario,
                    instance_id: 4,
                    phase: ActionPhase::Active,
                    elapsed_ms: 8500,
                    param_hash: 0xe6b7_7638,
                    flags: anim_flag::HAS_PARAM,
                }),
            ],
            recent_edges: vec![
                ActionRecord {
                    layer: AnimLayer::FullBodyAction,
                    kind: ActionKind::Jump,
                    instance_id: 5,
                    phase: ActionPhase::Ending,
                    elapsed_ms: 120,
                    param_hash: 0,
                    flags: 0,
                },
                ActionRecord {
                    layer: AnimLayer::UpperBodyAction,
                    kind: ActionKind::FireBurst,
                    instance_id: 6,
                    phase: ActionPhase::Active,
                    elapsed_ms: 40,
                    param_hash: 0x362c_337e,
                    flags: anim_flag::HAS_PARAM,
                },
                ActionRecord {
                    layer: AnimLayer::FullBodyAction,
                    kind: ActionKind::MeleeSwing,
                    instance_id: 7,
                    phase: ActionPhase::Cancelled,
                    elapsed_ms: 95,
                    param_hash: 0x1368_4847,
                    flags: anim_flag::HAS_PARAM,
                },
                ActionRecord {
                    layer: AnimLayer::StanceModifier,
                    kind: ActionKind::Clipset,
                    instance_id: 8,
                    phase: ActionPhase::Ending,
                    elapsed_ms: 210,
                    param_hash: 0x1122_3344,
                    flags: anim_flag::HAS_PARAM,
                },
            ],
        };

        let bytes = encode_anim_snapshot(&snap).expect("valid worst-case snapshot encodes");
        assert!(bytes.len() <= MAX_ANIM_WIRE_BYTES);
        assert_eq!(bytes.len(), 90);
        let decoded = decode_anim_snapshot(&bytes).expect("roundtrip decodes cleanly");
        assert_eq!(decoded, snap);
        let wire = AnimWireSnapshot::from_snapshot(&snap);
        assert_eq!(AnimWireSnapshot::decode(&bytes).unwrap(), wire);

        // Reject epoch == 0.
        let mut zero_epoch = bytes.clone();
        zero_epoch[2..6].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode_anim_snapshot(&zero_epoch), Err(DecodeError::InvalidValue));

        // Reject unknown ActionKind (no arbitrary peer task execution).
        let mut bad_kind = bytes.clone();
        bad_kind[7] = 250;
        assert_eq!(decode_anim_snapshot(&bad_kind), Err(DecodeError::InvalidValue));

        // Reject layer/kind mismatch (Jump placed on UpperBodyAction).
        let mut bad_layer = bytes.clone();
        bad_layer[6] = (AnimLayer::UpperBodyAction as u8) | ((ActionPhase::Active as u8) << 4);
        bad_layer[7] = ActionKind::Jump as u8;
        assert_eq!(decode_anim_snapshot(&bad_layer), Err(DecodeError::InvalidValue));

        // Reject instance_id == 0.
        let mut zero_id = bytes.clone();
        zero_id[8] = 0;
        zero_id[9] = 0;
        assert_eq!(decode_anim_snapshot(&zero_id), Err(DecodeError::InvalidValue));

        // Reject bogus param on Jump (accepts_param == false).
        let invalid_param = ActionRecord {
            layer: AnimLayer::FullBodyAction,
            kind: ActionKind::Jump,
            instance_id: 1,
            phase: ActionPhase::Active,
            elapsed_ms: 10,
            param_hash: 0xDEAD_BEEF,
            flags: 0,
        };
        assert!(!invalid_param.is_well_formed());
    }

    #[test]
    fn concurrent_layers_preserve_clipset_with_melee_and_walk_with_crouch_and_reload() {
        let mut tx = SenderAnimTracker::new(1);
        let mut rx = ReceiverAnimReconciler::new();

        // Simultaneous: Move + Clipset(0x11223344) + Reload(pistol)
        let obs1 = LocalAnimObservation {
            base_kind: ActionKind::Move,
            stance_kind: ActionKind::Clipset,
            stance_hash: 0x1122_3344,
            upper_kind: ActionKind::Reload,
            upper_hash: 0x362c_337e,
            ..LocalAnimObservation::default()
        };
        let s1 = tx.step(100, &obs1);
        assert_eq!(rx.ingest(Some(1), 160, 60, &s1), IngestOutcome::Accepted);
        let d1 = rx.step(160);
        assert!(matches!(d1.base, LayerCommand::Start(r) if r.kind == ActionKind::Move));
        assert!(matches!(d1.stance, LayerCommand::Start(r) if r.kind == ActionKind::Clipset && r.param_hash == 0x1122_3344));
        assert!(matches!(d1.upper, LayerCommand::Start(r) if r.kind == ActionKind::Reload && r.param_hash == 0x362c_337e));
        assert_eq!(d1.full, LayerCommand::Idle);

        // Next tick: MeleeSwing starts concurrently WITH Clipset still active (zero hash collision!).
        let obs2 = LocalAnimObservation {
            base_kind: ActionKind::Move,
            stance_kind: ActionKind::Clipset,
            stance_hash: 0x1122_3344,
            upper_kind: ActionKind::Aim,
            upper_hash: 0x362c_337e,
            full_kind: ActionKind::MeleeSwing,
            full_hash: 0x1368_4847,
            ..LocalAnimObservation::default()
        };
        let s2 = tx.step(120, &obs2);
        assert_eq!(rx.ingest(Some(2), 180, 60, &s2), IngestOutcome::Accepted);
        let d2 = rx.step(180);
        assert!(matches!(d2.stance, LayerCommand::Keep(r) if r.param_hash == 0x1122_3344));
        assert!(matches!(d2.full, LayerCommand::Start(r) if r.kind == ActionKind::MeleeSwing && r.param_hash == 0x1368_4847));
        // Dominance rule: MeleeSwing suppresses concurrent Aim cleanly.
        assert!(matches!(d2.upper, LayerCommand::Cancel(_) | LayerCommand::End(_) | LayerCommand::Idle));
    }

    #[test]
    fn sequence_wrap_across_u16_max_preserves_reentry_without_duplicates() {
        assert_eq!(next_instance_id(u16::MAX - 1), u16::MAX);
        assert_eq!(next_instance_id(u16::MAX), 1);
        assert!(seq16_gt(1, u16::MAX));
        assert!(!seq16_gt(u16::MAX, 1));
    }
}
