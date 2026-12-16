//! Story missions and cutscenes, as pure logic.
//!
//! - [`StoryWatch`]: whether the local player is in a story mission (the
//!   title's own mission flag, `GET_MISSION_FLAG`) and in a cutscene (the
//!   gameplay camera not rendering, the cinematic camera on foot, the screen
//!   faded or fading out, or a loading screen), sent as the pose bits
//!   `IN_MISSION` and `IN_CUTSCENE`. A cutscene counts once it held
//!   [`CUTSCENE_ON_MS`] and ends once it is gone for [`CUTSCENE_OFF_MS`], so a
//!   one-frame camera change is no cutscene.
//! - Guards: while in a mission or a cutscene the story scripts own both
//!   protagonists. The local role switch starts nothing then, and one already
//!   made gives the game its own protagonist back as soon as no cutscene
//!   plays ([`role_switch_gate`]); the other protagonist's NPC is never
//!   parked then, and one already parked is put back ([`dedup_allowed`]).
//! - [`CutsceneHold`] (guests): while the host watches a cutscene, a guest
//!   within [`HOLD_RANGE_M`] waits held in place and unhurt. When it ends, a
//!   guest farther than [`RETURN_FAR_M`] is brought to a free spot
//!   [`BEHIND_M`] behind the host once the world around that spot has loaded
//!   (at most [`COLLISION_WAIT_MS`]), then let go.
//!
//! The title's story globals are never read or written: nothing here knows
//! which mission plays, only that one does.
//!
//! Adapted from an earlier GPL-3.0-or-later co-op implementation.

use core::fmt::Write as _;

use crate::beside;
use crate::protagonist;
use crate::walk::{Vec3, far};
use coop_ipc::{IpcEvent, RemotePlayerSlot, StoryAction, StoryOutcome, StoryPhase, StorySnapshot};
use coop_proto::{PopPedKind, Protagonist, pflag, pop_pflag};

/// A cutscene condition counts once it held this long (ms)...
pub const CUTSCENE_ON_MS: f64 = 400.0;
/// ...and is over once it was gone this long (ms).
pub const CUTSCENE_OFF_MS: f64 = 750.0;
/// A guest this near the host (m) waits through the host's cutscene.
pub const HOLD_RANGE_M: f32 = 150.0;
/// After it, a guest farther than this (m) is brought to the host.
pub const RETURN_FAR_M: f32 = 20.0;
/// Where to: this far behind the host (m).
pub const BEHIND_M: f32 = 2.5;
/// The world around the new spot is waited for at most this long (ms).
pub const COLLISION_WAIT_MS: f64 = 10_000.0;
/// A hold never lasts longer than this (ms): let go whatever the host says.
pub const HOLD_AT_MOST_MS: f64 = 600_000.0;

/// Maximum remote telemetry age (ms) for a host to count as current/fresh.
pub const HOST_FRESH_MS: u32 = 3_000;
/// Horizontal distance (m) beyond which a guest receives an explicit F1 regroup suggestion.
pub const REGROUP_HINT_FAR_M: f32 = 35.0;
/// Duration (ms) to display the neutral post-cutscene F1 regroup hint for a far guest.
pub const POST_CUTSCENE_HINT_MS: f64 = 12_000.0;
/// Horizontal distance (m) within which a guest is already considered regrouped with the host.
pub const REGROUP_ALREADY_NEAR_M: f32 = 12.0;
/// Maximum vertical separation (m) that still counts as already near the host (different floors still regroup).
pub const REGROUP_ALREADY_NEAR_Z_M: f32 = 2.5;
/// Cooldown (ms) between voluntary F1 regroup activations to prevent accidental double-triggers.
pub const REGROUP_COOLDOWN_MS: f64 = 1_500.0;
/// Duration (ms) after starting a cross-map regroup into a vehicle during which deferred
/// passenger seating waits for the target vehicle proxy to stream in locally.
pub const DEFERRED_SEAT_WINDOW_MS: f64 = 3_500.0;

/// Keep the story decoder aligned with the actual player flags.
pub use coop_proto::pflag as pose;

/// What the title says this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Signals {
    /// `GET_MISSION_FLAG()`.
    pub mission_flag: bool,
    /// `IS_GAMEPLAY_CAM_RENDERING()`.
    pub gameplay_cam: bool,
    /// `IS_CINEMATIC_CAM_RENDERING()`.
    pub cinematic_cam: bool,
    /// `IS_SCREEN_FADED_OUT()` / `IS_SCREEN_FADING_OUT()`.
    pub faded_out: bool,
    pub fading_out: bool,
    /// `GET_IS_LOADING_SCREEN_ACTIVE()`.
    pub loading: bool,
    /// The local player sits in a vehicle (the cinematic camera is a choice there).
    pub in_vehicle: bool,
}

impl Signals {
    /// Whether this tick looks like a cutscene (before debouncing).
    pub fn cutscene_now(&self) -> bool {
        !self.gameplay_cam || (self.cinematic_cam && !self.in_vehicle) || self.faded_out || self.fading_out || self.loading
    }
}

/// In a mission, in a cutscene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Story {
    pub in_mission: bool,
    pub in_cutscene: bool,
}

impl Story {
    /// Either: the story scripts own the protagonists now.
    pub fn busy(&self) -> bool {
        self.in_mission || self.in_cutscene
    }

    /// The pose bits sent.
    pub fn pose_bits(&self) -> u16 {
        (if self.in_mission { pose::IN_MISSION } else { 0 }) | (if self.in_cutscene { pose::IN_CUTSCENE } else { 0 })
    }

    /// A remote player's pose bits read back.
    pub fn of_pose(bits: u16) -> Story {
        Story { in_mission: bits & pose::IN_MISSION != 0, in_cutscene: bits & pose::IN_CUTSCENE != 0 }
    }
}

/// The local player's story state, debounced.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StoryWatch {
    story: Story,
    /// Since when the raw cutscene condition differs from the debounced one.
    flip_since: Option<f64>,
}

impl StoryWatch {
    pub fn story(&self) -> Story {
        self.story
    }

    /// One look at `signals` at `now`: the story state, and whether it changed.
    pub fn step(&mut self, signals: Signals, now: f64) -> (Story, bool) {
        let before = self.story;
        self.story.in_mission = signals.mission_flag;
        let raw = signals.cutscene_now();
        if raw == self.story.in_cutscene {
            self.flip_since = None;
        } else {
            let since = *self.flip_since.get_or_insert(now);
            let need = if raw { CUTSCENE_ON_MS } else { CUTSCENE_OFF_MS };
            if now - since >= need {
                self.story.in_cutscene = raw;
                self.flip_since = None;
            }
        }
        (self.story, self.story != before)
    }

    /// Not in the world (loading, menus): nothing is known; starts afresh.
    pub fn reset(&mut self) {
        *self = StoryWatch::default();
    }
}

/// What the local role switch may do this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleGate {
    /// Its usual step, enabled or not.
    Run { enabled: bool },
    /// Nothing at all this tick (a cutscene plays on a switched player: wait).
    Hold,
    /// Give the game its own protagonist back now.
    Restore,
}

/// The role switch's gate: `enabled` as the session asks, `active` whether a
/// switch is made now.
pub fn role_switch_gate(enabled: bool, story: Story, active: bool) -> RoleGate {
    if !story.busy() {
        return RoleGate::Run { enabled };
    }
    match (active, story.in_cutscene) {
        (true, true) => RoleGate::Hold,
        (true, false) => RoleGate::Restore,
        // Not switched: start nothing (a model being loaded is let go).
        (false, _) => RoleGate::Run { enabled: false },
    }
}

/// Whether the other protagonist's NPC may be parked: never while the story
/// scripts own it (a parked one is then put back).
pub fn dedup_allowed(want: bool, story: Story) -> bool {
    want && !story.busy()
}

/// Whether stand-in spawning and inventory/weapon mutations are safe this tick:
/// requires an active gameplay camera (or our Bot spectate camera, or an open
/// pause/map menu where the live world keeps ticking) and no loading screen,
/// screen fade, or character switch. Blocks mutations during Replay playback
/// and other non-gameplay camera modes.
pub fn allows_stand_in_mutations(
    gameplay_cam_raw: bool,
    bot_cam_rendering: bool,
    pause_or_frontend: bool,
    loading: bool,
    faded: bool,
    player_switching: bool,
) -> bool {
    (gameplay_cam_raw || bot_cam_rendering || pause_or_frontend) && !loading && !faded && !player_switching
}

/// The host as a guest's hold sees them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostView {
    pub at: Vec3,
    pub heading: f32,
    /// The host's `IN_CUTSCENE` bit.
    pub cutscene: bool,
    /// Down or dead (a cutscene then is the title's death screen: no hold).
    pub down: bool,
}

/// The local player as the hold sees them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeView {
    pub at: Vec3,
    /// In a cutscene of their own (the title holds them then).
    pub own_cutscene: bool,
    /// In a vehicle, dead, down or already held by something else.
    pub busy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Hold {
    #[default]
    Idle,
    /// Held while the host's cutscene plays.
    Held { since: f64 },
    /// Brought to `spots[tried]` near the host, held until the world there loaded.
    Returning { since: f64, tried: usize },
}

/// What to do now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HoldAction {
    Nothing,
    /// Hold the player in place, unhurt.
    Freeze,
    /// Put them at `to` facing `heading` (still held) and ask for the world there.
    Warp { to: Vec3, heading: f32 },
    /// Ask again for the world at `at` (still held).
    Collision { at: Vec3 },
    /// Let go: first put on the ground at `to` (`ground` the height found) when given.
    Release { to: Option<Vec3>, ground: Option<f32> },
}

/// A guest waiting through the host's cutscene, then brought back beside them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CutsceneHold {
    state: Hold,
    spots: Vec<Vec3>,
    heading: f32,
}

impl CutsceneHold {
    pub fn state(&self) -> Hold {
        self.state
    }

    /// Held now (the `cutscene_hold` byte of the shared file).
    pub fn holding(&self) -> bool {
        !matches!(self.state, Hold::Idle)
    }

    /// Let go now, whatever the state (the session ends): whether it held.
    pub fn reset(&mut self) -> bool {
        let held = self.holding();
        *self = CutsceneHold::default();
        held
    }

    fn release(&mut self, to: Option<Vec3>, ground: Option<f32>) -> HoldAction {
        self.state = Hold::Idle;
        self.spots.clear();
        HoldAction::Release { to, ground }
    }

    /// One step. `enabled`: a joined guest in a settled world with a live
    /// session; `loaded`: whether the world around the local player is
    /// loaded; `occupied(spot)`: whether something stands there; `ground(spot)`:
    /// the ground's height under it.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        now: f64,
        enabled: bool,
        host: Option<HostView>,
        me: Option<MeView>,
        loaded: impl FnOnce() -> bool,
        occupied: impl FnOnce(Vec3) -> bool,
        ground: impl FnOnce(Vec3) -> Option<f32>,
    ) -> HoldAction {
        match self.state {
            Hold::Idle => {
                let (Some(h), Some(m)) = (host, me) else { return HoldAction::Nothing };
                if enabled && h.cutscene && !h.down && !m.own_cutscene && !m.busy && far(h.at, m.at) <= HOLD_RANGE_M {
                    self.state = Hold::Held { since: now };
                    return HoldAction::Freeze;
                }
                HoldAction::Nothing
            }
            Hold::Held { since } => {
                let (Some(h), Some(m)) = (host, me) else { return self.release(None, None) };
                if !enabled || m.own_cutscene || now - since > HOLD_AT_MOST_MS {
                    return self.release(None, None);
                }
                if h.cutscene && !h.down {
                    return HoldAction::Nothing;
                }
                if far(h.at, m.at) <= RETURN_FAR_M {
                    return self.release(None, None);
                }
                self.spots = beside::candidate_spots(h.at, h.heading, BEHIND_M);
                self.heading = h.heading;
                self.state = Hold::Returning { since: now, tried: 0 };
                HoldAction::Warp { to: self.spots[0], heading: h.heading }
            }
            Hold::Returning { since, tried } => {
                let to = self.spots.get(tried).copied();
                let (Some(to), Some(_)) = (to, me) else { return self.release(None, None) };
                if !enabled {
                    return self.release(None, None);
                }
                if host.is_some_and(|h| h.cutscene && !h.down) {
                    // Another cutscene: wait through it where they are now.
                    self.state = Hold::Held { since: now };
                    return HoldAction::Nothing;
                }
                if !loaded() {
                    if now - since > COLLISION_WAIT_MS {
                        return self.release(Some(to), None);
                    }
                    return HoldAction::Collision { at: to };
                }
                if tried + 1 < self.spots.len() && occupied(to) {
                    let next = self.spots[tried + 1];
                    self.state = Hold::Returning { since, tried: tried + 1 };
                    return HoldAction::Warp { to: next, heading: self.heading };
                }
                let g = ground(to);
                self.release(Some(to), g)
            }
        }
    }
}

/// Health classification of a candidate remote host or teammate for story guidance
/// and safe voluntary F1 regroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostHealth {
    Healthy,
    Stale,
    InvalidPos,
    DeadOrDown,
    InCutscene,
    Paused,
}

/// Evaluates whether a remote peer slot is currently fresh, in playable world space,
/// alive, unpaused, and outside cutscenes.
pub fn check_host_health(slot: &RemotePlayerSlot) -> HostHealth {
    if slot.active == 0 || slot.player_id == 0 || slot.age_ms == u32::MAX || slot.age_ms > HOST_FRESH_MS {
        return HostHealth::Stale;
    }
    if !protagonist::is_playable_pos(slot.pos) || !slot.heading.is_finite() {
        return HostHealth::InvalidPos;
    }
    if slot.flags & pflag::DEAD != 0 || slot.revive != 0 {
        return HostHealth::DeadOrDown;
    }
    if slot.flags & pflag::IN_CUTSCENE != 0 {
        return HostHealth::InCutscene;
    }
    if slot.flags & pflag::PAUSED != 0 {
        return HostHealth::Paused;
    }
    HostHealth::Healthy
}

fn host_priority_key(role: u8, player_id: u8) -> (u8, u8) {
    let rank = Protagonist::from_u8(role).unwrap_or(Protagonist::Any).host_priority_rank();
    (rank, player_id)
}

/// Identifies the current remote story/session host from the local player's perspective,
/// mirroring `coop-server`'s designated-host rules:
/// 1. Any fresh protagonist peer (`Primary`/`Secondary`, never extra `Any`) currently flagged
///    `IN_MISSION` has priority (tie-broken by `Primary < Secondary`, then lowest ID).
/// 2. Otherwise, the designated host is the player minimizing `(host_priority_rank, player_id)`
///    (`Primary < Secondary < Any`) among fresh peers + local.
/// 3. If no fresh remote has higher host priority than local, a stale remote with higher priority is still returned
///    so voluntary regroup reports `HostStale` instead of silently redirecting to another guest.
///
/// Returns `None` when the local player is the current host (or no remote host exists).
pub fn select_current_host(
    local_id: u8,
    local_role: u8,
    local_in_mission: bool,
    remotes: &[RemotePlayerSlot],
) -> Option<&RemotePlayerSlot> {
    if local_id == 0 {
        return None;
    }
    let local_key = host_priority_key(local_role, local_id);
    let local_is_protagonist = Protagonist::from_u8(local_role).is_some_and(Protagonist::is_protagonist);
    let active = |r: &&RemotePlayerSlot| {
        r.active != 0 && r.player_id != 0 && r.player_id != local_id && r.age_ms < u32::MAX
    };
    let is_fresh = |r: &&RemotePlayerSlot| active(r) && r.age_ms <= HOST_FRESH_MS;

    // 1. Active story mission host (fresh telemetry, strictly protagonist roles — never extra `Any`).
    let fresh_mission_remote = remotes
        .iter()
        .filter(|r| {
            is_fresh(r)
                && r.flags & pflag::IN_MISSION != 0
                && Protagonist::from_u8(r.role).is_some_and(Protagonist::is_protagonist)
        })
        .min_by_key(|r| host_priority_key(r.role, r.player_id));
    if let Some(m) = fresh_mission_remote {
        if !(local_in_mission && local_is_protagonist) || host_priority_key(m.role, m.player_id) < local_key {
            return Some(m);
        }
        return None;
    }
    if local_in_mission && local_is_protagonist {
        return None;
    }

    // 2. Designated session host among fresh peers.
    let fresh_remote = remotes
        .iter()
        .filter(|r| is_fresh(r))
        .min_by_key(|r| host_priority_key(r.role, r.player_id));
    if let Some(best) = fresh_remote
        && host_priority_key(best.role, best.player_id) < local_key
    {
        return Some(best);
    }

    // 3. No fresh remote outranks local; check if a stale remote with higher host priority exists.
    let stale_remote = remotes
        .iter()
        .filter(|r| active(r) && r.age_ms > HOST_FRESH_MS)
        .min_by_key(|r| host_priority_key(r.role, r.player_id));
    if let Some(stale) = stale_remote
        && host_priority_key(stale.role, stale.player_id) < local_key
    {
        return Some(stale);
    }

    None
}

/// Selects the active co-op mission leader among ANY fresh connected participant
/// (`Primary`, `Secondary`, OR `3rd/4th Extra`) currently flagged `IN_MISSION`.
///
/// Unlike [`select_current_host`] (which strictly mirrors `coop-server`'s canonical
/// save/story-host priority `Primary > Secondary > Any`), this helper generalizes live
/// mission guidance, cutscene awareness, and voluntary regroup so ANY teammate who
/// launches a mission can be assisted by the whole 2–4 player party without stealing
/// canonical save/story ownership.
///
/// Returns `None` if no remote peer is actively in a mission, or if the local player
/// is also in a mission with equal/higher `(host_priority_rank, player_id)`.
pub fn select_active_mission_leader(
    local_id: u8,
    local_role: u8,
    local_in_mission: bool,
    remotes: &[RemotePlayerSlot],
) -> Option<&RemotePlayerSlot> {
    if local_id == 0 {
        return None;
    }
    let local_key = host_priority_key(local_role, local_id);
    let leader = remotes
        .iter()
        .filter(|r| {
            r.active != 0
                && r.player_id != 0
                && r.player_id != local_id
                && r.age_ms <= HOST_FRESH_MS
                && r.flags & pflag::IN_MISSION != 0
        })
        .min_by_key(|r| host_priority_key(r.role, r.player_id))?;
    if local_in_mission && local_key < host_priority_key(leader.role, leader.player_id) {
        return None;
    }
    Some(leader)
}

/// Detects when both the local player AND at least one fresh remote participant are
/// simultaneously running local story missions (`pflag::IN_MISSION != 0`), returning
/// the highest-priority conflicting remote `player_id` so the runtime can log a clear
/// diagnostic while keeping every local safety guard active.
pub fn detect_dual_mission_conflict(
    local_id: u8,
    local_in_mission: bool,
    remotes: &[RemotePlayerSlot],
) -> Option<u8> {
    if local_id == 0 || !local_in_mission {
        return None;
    }
    remotes
        .iter()
        .filter(|r| {
            r.active != 0
                && r.player_id != 0
                && r.player_id != local_id
                && r.age_ms <= HOST_FRESH_MS
                && r.flags & pflag::IN_MISSION != 0
        })
        .min_by_key(|r| host_priority_key(r.role, r.player_id))
        .map(|r| r.player_id)
}

/// Assigns a deterministic, non-overlapping regroup slot index (`0, 1, 2, ...`) for
/// `local_id` among all active teammates regrouping to `target_id`.
///
/// In a 2-player session (or for the lowest-ID guest in a 3–4 player party), this always
/// returns `0` (preserving exact behind-host placement), while additional teammates receive
/// distinct slots (`1`, `2`, ...) so 3–4 players never stack on one spot.
pub fn participant_regroup_slot(local_id: u8, target_id: u8, remotes: &[RemotePlayerSlot]) -> usize {
    if local_id == 0 {
        return 0;
    }
    remotes
        .iter()
        .filter(|r| {
            r.active != 0
                && r.player_id != 0
                && r.player_id != local_id
                && r.player_id != target_id
                && r.age_ms < u32::MAX
                && r.player_id < local_id
        })
        .count()
}

/// Non-intrusive story HUD guidance state during a remote host's story mission or cutscene.
///
/// Strictly advisory: never freezes the guest, never auto-warps the guest, never
/// infers mission completion or failure when `IN_MISSION` drops, and never claims
/// that a game save was written when the host confirms an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestStoryPhase {
    /// Host is currently in a story/mission cutscene; guest stays in free roam and waits to regroup.
    HostInCutscene { host_id: u8, in_mission: bool },
    /// Host's cutscene just ended and host is healthy while guest is far away; neutral F1 regroup hint.
    CutsceneEndedRegroup { host_id: u8, in_mission: bool, dist_m: Option<u32> },
    /// Host confirmed a retry (`attempt_seq` bumped) while guest is far away; voluntary F1 regroup hint.
    CheckpointRetryRegroup { host_id: u8, attempt_seq: u32, dist_m: Option<u32> },
    /// Host is healthy in an active story mission with an explicitly marked Host waypoint objective.
    HostMissionObjective {
        host_id: u8,
        mission_seq: u32,
        attempt_seq: u32,
        obj_dist_m: Option<u32>,
        host_dist_m: Option<u32>,
        far: bool,
    },
    /// Host is healthy in an active story mission (no explicit objective marked).
    HostInMission { host_id: u8, dist_m: Option<u32>, far: bool },
    /// Host is in a story mission while paused.
    HostMissionPaused { host_id: u8 },
    /// Mission ended (`IN_MISSION` dropped `1 -> 0`): strictly neutral until Host confirms via F1.
    PendingHostOutcome { retry_armed: bool },
    /// Brief advisory reminder shown to the Primary Host in `PendingOutcome` when F1 menu is closed.
    HostPendingConfirm { retry_armed: bool },
    /// Brief timed banner for an authoritative Host-confirmed outcome (or Host disconnect).
    OutcomeBanner { outcome: StoryOutcome, mission_seq: u32 },
}

/// Duration (ms) to display an authoritative post-mission outcome banner on Guest HUD.
pub const OUTCOME_BANNER_MS: f64 = 8_000.0;
/// Maximum valid world coordinate magnitude accepted for an explicit Host story objective
/// (matches `coop_proto::MAX_COORD`).
pub const MAX_STORY_COORD: f32 = 20_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeenOutcomeKey {
    session_id: u32,
    mission_seq: u32,
    attempt_seq: u32,
    outcome: u8,
}

/// Stateful pure watcher producing [`GuestStoryPhase`] HUD guidance for guests (and a brief
/// `PendingOutcome` F1 confirmation reminder for the Primary Host).
///
/// Guarantees:
/// - Never freezes or auto-warps.
/// - Never infers mission completion, victory, or failure from a falling `IN_MISSION` flag.
/// - Never claims a save file was written upon confirmation.
/// - Ignores dead/downed host death screens so revive HUD remains authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GuestStoryGuide {
    active_host_id: Option<u8>,
    host_was_in_cutscene: bool,
    post_cutscene_since_ms: Option<f64>,
    last_seen_session: u32,
    last_seen_mission: u32,
    last_seen_attempt: u32,
    pending_retry_attempt: Option<u32>,
    announced_retry_key: Option<(u32, u32, u32)>,
    post_retry_since_ms: Option<(u32, f64)>,
    last_outcome_key: Option<SeenOutcomeKey>,
    active_outcome: Option<(StoryOutcome, u32, f64)>,
}

impl GuestStoryGuide {
    pub fn reset(&mut self) {
        *self = GuestStoryGuide::default();
    }

    /// Clears any active post-cutscene or post-retry regroup reminder after the player voluntarily triggers F1 regroup.
    pub fn on_voluntary_regroup(&mut self) {
        self.post_cutscene_since_ms = None;
        self.post_retry_since_ms = None;
    }

    /// Tracks wrap-safe forward `attempt_seq` advances on the same `(session_id, mission_seq)` across
    /// all non-Idle phases (`PendingOutcome`, `Cutscene`, `Paused`, `Active`) so a retry armed before
    /// returning to `Active` surfaces `CheckpointRetryRegroup` exactly once.
    fn observe_attempt(&mut self, session_id: u32, mission_seq: u32, attempt_seq: u32) {
        if mission_seq == 0 || attempt_seq == 0 {
            return;
        }
        if self.last_seen_mission != mission_seq {
            self.last_seen_mission = mission_seq;
            self.last_seen_attempt = attempt_seq;
            self.pending_retry_attempt = None;
            self.post_retry_since_ms = None;
            return;
        }
        let delta = attempt_seq.wrapping_sub(self.last_seen_attempt);
        if self.last_seen_attempt > 0 && delta != 0 && delta < 0x8000_0000 {
            self.last_seen_attempt = attempt_seq;
            if self.announced_retry_key != Some((session_id, mission_seq, attempt_seq)) {
                self.pending_retry_attempt = Some(attempt_seq);
            }
        }
    }

    /// Evaluates one tick of guest story/cutscene guidance using the frozen authoritative
    /// [`StorySnapshot`] contract when connected and synced, falling back cleanly to
    /// raw remote `IN_MISSION`/`IN_CUTSCENE` telemetry when no valid snapshot is present.
    #[allow(clippy::too_many_arguments)]
    pub fn step_with_contract(
        &mut self,
        connected: bool,
        world_settled: bool,
        local_id: u8,
        local_role: u8,
        local_story: Story,
        local_pos: Option<Vec3>,
        local_vehicle_net_id: u32,
        remotes: &[RemotePlayerSlot],
        story_snap: Option<&StorySnapshot>,
        now_ms: f64,
    ) -> Option<GuestStoryPhase> {
        if !connected || !world_settled || local_id == 0 {
            self.reset();
            return None;
        }
        let Some(snap) = story_snap.filter(|s| s.is_valid()) else {
            return self.step(
                connected,
                world_settled,
                local_id,
                local_role,
                local_story,
                local_pos,
                local_vehicle_net_id,
                remotes,
                now_ms,
            );
        };

        // Primary Host view: surface `PendingOutcome` confirmation reminder while F1 is closed;
        // when the canonical contract is `Idle` and the canonical Host is NOT busy locally, fall
        // through to raw active-mission leader guidance so Primary can also assist Secondary or
        // Extra teammates who launch a mission in free roam.
        if snap.is_host(local_id) {
            if snap.story_phase() == StoryPhase::PendingOutcome && !local_story.in_cutscene {
                self.active_host_id = None;
                self.host_was_in_cutscene = false;
                self.post_cutscene_since_ms = None;
                self.pending_retry_attempt = None;
                self.post_retry_since_ms = None;
                self.active_outcome = None;
                return Some(GuestStoryPhase::HostPendingConfirm {
                    retry_armed: snap.retry_armed(),
                });
            }
            if snap.story_phase() == StoryPhase::Idle
                && !local_story.busy()
                && select_active_mission_leader(local_id, local_role, false, remotes).is_some()
            {
                return self.step(
                    connected,
                    world_settled,
                    local_id,
                    local_role,
                    local_story,
                    local_pos,
                    local_vehicle_net_id,
                    remotes,
                    now_ms,
                );
            }
            self.active_host_id = None;
            self.host_was_in_cutscene = false;
            self.post_cutscene_since_ms = None;
            self.pending_retry_attempt = None;
            self.post_retry_since_ms = None;
            self.active_outcome = None;
            return None;
        }

        // Guest view: never interfere with a local story mission or cutscene.
        if local_story.busy() {
            self.host_was_in_cutscene = false;
            self.post_cutscene_since_ms = None;
            self.pending_retry_attempt = None;
            self.post_retry_since_ms = None;
            self.active_outcome = None;
            return None;
        }

        let newly_joined_session = self.last_seen_session != snap.session_id;
        if newly_joined_session {
            self.last_seen_session = snap.session_id;
            self.last_seen_mission = 0;
            self.last_seen_attempt = 0;
            self.pending_retry_attempt = None;
            self.announced_retry_key = None;
            self.host_was_in_cutscene = false;
            self.post_cutscene_since_ms = None;
            self.post_retry_since_ms = None;
            self.active_outcome = None;
        }

        let phase = snap.story_phase();
        let host_slot = remotes
            .iter()
            .find(|r| r.active != 0 && r.player_id == snap.host_id && r.player_id != 0 && r.age_ms < u32::MAX);

        match phase {
            StoryPhase::Idle => {
                self.last_seen_mission = 0;
                self.last_seen_attempt = 0;
                self.pending_retry_attempt = None;
                self.post_retry_since_ms = None;

                let outcome = snap.story_outcome();
                if outcome != StoryOutcome::None && snap.last_outcome_mission_seq != 0 {
                    let key = SeenOutcomeKey {
                        session_id: snap.session_id,
                        mission_seq: snap.last_outcome_mission_seq,
                        attempt_seq: snap.last_outcome_attempt_seq,
                        outcome: outcome as u8,
                    };
                    if newly_joined_session {
                        // Late join directly into an Idle session: baseline historical outcome
                        // silently so newly joined Guests never see an old mission banner.
                        self.last_outcome_key = Some(key);
                        self.active_outcome = None;
                    } else if self.last_outcome_key != Some(key) {
                        self.last_outcome_key = Some(key);
                        self.active_outcome = Some((outcome, snap.last_outcome_mission_seq, now_ms));
                    }
                } else {
                    self.active_outcome = None;
                }

                if let Some((out, mseq, since)) = self.active_outcome {
                    if now_ms >= since && now_ms - since < OUTCOME_BANNER_MS {
                        return Some(GuestStoryPhase::OutcomeBanner { outcome: out, mission_seq: mseq });
                    }
                    self.active_outcome = None;
                }

                // Free-roam Host cutscene guidance (non-mission cutscenes) still works seamlessly.
                self.step(
                    connected,
                    world_settled,
                    local_id,
                    local_role,
                    local_story,
                    local_pos,
                    local_vehicle_net_id,
                    remotes,
                    now_ms,
                )
            }
            StoryPhase::PendingOutcome => {
                self.host_was_in_cutscene = false;
                self.post_cutscene_since_ms = None;
                self.post_retry_since_ms = None;
                self.active_outcome = None;
                self.observe_attempt(snap.session_id, snap.mission_seq, snap.attempt_seq);
                Some(GuestStoryPhase::PendingHostOutcome {
                    retry_armed: snap.retry_armed(),
                })
            }
            StoryPhase::Cutscene => {
                self.active_outcome = None;
                self.post_cutscene_since_ms = None;
                self.post_retry_since_ms = None;
                self.observe_attempt(snap.session_id, snap.mission_seq, snap.attempt_seq);
                if host_slot.is_some_and(|h| check_host_health(h) == HostHealth::DeadOrDown) {
                    self.host_was_in_cutscene = false;
                    return None;
                }
                self.host_was_in_cutscene = true;
                Some(GuestStoryPhase::HostInCutscene {
                    host_id: snap.host_id,
                    in_mission: true,
                })
            }
            StoryPhase::Paused => {
                self.active_outcome = None;
                self.post_cutscene_since_ms = None;
                self.post_retry_since_ms = None;
                self.observe_attempt(snap.session_id, snap.mission_seq, snap.attempt_seq);
                Some(GuestStoryPhase::HostMissionPaused { host_id: snap.host_id })
            }
            StoryPhase::Active => {
                self.active_outcome = None;
                if host_slot.is_some_and(|h| check_host_health(h) == HostHealth::DeadOrDown) {
                    self.host_was_in_cutscene = false;
                    self.post_cutscene_since_ms = None;
                    self.post_retry_since_ms = None;
                    return None;
                }

                self.observe_attempt(snap.session_id, snap.mission_seq, snap.attempt_seq);

                let healthy_host = host_slot.filter(|h| check_host_health(h) == HostHealth::Healthy);
                let (dist_m, already_near, far_enough) = match healthy_host {
                    Some(host) => {
                        let same_veh = local_vehicle_net_id != 0
                            && host.flags & pflag::IN_VEHICLE != 0
                            && host.vehicle_net_id == local_vehicle_net_id;
                        match local_pos {
                            Some(lp) if lp.iter().all(|c| c.is_finite()) => {
                                let xy = (lp[0] - host.pos[0]).hypot(lp[1] - host.pos[1]);
                                let dz = (lp[2] - host.pos[2]).abs();
                                let near = same_veh || (xy <= REGROUP_ALREADY_NEAR_M && dz <= REGROUP_ALREADY_NEAR_Z_M);
                                let far_away = !same_veh
                                    && (xy > REGROUP_HINT_FAR_M || (xy > REGROUP_ALREADY_NEAR_M && dz > REGROUP_ALREADY_NEAR_Z_M));
                                (Some(xy.round() as u32), near, far_away)
                            }
                            _ => (None, same_veh, false),
                        }
                    }
                    None => (None, false, false),
                };

                if let Some(attempt) = self.pending_retry_attempt
                    && healthy_host.is_some()
                {
                    self.pending_retry_attempt = None;
                    self.announced_retry_key = Some((snap.session_id, snap.mission_seq, attempt));
                    if !already_near && far_enough {
                        self.post_retry_since_ms = Some((attempt, now_ms));
                        // Prefer the specific retry regroup banner over a duplicate post-cutscene banner
                        // when a retry passes through a brief checkpoint intro cutscene.
                        self.host_was_in_cutscene = false;
                        self.post_cutscene_since_ms = None;
                    }
                }
                if self.host_was_in_cutscene {
                    self.host_was_in_cutscene = false;
                    if !already_near && far_enough {
                        self.post_cutscene_since_ms = Some(now_ms);
                    } else {
                        self.post_cutscene_since_ms = None;
                    }
                }
                if already_near {
                    self.post_cutscene_since_ms = None;
                    self.post_retry_since_ms = None;
                }

                if let Some(since) = self.post_cutscene_since_ms {
                    if now_ms >= since && now_ms - since < POST_CUTSCENE_HINT_MS && !already_near {
                        return Some(GuestStoryPhase::CutsceneEndedRegroup {
                            host_id: snap.host_id,
                            in_mission: true,
                            dist_m,
                        });
                    }
                    self.post_cutscene_since_ms = None;
                }
                if let Some((attempt, since)) = self.post_retry_since_ms {
                    if now_ms >= since && now_ms - since < POST_CUTSCENE_HINT_MS && !already_near {
                        return Some(GuestStoryPhase::CheckpointRetryRegroup {
                            host_id: snap.host_id,
                            attempt_seq: attempt,
                            dist_m,
                        });
                    }
                    self.post_retry_since_ms = None;
                }

                if let Some(obj_pos) = guest_story_objective(connected, world_settled, local_id, snap) {
                    let obj_dist_m = local_pos
                        .filter(|lp| lp.iter().all(|c| c.is_finite()))
                        .map(|lp| (lp[0] - obj_pos[0]).hypot(lp[1] - obj_pos[1]).round() as u32);
                    return Some(GuestStoryPhase::HostMissionObjective {
                        host_id: snap.host_id,
                        mission_seq: snap.mission_seq,
                        attempt_seq: snap.attempt_seq,
                        obj_dist_m,
                        host_dist_m: dist_m,
                        far: far_enough,
                    });
                }

                Some(GuestStoryPhase::HostInMission {
                    host_id: snap.host_id,
                    dist_m,
                    far: far_enough,
                })
            }
        }
    }

    /// Evaluates one tick of guest story/cutscene guidance.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        connected: bool,
        world_settled: bool,
        local_id: u8,
        local_role: u8,
        local_story: Story,
        local_pos: Option<Vec3>,
        local_vehicle_net_id: u32,
        remotes: &[RemotePlayerSlot],
        now_ms: f64,
    ) -> Option<GuestStoryPhase> {
        if !connected || !world_settled || local_id == 0 || local_story.busy() {
            self.reset();
            return None;
        }
        let Some(host) = select_active_mission_leader(local_id, local_role, false, remotes)
            .or_else(|| select_current_host(local_id, local_role, false, remotes))
        else {
            self.reset();
            return None;
        };
        if self.active_host_id != Some(host.player_id) {
            self.active_host_id = Some(host.player_id);
            self.host_was_in_cutscene = false;
            self.post_cutscene_since_ms = None;
        }

        let host_story = Story::of_pose(host.flags);
        match check_host_health(host) {
            HostHealth::Stale | HostHealth::InvalidPos | HostHealth::DeadOrDown => {
                // Never treat a dead/downed host's death camera or stale telemetry as a story cutscene.
                self.host_was_in_cutscene = false;
                self.post_cutscene_since_ms = None;
                None
            }
            HostHealth::InCutscene => {
                self.host_was_in_cutscene = true;
                self.post_cutscene_since_ms = None;
                Some(GuestStoryPhase::HostInCutscene {
                    host_id: host.player_id,
                    in_mission: host_story.in_mission,
                })
            }
            HostHealth::Paused => {
                self.post_cutscene_since_ms = None;
                host_story
                    .in_mission
                    .then_some(GuestStoryPhase::HostMissionPaused { host_id: host.player_id })
            }
            HostHealth::Healthy => {
                let same_veh = local_vehicle_net_id != 0
                    && host.flags & pflag::IN_VEHICLE != 0
                    && host.vehicle_net_id == local_vehicle_net_id;
                let (dist_m, already_near, far_enough) = match local_pos {
                    Some(lp) if lp.iter().all(|c| c.is_finite()) => {
                        let xy = (lp[0] - host.pos[0]).hypot(lp[1] - host.pos[1]);
                        let dz = (lp[2] - host.pos[2]).abs();
                        let near = same_veh || (xy <= REGROUP_ALREADY_NEAR_M && dz <= REGROUP_ALREADY_NEAR_Z_M);
                        let far_away = !same_veh && (xy > REGROUP_HINT_FAR_M || (xy > REGROUP_ALREADY_NEAR_M && dz > REGROUP_ALREADY_NEAR_Z_M));
                        (Some(xy.round() as u32), near, far_away)
                    }
                    _ => (None, same_veh, false),
                };

                if self.host_was_in_cutscene {
                    self.host_was_in_cutscene = false;
                    if !already_near && far_enough {
                        self.post_cutscene_since_ms = Some(now_ms);
                    } else {
                        self.post_cutscene_since_ms = None;
                    }
                }
                if already_near {
                    self.post_cutscene_since_ms = None;
                }

                if let Some(since) = self.post_cutscene_since_ms {
                    if now_ms >= since && now_ms - since < POST_CUTSCENE_HINT_MS && !already_near {
                        return Some(GuestStoryPhase::CutsceneEndedRegroup {
                            host_id: host.player_id,
                            in_mission: host_story.in_mission,
                            dist_m,
                        });
                    }
                    self.post_cutscene_since_ms = None;
                }

                if host_story.in_mission {
                    Some(GuestStoryPhase::HostInMission {
                        host_id: host.player_id,
                        dist_m,
                        far: far_enough,
                    })
                } else {
                    // Never infer mission completion or failure from a falling `IN_MISSION` flag.
                    None
                }
            }
        }
    }
}

/// F1 Menu Row-0 display hint reflecting the current host regroup status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RegroupMenuHint {
    /// Local player is the host or no remote host is present: standard `TP TO TEAMMATE`.
    #[default]
    Teammate,
    /// Guest with a current healthy host available for voluntary regroup.
    HostReady { dist_m: Option<u32> },
    /// Guest whose current host is temporarily unhealthy (cutscene, downed, paused, stale, loading).
    HostWaiting(&'static str),
    /// Guest already standing beside or riding in the same vehicle as the host.
    AlreadyWithHost,
}

/// Computes the concise F1 Menu Row-0 regroup label state from live session telemetry.
pub fn regroup_menu_hint(
    connected: bool,
    local_id: u8,
    local_role: u8,
    local_in_mission: bool,
    local_pos: Option<Vec3>,
    local_vehicle_net_id: u32,
    remotes: &[RemotePlayerSlot],
) -> RegroupMenuHint {
    if !connected || local_id == 0 {
        return RegroupMenuHint::Teammate;
    }
    let host = if !local_in_mission {
        select_active_mission_leader(local_id, local_role, false, remotes)
            .or_else(|| select_current_host(local_id, local_role, false, remotes))
    } else {
        select_current_host(local_id, local_role, local_in_mission, remotes)
    };
    let Some(host) = host else {
        return RegroupMenuHint::Teammate;
    };
    match check_host_health(host) {
        HostHealth::Stale => RegroupMenuHint::HostWaiting("STALE"),
        HostHealth::InvalidPos => RegroupMenuHint::HostWaiting("LOADING"),
        HostHealth::DeadOrDown => RegroupMenuHint::HostWaiting("DOWNED"),
        HostHealth::InCutscene => RegroupMenuHint::HostWaiting("CUTSCENE"),
        HostHealth::Paused => RegroupMenuHint::HostWaiting("PAUSED"),
        HostHealth::Healthy => {
            let host_veh = if host.flags & pflag::IN_VEHICLE != 0 { host.vehicle_net_id } else { 0 };
            if host_veh != 0 && local_vehicle_net_id == host_veh {
                return RegroupMenuHint::AlreadyWithHost;
            }
            if let Some(lp) = local_pos
                && lp.iter().all(|c| c.is_finite())
            {
                let xy = (lp[0] - host.pos[0]).hypot(lp[1] - host.pos[1]);
                let dz = (lp[2] - host.pos[2]).abs();
                if host_veh == 0 && xy <= REGROUP_ALREADY_NEAR_M && dz <= REGROUP_ALREADY_NEAR_Z_M {
                    return RegroupMenuHint::AlreadyWithHost;
                }
                return RegroupMenuHint::HostReady { dist_m: Some(xy.round() as u32) };
            }
            RegroupMenuHint::HostReady { dist_m: None }
        }
    }
}

/// Local player preconditions checked before a voluntary F1 regroup may proceed.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LocalRegroupState {
    pub local_id: u8,
    pub assigned_role: u8,
    pub world_settled: bool,
    pub server_connected: bool,
    pub loading: bool,
    pub faded: bool,
    pub player_switching: bool,
    pub in_cutscene: bool,
    pub in_mission: bool,
    pub dead_or_down: bool,
    pub reviving: bool,
    pub muted: bool,
    pub pos: Option<Vec3>,
    pub in_vehicle_driver: bool,
    pub local_vehicle_net_id: u32,
}

/// Why a voluntary F1 regroup request was safely declined without moving the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegroupBlockReason {
    NotConnected,
    LocalDowned,
    LocalBusy,
    Cooldown,
    NoHost { is_guest: bool },
    HostStale,
    HostInvalidPos,
    HostDeadOrDown,
    HostInCutscene,
    HostPaused,
    AlreadySameVehicle,
    AlreadyNearHost,
}

impl RegroupBlockReason {
    /// Short uppercase toast string suitable for the F1 menu footer (`<= 20` ASCII chars
    /// so open F1 menu + toast always renders with headroom inside `MAX_RECTS_PER_FRAME`).
    pub fn toast(self) -> &'static str {
        match self {
            RegroupBlockReason::NotConnected => "NOT CONNECTED",
            RegroupBlockReason::LocalDowned => "UNAVAILABLE DOWN",
            RegroupBlockReason::LocalBusy => "BUSY - TRY LATER",
            RegroupBlockReason::Cooldown => "WAIT A MOMENT",
            RegroupBlockReason::NoHost { is_guest: true } => "NO HOST ONLINE",
            RegroupBlockReason::NoHost { is_guest: false } => "NO TEAMMATE ONLINE",
            RegroupBlockReason::HostStale => "HOST SIGNAL LOST",
            RegroupBlockReason::HostInvalidPos => "HOST LOADING",
            RegroupBlockReason::HostDeadOrDown => "HOST IS DOWN",
            RegroupBlockReason::HostInCutscene => "HOST IN CUTSCENE",
            RegroupBlockReason::HostPaused => "HOST IS PAUSED",
            RegroupBlockReason::AlreadySameVehicle => "ALREADY WITH HOST",
            RegroupBlockReason::AlreadyNearHost => "ALREADY NEAR HOST",
        }
    }
}

/// Validated voluntary regroup plan targeting a current healthy host (or selected teammate).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegroupTarget {
    pub player_id: u8,
    pub is_host: bool,
    pub host_pos: Vec3,
    pub host_heading: f32,
    pub host_vehicle_net_id: u32,
    pub dest_spot: Vec3,
    pub bring_local_vehicle: bool,
    /// Deterministic non-overlapping candidate slot (`0..`) for 2–4 player regroup spacing.
    pub regroup_slot: usize,
}

/// Validates a voluntary F1 regroup (or explicit teammate warp) request.
///
/// Always checks local safety first, prefers the current remote host when the local
/// player is a guest, requires the target to be current (`age_ms <= HOST_FRESH_MS`)
/// and healthy (playable coords, alive, unpaused, not in cutscene), and avoids
/// redundant warps when already beside or seated with the host.
pub fn evaluate_voluntary_regroup(
    local: &LocalRegroupState,
    requested_player_id: Option<u8>,
    remotes: &[RemotePlayerSlot],
    last_regroup_ms: f64,
    now_ms: f64,
) -> Result<RegroupTarget, RegroupBlockReason> {
    if !local.server_connected || !local.world_settled || local.local_id == 0 {
        return Err(RegroupBlockReason::NotConnected);
    }
    if local.dead_or_down {
        return Err(RegroupBlockReason::LocalDowned);
    }
    if local.loading || local.faded || local.player_switching || local.in_cutscene || local.reviving || local.muted {
        return Err(RegroupBlockReason::LocalBusy);
    }
    if now_ms >= last_regroup_ms && now_ms - last_regroup_ms < REGROUP_COOLDOWN_MS {
        return Err(RegroupBlockReason::Cooldown);
    }

    let current_host = select_current_host(local.local_id, local.assigned_role, local.in_mission, remotes);
    let active_mission_leader = if !local.in_mission {
        select_active_mission_leader(local.local_id, local.assigned_role, false, remotes)
    } else {
        None
    };
    let (target, is_host) = match requested_player_id {
        Some(pid) if pid != 0 => {
            let Some(slot) = remotes
                .iter()
                .find(|r| r.active != 0 && r.player_id == pid && r.player_id != local.local_id && r.age_ms < u32::MAX)
            else {
                return Err(RegroupBlockReason::NoHost { is_guest: current_host.is_some() });
            };
            (slot, current_host.is_some_and(|h| h.player_id == slot.player_id))
        }
        _ => match current_host {
            Some(host) => {
                // If the canonical host is idle in free roam while another teammate (`Secondary`/`Any`)
                // is actively running a mission, route F1 Regroup directly to the active mission leader.
                if host.flags & (pflag::IN_MISSION | pflag::IN_CUTSCENE) == 0
                    && let Some(leader) = active_mission_leader
                    && leader.player_id != host.player_id
                {
                    (leader, false)
                } else {
                    (host, true)
                }
            }
            None => {
                // Local is the canonical host: prefer a healthy teammate actively running a mission,
                // otherwise any healthy remote teammate in free roam.
                let active_remotes = remotes
                    .iter()
                    .filter(|r| r.active != 0 && r.player_id != 0 && r.player_id != local.local_id && r.age_ms < u32::MAX);
                let healthy_mission_mate = active_mission_leader.filter(|r| check_host_health(r) == HostHealth::Healthy);
                let healthy_mate = active_remotes
                    .clone()
                    .filter(|r| check_host_health(r) == HostHealth::Healthy)
                    .min_by_key(|r| r.player_id);
                let Some(slot) = healthy_mission_mate
                    .or(healthy_mate)
                    .or_else(|| active_remotes.min_by_key(|r| r.player_id))
                else {
                    return Err(RegroupBlockReason::NoHost { is_guest: false });
                };
                (slot, false)
            }
        },
    };

    match check_host_health(target) {
        HostHealth::Healthy => {}
        HostHealth::Stale => return Err(RegroupBlockReason::HostStale),
        HostHealth::InvalidPos => return Err(RegroupBlockReason::HostInvalidPos),
        HostHealth::DeadOrDown => return Err(RegroupBlockReason::HostDeadOrDown),
        HostHealth::InCutscene => return Err(RegroupBlockReason::HostInCutscene),
        HostHealth::Paused => return Err(RegroupBlockReason::HostPaused),
    }

    let host_vehicle_net_id = if target.flags & pflag::IN_VEHICLE != 0 {
        target.vehicle_net_id
    } else {
        0
    };
    if host_vehicle_net_id != 0 && local.local_vehicle_net_id == host_vehicle_net_id {
        return Err(RegroupBlockReason::AlreadySameVehicle);
    }
    if host_vehicle_net_id == 0
        && let Some(lp) = local.pos
        && lp.iter().all(|c| c.is_finite())
    {
        let xy = (lp[0] - target.pos[0]).hypot(lp[1] - target.pos[1]);
        let dz = (lp[2] - target.pos[2]).abs();
        if xy <= REGROUP_ALREADY_NEAR_M && dz <= REGROUP_ALREADY_NEAR_Z_M {
            return Err(RegroupBlockReason::AlreadyNearHost);
        }
    }

    // Never drop a whole driven vehicle onto a host actively running an on-foot story mission.
    let target_in_mission = target.flags & pflag::IN_MISSION != 0;
    let bring_local_vehicle = host_vehicle_net_id == 0 && local.in_vehicle_driver && !target_in_mission;
    let regroup_slot = participant_regroup_slot(local.local_id, target.player_id, remotes);
    let dest_spot = if bring_local_vehicle {
        beside::beside_spot(
            target.pos,
            target.heading,
            (regroup_slot % usize::from(beside::BESIDE_SPOTS)) as u8,
        )
    } else {
        let spots = beside::candidate_spots(target.pos, target.heading, BEHIND_M);
        spots[regroup_slot % spots.len()]
    };

    Ok(RegroupTarget {
        player_id: target.player_id,
        is_host,
        host_pos: target.pos,
        host_heading: target.heading,
        host_vehicle_net_id,
        dest_spot,
        bring_local_vehicle,
        regroup_slot,
    })
}

/// Picks the first candidate regroup spot around `host_pos` that is at least
/// [`beside::BESIDE_CLEAR_M`] away from every nearby vehicle position, falling back
/// to the primary spot when all spots are crowded.
pub fn pick_clear_regroup_spot(
    host_pos: Vec3,
    host_heading: f32,
    bring_local_vehicle: bool,
    nearby_vehicles: &[Vec3],
) -> Vec3 {
    pick_clear_regroup_spot_for_slot(host_pos, host_heading, bring_local_vehicle, nearby_vehicles, 0)
}

/// Slot-rotated variant of [`pick_clear_regroup_spot`] for 2–4 player parties so multiple
/// teammates regrouping simultaneously prefer distinct non-overlapping positions.
pub fn pick_clear_regroup_spot_for_slot(
    host_pos: Vec3,
    host_heading: f32,
    bring_local_vehicle: bool,
    nearby_vehicles: &[Vec3],
    regroup_slot: usize,
) -> Vec3 {
    let min_clear = if bring_local_vehicle {
        beside::BESIDE_CLEAR_M * 1.75
    } else {
        beside::BESIDE_CLEAR_M
    };
    let candidates: Vec<Vec3> = if bring_local_vehicle {
        (0..beside::BESIDE_SPOTS)
            .map(|k| beside::beside_spot(host_pos, host_heading, k))
            .collect()
    } else {
        beside::candidate_spots(host_pos, host_heading, BEHIND_M)
    };
    let start = regroup_slot % candidates.len();
    let primary = candidates[start];
    (0..candidates.len())
        .map(|off| candidates[(start + off) % candidates.len()])
        .find(|&spot| !nearby_vehicles.iter().any(|&vp| far(spot, vp) < min_clear))
        .unwrap_or(primary)
}

/// Live local and session preconditions evaluated every tick for in-flight waypoint
/// teleports and deferred vehicle seating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegroupSafety {
    pub world_settled: bool,
    pub server_connected: bool,
    pub local_id: u8,
    pub assigned_role: u8,
    pub local_in_mission: bool,
    /// True on frame 0 of a local cutscene/replay, mission cinematic camera, or character switch
    /// (`story.in_cutscene || signals.cutscene_now() || player_switching`).
    pub local_cutscene: bool,
    pub loading: bool,
    pub faded: bool,
    /// True when the local ped is dead, dying, co-op Downed, or in a non-Alive server revive state.
    pub local_dead_or_down: bool,
    /// True when local revival/resurrection, team-wipe rejoin, or reviving a downed teammate is active.
    pub revival_active: bool,
    /// True on a tick where `PlayerPedId` changed (character swap or local-player resurrect).
    pub ped_changed: bool,
    pub muted: bool,
    pub local_in_vehicle: bool,
}

impl RegroupSafety {
    /// Whether starting or continuing a map-waypoint teleport is locally safe this tick.
    /// Does not require `server_connected` so offline free-roam waypoint warps keep working.
    pub fn allows_waypoint_tp(&self) -> bool {
        self.world_settled
            && !self.loading
            && !self.faded
            && !self.local_cutscene
            && !self.local_dead_or_down
            && !self.revival_active
            && !self.ped_changed
            && !self.muted
    }

    /// Whether an in-flight [`crate::sandbox::WaypointTeleporter`] must cancel and unfreeze
    /// immediately because a local engine takeover started mid-warp.
    ///
    /// Note: a remote-only disconnect or remote host change cancels deferred seating immediately
    /// via [`DeferredRegroupSeat`], while allowing the already-moved local ped/vehicle to finish
    /// its brief (`<= 1.2 s`) vertical ground landing so it does not drop through unloaded terrain.
    pub fn must_cancel_waypoint_tp(&self, is_regroup: bool, started_in_mission: bool) -> bool {
        !self.allows_waypoint_tp() || (is_regroup && !started_in_mission && self.local_in_mission)
    }
}

/// Why an in-flight deferred vehicle seating attempt was safely aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegroupAbortReason {
    LocalCutscene,
    Loading,
    Revival,
    PedChanged,
    Muted,
    LocalMission,
    Disconnected,
    HostChanged,
    TargetUnavailable,
    TargetLeftVehicle,
    AlreadyInVehicle,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingDeferredSeat {
    target_player_id: u8,
    is_host: bool,
    vehicle_net_id: u32,
    started_in_mission: bool,
    deadline_ms: f64,
}

/// One-tick decision emitted by [`DeferredRegroupSeat::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredSeatStep {
    Idle,
    /// All invariants still hold; wait for ground landing or for the vehicle proxy to stream in.
    Waiting,
    /// Ground landing completed and all local/remote/host checks passed: attempt passenger seat now.
    TrySeat {
        target_player_id: u8,
        is_host: bool,
        vehicle_net_id: u32,
    },
    /// Aborted and cleared internally; never seats the local player.
    Aborted(RegroupAbortReason),
}

/// Pure state machine governing post-warp deferred passenger seating after a cross-map regroup.
///
/// Always validates local interrupts (cutscene, loading, revival, ped change, mute, mission start),
/// disconnect, host changes, and target vehicle continuity on EVERY tick — even while
/// `WaypointTeleporter` is still streaming ground collision — so a brief interruption can never
/// survive across ticks or seat the player into the wrong vehicle.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct DeferredRegroupSeat {
    pending: Option<PendingDeferredSeat>,
}

impl DeferredRegroupSeat {
    pub fn is_armed(&self) -> bool {
        self.pending.is_some()
    }

    /// Arms deferred seating for a regroup into `vehicle_net_id` (clears if target or net_id is 0).
    pub fn arm(
        &mut self,
        target_player_id: u8,
        is_host: bool,
        vehicle_net_id: u32,
        started_in_mission: bool,
        now_ms: f64,
    ) {
        if target_player_id == 0 || vehicle_net_id == 0 {
            self.pending = None;
            return;
        }
        self.pending = Some(PendingDeferredSeat {
            target_player_id,
            is_host,
            vehicle_net_id,
            started_in_mission,
            deadline_ms: now_ms + DEFERRED_SEAT_WINDOW_MS,
        });
    }

    pub fn clear(&mut self) {
        self.pending = None;
    }

    pub fn mark_seated(&mut self) {
        self.pending = None;
    }

    /// Immediately aborts if the regroup target left the session.
    pub fn on_player_left(&mut self, player_id: u8) -> bool {
        if self.pending.is_some_and(|p| p.target_player_id == player_id) {
            self.pending = None;
            return true;
        }
        false
    }

    /// Immediately aborts if the target vehicle despawned.
    pub fn on_vehicle_despawn(&mut self, vehicle_net_id: u32) -> bool {
        if self.pending.is_some_and(|p| p.vehicle_net_id == vehicle_net_id) {
            self.pending = None;
            return true;
        }
        false
    }

    /// Evaluates one tick of deferred passenger seating.
    pub fn step(
        &mut self,
        safety: &RegroupSafety,
        remotes: &[RemotePlayerSlot],
        waypoint_active: bool,
        now_ms: f64,
    ) -> DeferredSeatStep {
        let Some(p) = self.pending else {
            return DeferredSeatStep::Idle;
        };

        // 1. Local safety & engine-takeover interrupts (checked even while ground is streaming).
        if safety.loading || !safety.world_settled {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::Loading);
        }
        if safety.ped_changed {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::PedChanged);
        }
        if safety.local_dead_or_down || safety.revival_active {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::Revival);
        }
        if safety.local_cutscene || safety.faded {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::LocalCutscene);
        }
        if safety.muted {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::Muted);
        }
        if !p.started_in_mission && safety.local_in_mission {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::LocalMission);
        }
        if safety.local_in_vehicle {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::AlreadyInVehicle);
        }

        // 2. Session disconnect.
        if !safety.server_connected || safety.local_id == 0 {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::Disconnected);
        }

        // 3. Host change: a host regroup must never seat into an ex-host after leadership shifts.
        if p.is_host {
            let current_host =
                select_current_host(safety.local_id, safety.assigned_role, safety.local_in_mission, remotes);
            if current_host.map(|h| h.player_id) != Some(p.target_player_id) {
                self.pending = None;
                return DeferredSeatStep::Aborted(RegroupAbortReason::HostChanged);
            }
        }

        // 4. Target health & vehicle continuity.
        let Some(slot) = remotes.iter().find(|s| s.player_id == p.target_player_id) else {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::TargetUnavailable);
        };
        if check_host_health(slot) != HostHealth::Healthy {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::TargetUnavailable);
        }
        if slot.flags & pflag::IN_VEHICLE == 0 || slot.vehicle_net_id != p.vehicle_net_id {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::TargetLeftVehicle);
        }

        // 5. Window expiry.
        if now_ms >= p.deadline_ms {
            self.pending = None;
            return DeferredSeatStep::Aborted(RegroupAbortReason::Expired);
        }

        // 6. Wait for ground landing before attempting `SetPedIntoVehicle`.
        if waypoint_active {
            return DeferredSeatStep::Waiting;
        }

        DeferredSeatStep::TrySeat {
            target_player_id: p.target_player_id,
            is_host: p.is_host,
            vehicle_net_id: p.vehicle_net_id,
        }
    }
}

/// Picks the first passenger seat (`0..max_passengers`) that is neither occupied locally nor
/// claimed by a fresh remote player in `vehicle_net_id` (preventing seat collisions right
/// after a cross-map vehicle proxy spawns before remote passenger stand-ins finish seating).
pub fn pick_free_passenger_seat(
    max_passengers: i32,
    vehicle_net_id: u32,
    remotes: &[RemotePlayerSlot],
    mut seat_occupied: impl FnMut(i8) -> bool,
) -> Option<i8> {
    let max = max_passengers.clamp(0, crate::vehicle::MAX_PASSENGER_SEATS) as i8;
    (0..max).find(|&seat| {
        if seat_occupied(seat) {
            return false;
        }
        let claimed = vehicle_net_id != 0
            && remotes.iter().any(|r| {
                r.active != 0
                    && r.age_ms <= HOST_FRESH_MS
                    && r.flags & pflag::IN_VEHICLE != 0
                    && r.vehicle_net_id == vehicle_net_id
                    && r.seat == seat
            });
        !claimed
    })
}

/// Strictly decoded return value of `GetRelationshipBetweenPeds(subject, target)`.
///
/// Build `1.0.2.1` returns `0..=5` (`0` Companion, `1` Respect, `2` Like, `3` Neutral,
/// `4` Dislike, `5` Hate). Anything else (including `255 = NO_RELATIONSHIP`, negative
/// errors, or a failed native call `None`) maps to [`PedRelation::Unknown`] so it can
/// never satisfy a naive `>= 4` hostile or `<= 2` friendly check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PedRelation {
    /// `0` (Companion), `1` (Respect), or `2` (Like).
    Friendly,
    /// `3` (Neutral).
    Neutral,
    /// `4` (Dislike) or `5` (Hate).
    Hostile,
    /// Native call failed (`None`) or returned outside `0..=5` (fail-closed).
    Unknown,
}

impl PedRelation {
    pub fn from_raw(raw: Option<i32>) -> Self {
        match raw {
            Some(0..=2) => PedRelation::Friendly,
            Some(3) => PedRelation::Neutral,
            Some(4..=5) => PedRelation::Hostile,
            _ => PedRelation::Unknown,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            PedRelation::Friendly => "F",
            PedRelation::Neutral => "N",
            PedRelation::Hostile => "H",
            PedRelation::Unknown => "?",
        }
    }
}

/// Verified native inputs observed on the Host for a mission ped (`IsEntityAMissionEntity`).
///
/// Predicate directions are kept explicit:
/// - `rel_ped_to_host`: `GetRelationshipBetweenPeds(ped, host)` (ped's attitude toward host).
/// - `rel_host_to_ped`: `GetRelationshipBetweenPeds(host, ped)` (host's attitude toward ped).
/// - `in_combat_any`: `IsPedInCombat(ped, [0, 0])` (fighting anyone, e.g. an ally shooting enemies).
/// - `in_combat_with_host`: `IsPedInCombat(ped, host)` (`ped` targeting `host` specifically; `None` if call failed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissionPedSignals {
    pub rel_ped_to_host: PedRelation,
    pub rel_host_to_ped: PedRelation,
    pub same_rel_group: bool,
    pub in_combat_any: bool,
    pub in_combat_with_host: Option<bool>,
    pub has_blip: bool,
}

/// Outcome of [`classify_mission_ped`], shared by OneSync publishing and Guest->Host impact gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissionPedClass {
    pub kind: PopPedKind,
    pub prio: u8,
    /// Sets `pop_pflag::MISSION_FRIENDLY` and blocks Guest->Host `ApplyDamageToPed`.
    pub mission_friendly: bool,
    /// Whether `pop_pflag::COMBAT` should be published (never set for protected allies or third-party combat,
    /// because Guest mirrors treat `COMBAT` as hostile combat toward the local Guest player).
    pub publish_combat_flag: bool,
}

/// Fail-closed classifier for Host mission NPCs (`IsEntityAMissionEntity`).
///
/// Invariants:
/// 1. Never classifies a friendly story ally as `MissionHostile` merely because it carries
///    a map blip (`has_blip`) or is fighting mission enemies (`in_combat_any && !in_combat_with_host`).
/// 2. Checks BOTH relationship directions (`(ped, host)` and `(host, ped)`) plus `same_rel_group`.
/// 3. Fails closed (`mission_friendly = true`, never `MissionHostile`, never `COMBAT`) when:
///    - either relationship query fails or returns outside `0..=5` (e.g. `255` / `-1`),
///    - a neutral mission NPC has a blip (`has_blip`) without positive hostility toward Host,
///    - a neutral ped is fighting someone else (`in_combat_any`) and `IsPedInCombat(ped, host)` is `false` or failed (`None`).
pub fn classify_mission_ped(sig: MissionPedSignals) -> MissionPedClass {
    let ped_hates_host = sig.rel_ped_to_host == PedRelation::Hostile;
    let host_hates_ped = sig.rel_host_to_ped == PedRelation::Hostile;
    let ped_likes_host = sig.same_rel_group || sig.rel_ped_to_host == PedRelation::Friendly;
    let host_likes_ped = sig.same_rel_group || sig.rel_host_to_ped == PedRelation::Friendly;
    let attacking_host = sig.in_combat_with_host == Some(true);

    // 1. Ped's own relationship group explicitly dislikes/hates Host.
    if ped_hates_host {
        return MissionPedClass {
            kind: PopPedKind::MissionHostile,
            prio: 0,
            mission_friendly: false,
            publish_combat_flag: sig.in_combat_any || attacking_host,
        };
    }

    // 2. Confirmed friendly ally (same group, ped->host Friendly, or host->ped Friendly while not attacking Host).
    //    Protected even when blipped and even while fighting enemies (`in_combat_any == true`).
    if (ped_likes_host && (!host_hates_ped || !attacking_host)) || (host_likes_ped && !attacking_host) {
        return MissionPedClass {
            kind: PopPedKind::Ambient,
            prio: if sig.has_blip { 3 } else { 5 },
            mission_friendly: true,
            publish_combat_flag: false,
        };
    }

    // 3. Host's group explicitly dislikes/hates this non-friendly ped.
    if host_hates_ped {
        return MissionPedClass {
            kind: PopPedKind::MissionHostile,
            prio: 0,
            mission_friendly: false,
            publish_combat_flag: sig.in_combat_any || attacking_host,
        };
    }

    // 4. Non-friendly ped actively in combat specifically against Host (`IsPedInCombat(ped, host) == true`).
    if attacking_host {
        return MissionPedClass {
            kind: PopPedKind::MissionHostile,
            prio: 0,
            mission_friendly: false,
            publish_combat_flag: true,
        };
    }

    // 5. Fail-closed protection when relationship queries are Unknown (failed / 255 / invalid),
    //    when a neutral ped carries a blip (potential VIP/contact/escort), or when combat target
    //    could not be verified (`in_combat_any && in_combat_with_host.is_none()`).
    let unknown_rel = sig.rel_ped_to_host == PedRelation::Unknown || sig.rel_host_to_ped == PedRelation::Unknown;
    let unverified_combat = sig.in_combat_any && sig.in_combat_with_host.is_none();
    if unknown_rel || sig.has_blip || unverified_combat {
        return MissionPedClass {
            kind: PopPedKind::Ambient,
            prio: if sig.has_blip { 3 } else { 4 },
            mission_friendly: true,
            publish_combat_flag: false,
        };
    }

    // 6. Verified Neutral unblipped mission ped not fighting Host (non-hostile; never sets COMBAT toward Guest).
    MissionPedClass {
        kind: PopPedKind::Ambient,
        prio: 4,
        mission_friendly: false,
        publish_combat_flag: false,
    }
}

/// Pure Guest-side guard deciding whether a mirrored world ped may execute `TaskCombatPed`
/// against the local Guest player.
///
/// Any ped carrying `pop_pflag::MISSION_FRIENDLY` is strictly barred from attacking the Guest,
/// even if other combat/kind bits were unexpectedly set.
pub fn mirror_ped_is_aggressive(
    kind: u8,
    flags: u16,
    mission_wingman_on: bool,
    police_ai_on: bool,
    wanted_level: u8,
) -> bool {
    if flags & pop_pflag::MISSION_FRIENDLY != 0 {
        return false;
    }
    (flags & pop_pflag::COMBAT != 0)
        || kind == PopPedKind::Combat as u8
        || (kind == PopPedKind::MissionHostile as u8 && mission_wingman_on)
        || (kind == PopPedKind::Police as u8 && police_ai_on && wanted_level > 0)
}

/// Validates whether `pos` is finite and inside `±MAX_STORY_COORD` (matching `coop_proto::MAX_COORD`).
pub fn is_valid_story_coord(pos: Vec3) -> bool {
    pos.iter().all(|c| c.is_finite() && c.abs() <= MAX_STORY_COORD)
}

/// Returns the Guest's active verified story objective coordinate ONLY when:
/// - connected, settled, valid local ID,
/// - snapshot is valid and local player is NOT the authoritative Primary Host,
/// - authoritative phase is a live mission (`Active | Cutscene | Paused`), and
/// - Host explicitly marked a finite, in-bounds waypoint objective.
///
/// Never invents or guesses objective coordinates.
pub fn guest_story_objective(
    connected: bool,
    world_settled: bool,
    local_id: u8,
    snap: &StorySnapshot,
) -> Option<Vec3> {
    if !connected || !world_settled || local_id == 0 || !snap.is_valid() || snap.is_host(local_id) {
        return None;
    }
    if !snap.story_phase().is_live_mission() {
        return None;
    }
    snap.objective().filter(|&p| is_valid_story_coord(p))
}

/// Why an F1 Host story command was declined locally before emitting `EventKind::StoryCmd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoryCmdReject {
    NotConnected,
    NotHost,
    InvalidSession,
    PhaseDisallowsAction,
    RetryAlreadyArmed,
    NoActiveObjective,
    NoActiveWaypoint,
    InvalidWaypointCoord,
}

impl StoryCmdReject {
    /// Short uppercase toast (`<= 13` ASCII chars for zero-clipping open F1 HUD headroom).
    /// Never claims a save was written or mutated.
    pub fn toast(self) -> &'static str {
        match self {
            StoryCmdReject::NotConnected => "NO LINK",
            StoryCmdReject::NotHost => "HOST ONLY",
            StoryCmdReject::InvalidSession => "NO MISSION",
            StoryCmdReject::PhaseDisallowsAction => "BAD PHASE",
            StoryCmdReject::RetryAlreadyArmed => "RETRY ON",
            StoryCmdReject::NoActiveObjective => "NO OBJ",
            StoryCmdReject::NoActiveWaypoint => "SET WP",
            StoryCmdReject::InvalidWaypointCoord => "BAD WP",
        }
    }
}

/// Short honest confirmation toast (`<= 10` ASCII chars) for an accepted Host F1 `StoryAction`.
/// Explicitly never claims the game saved to disk.
pub fn story_host_toast(action: StoryAction) -> &'static str {
    match action {
        StoryAction::ConfirmRetry => "RETRY OK",
        StoryAction::ConfirmAbandon => "ABANDONED",
        StoryAction::ConfirmComplete => "DONE OK",
        StoryAction::SetObjective => "OBJ SET",
        StoryAction::ClearObjective => "OBJ CLEAR",
    }
}

/// Outcome of validating AND attempting to enqueue a Host F1 `StoryCmd` onto `game_to_client`.
///
/// Never reports a command as sent when the SPSC queue is transiently full.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StorySubmitOutcome {
    Queued(coop_ipc::StoryCmdEvent),
    QueueFull(coop_ipc::StoryCmdEvent),
    Rejected(StoryCmdReject),
}

impl StorySubmitOutcome {
    /// Short honest toast (`<= 10` ASCII chars) reflecting actual queue delivery.
    pub fn toast(self) -> &'static str {
        match self {
            StorySubmitOutcome::Queued(cmd) => story_host_toast(cmd.action),
            StorySubmitOutcome::QueueFull(_) => "QUEUE FULL",
            StorySubmitOutcome::Rejected(reason) => reason.toast(),
        }
    }
}

/// Validates a Host F1 `StoryAction` and attempts to push it through `enqueue` (the `game_to_client`
/// SPSC ring buffer), distinguishing actual delivery from a full queue or local validation decline.
pub fn submit_story_host_action<F>(
    server_connected: bool,
    local_id: u8,
    story_snap: Option<&StorySnapshot>,
    action: StoryAction,
    host_waypoint: Option<Vec3>,
    enqueue: F,
) -> StorySubmitOutcome
where
    F: FnOnce(IpcEvent) -> bool,
{
    let ev = match evaluate_story_host_action(server_connected, local_id, story_snap, action, host_waypoint) {
        Ok(ev) => ev,
        Err(reason) => return StorySubmitOutcome::Rejected(reason),
    };
    let Some(cmd) = ev.decode_story_cmd() else {
        return StorySubmitOutcome::Rejected(StoryCmdReject::InvalidSession);
    };
    if enqueue(ev) {
        StorySubmitOutcome::Queued(cmd)
    } else {
        StorySubmitOutcome::QueueFull(cmd)
    }
}

/// Pure permission & phase check matching `qa/STORY_CONTRACT.md` §2.3 & §3.2.
///
/// Only the single connected authoritative Primary Host (`snap.is_host(local_id)`) may emit
/// `EventKind::StoryCmd`, and only in the exact phases permitted by the frozen contract.
/// For `StoryAction::SetObjective`, `host_waypoint` MUST come directly from the Host's active
/// map waypoint (`IS_WAYPOINT_ACTIVE` + `GET_WAYPOINT_COORDS`); coordinates are never invented.
pub fn evaluate_story_host_action(
    server_connected: bool,
    local_id: u8,
    story_snap: Option<&StorySnapshot>,
    action: StoryAction,
    host_waypoint: Option<Vec3>,
) -> Result<IpcEvent, StoryCmdReject> {
    if !server_connected || local_id == 0 {
        return Err(StoryCmdReject::NotConnected);
    }
    let Some(snap) = story_snap.filter(|s| s.is_valid()) else {
        return Err(StoryCmdReject::NotConnected);
    };
    if !snap.is_host(local_id) {
        return Err(StoryCmdReject::NotHost);
    }
    if snap.session_id == 0 || snap.mission_seq == 0 || snap.attempt_seq == 0 || snap.revision == 0 {
        return Err(StoryCmdReject::InvalidSession);
    }
    let phase = snap.story_phase();
    match action {
        StoryAction::ConfirmRetry => match phase {
            StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused => {
                Ok(IpcEvent::story_cmd_for(snap, StoryAction::ConfirmRetry, None))
            }
            StoryPhase::PendingOutcome => {
                if snap.retry_armed() {
                    Err(StoryCmdReject::RetryAlreadyArmed)
                } else {
                    Ok(IpcEvent::story_cmd_for(snap, StoryAction::ConfirmRetry, None))
                }
            }
            StoryPhase::Idle => Err(StoryCmdReject::PhaseDisallowsAction),
        },
        StoryAction::ConfirmAbandon => {
            if phase == StoryPhase::PendingOutcome {
                Ok(IpcEvent::story_cmd_for(snap, StoryAction::ConfirmAbandon, None))
            } else {
                Err(StoryCmdReject::PhaseDisallowsAction)
            }
        }
        StoryAction::ConfirmComplete => {
            if phase == StoryPhase::PendingOutcome {
                Ok(IpcEvent::story_cmd_for(snap, StoryAction::ConfirmComplete, None))
            } else {
                Err(StoryCmdReject::PhaseDisallowsAction)
            }
        }
        StoryAction::SetObjective => {
            if !phase.is_live_mission() {
                return Err(StoryCmdReject::PhaseDisallowsAction);
            }
            let Some(pos) = host_waypoint else {
                return Err(StoryCmdReject::NoActiveWaypoint);
            };
            if !is_valid_story_coord(pos) {
                return Err(StoryCmdReject::InvalidWaypointCoord);
            }
            Ok(IpcEvent::story_cmd_for(snap, StoryAction::SetObjective, Some(pos)))
        }
        StoryAction::ClearObjective => {
            if !matches!(
                phase,
                StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused | StoryPhase::PendingOutcome
            ) {
                return Err(StoryCmdReject::PhaseDisallowsAction);
            }
            if snap.objective_active == 0 {
                return Err(StoryCmdReject::NoActiveObjective);
            }
            Ok(IpcEvent::story_cmd_for(snap, StoryAction::ClearObjective, None))
        }
    }
}

/// Compact read-only snapshot fed into [`crate::menu::CoopMenu`] each tick so F1 story rows
/// reflect exact Host/Guest permissions, phase, and objective state without leaking IPC internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoryMenuState {
    pub connected: bool,
    pub valid: bool,
    pub is_host: bool,
    pub phase: StoryPhase,
    pub mission_seq: u32,
    pub attempt_seq: u32,
    pub retry_armed: bool,
    pub objective_active: bool,
    pub local_waypoint_active: bool,
}

impl StoryMenuState {
    pub fn from_snapshot(
        connected: bool,
        local_id: u8,
        story_snap: Option<&StorySnapshot>,
        local_waypoint_active: bool,
    ) -> Self {
        let Some(snap) = story_snap.filter(|_| connected && local_id != 0).filter(|s| s.is_valid()) else {
            return StoryMenuState {
                connected,
                local_waypoint_active,
                ..StoryMenuState::default()
            };
        };
        StoryMenuState {
            connected: true,
            valid: true,
            is_host: snap.is_host(local_id),
            phase: snap.story_phase(),
            mission_seq: snap.mission_seq,
            attempt_seq: snap.attempt_seq,
            retry_armed: snap.retry_armed(),
            objective_active: snap.objective_active != 0,
            local_waypoint_active,
        }
    }
}

// ---------------------------------------------------------------------------
// Stage 0 Opt-In Read-Only Observational Story Probe (`LARP_COOP_STORY_PROBE=1`)
// ---------------------------------------------------------------------------

/// Relocation threshold (m) logged by [`StoryProbe`] during active missions/fades/loading
/// to characterize checkpoint retry and cutscene transitions empirically.
pub const STORY_PROBE_RELOC_M: f32 = 20.0;
/// Minimum interval (ms) between mission-entity summary lines when counts fluctuate.
pub const STORY_PROBE_ENTITY_INTERVAL_MS: f64 = 2_000.0;
/// Maximum per-ped relationship/combat samples included in one [`StoryProbeWorldSummary`].
pub const MAX_STORY_PROBE_PED_SAMPLES: usize = 4;

/// Strictly read-only sample of already-queried native signals on one Host mission ped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoryProbePedSample {
    pub rel_ped_to_host_raw: Option<i32>,
    pub rel_host_to_ped_raw: Option<i32>,
    pub same_rel_group: bool,
    pub in_combat_any: bool,
    pub in_combat_with_host: Option<bool>,
    pub has_blip: bool,
    pub classified_hostile: bool,
    pub classified_friendly: bool,
}

/// Source category of a strictly read-only, native-verified blipped mission entity coordinate
/// (`GetBlipFromEntity` + `GetBlipCoords`). Never fabricated or extrapolated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MissionObjectiveKind {
    /// Blipped mission vehicle (highest priority target / getaway / convoy).
    MissionVehicle = 0,
    /// Blipped hostile mission NPC.
    MissionHostilePed = 1,
    /// Blipped friendly/contact mission NPC.
    MissionAllyPed = 2,
}

/// Verified native blipped mission entity coordinate collected on the mission owner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MissionObjectiveCandidate {
    pub kind: MissionObjectiveKind,
    pub pos: Vec3,
}

/// Validates a native blipped objective coordinate: must be finite, within playable map bounds,
/// and non-origin (`> 1 m` from `(0, 0, 0)` where uninitialized/empty engine blips report zero).
#[inline]
pub fn is_valid_verified_objective_coord(pos: Vec3) -> bool {
    is_valid_story_coord(pos) && (pos[0] * pos[0] + pos[1] * pos[1] + pos[2] * pos[2]) > 1.0
}

/// Selects the highest-priority verified mission objective coordinate without EVER fabricating
/// or extrapolating missing coordinates:
/// 1. Explicit authoritative `StorySnapshot::objective()` (when valid) ALWAYS wins.
/// 2. Otherwise selects the highest-priority valid native blipped mission entity
///    (`MissionVehicle < MissionHostilePed < MissionAllyPed`), tie-broken by proximity to `local_pos`.
/// 3. Returns `None` if no valid playable coordinate exists.
pub fn select_verified_mission_objective(
    explicit_contract_obj: Option<Vec3>,
    local_pos: Option<Vec3>,
    candidates: &[MissionObjectiveCandidate],
) -> Option<Vec3> {
    if let Some(p) = explicit_contract_obj.filter(|&p| is_valid_story_coord(p)) {
        return Some(p);
    }
    let ref_pos = local_pos.filter(|&p| is_valid_story_coord(p));
    candidates
        .iter()
        .filter(|c| is_valid_verified_objective_coord(c.pos))
        .min_by(|a, b| {
            a.kind.cmp(&b.kind).then_with(|| match ref_pos {
                Some(lp) => far(a.pos, lp).total_cmp(&far(b.pos, lp)),
                None => std::cmp::Ordering::Equal,
            })
        })
        .map(|c| c.pos)
}

/// Strictly read-only summary collected inside `WorldPop::scan_owner_world` ONLY when
/// `LARP_COOP_STORY_PROBE=1` (zero extra pool scans, zero new natives/hashes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoryProbeWorldSummary {
    pub mission_vehs: u16,
    pub blipped_mission_vehs: u16,
    pub mission_peds: u16,
    pub hostile_peds: u16,
    pub friendly_peds: u16,
    pub blipped_hostile_peds: u16,
    pub blipped_friendly_peds: u16,
    pub unknown_rel_peds: u16,
    pub ally_in_combat_other_peds: u16,
    pub verified_obj_active: bool,
    pub sample_count: u8,
    pub samples: [StoryProbePedSample; MAX_STORY_PROBE_PED_SAMPLES],
}

impl StoryProbeWorldSummary {
    pub fn push_sample(&mut self, sample: StoryProbePedSample) {
        let idx = usize::from(self.sample_count);
        if idx < MAX_STORY_PROBE_PED_SAMPLES {
            self.samples[idx] = sample;
            self.sample_count += 1;
        }
    }
}

/// Complete read-only observation snapshot fed to [`StoryProbe::step`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StoryProbeInput {
    pub mission_flag: bool,
    pub debounced_in_mission: bool,
    pub debounced_in_cutscene: bool,
    pub raw_cutscene: bool,
    pub gameplay_cam_raw: bool,
    pub cinematic_cam: bool,
    pub faded_out: bool,
    pub fading_out: bool,
    pub loading: bool,
    pub player_switching: bool,
    pub pause_or_frontend: bool,
    pub in_vehicle: bool,
    pub local_dead: bool,
    pub local_pos: Option<Vec3>,
    pub waypoint_active: bool,
    pub waypoint_pos: Vec3,
    pub world: StoryProbeWorldSummary,
    pub contract_valid: bool,
    pub contract_phase: StoryPhase,
    pub contract_mission_seq: u32,
    pub contract_attempt_seq: u32,
    pub contract_outcome: StoryOutcome,
    pub contract_objective_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProbeFlagsKey {
    mission_flag: bool,
    debounced_in_mission: bool,
    debounced_in_cutscene: bool,
    raw_cutscene: bool,
    faded_out: bool,
    fading_out: bool,
    loading: bool,
    player_switching: bool,
    local_dead: bool,
    contract_valid: bool,
    contract_phase: StoryPhase,
    contract_mission_seq: u32,
    contract_attempt_seq: u32,
    contract_outcome: StoryOutcome,
    contract_objective_active: bool,
}

impl ProbeFlagsKey {
    fn of(i: &StoryProbeInput) -> Self {
        ProbeFlagsKey {
            mission_flag: i.mission_flag,
            debounced_in_mission: i.debounced_in_mission,
            debounced_in_cutscene: i.debounced_in_cutscene,
            raw_cutscene: i.raw_cutscene,
            faded_out: i.faded_out,
            fading_out: i.fading_out,
            loading: i.loading,
            player_switching: i.player_switching,
            local_dead: i.local_dead,
            contract_valid: i.contract_valid,
            contract_phase: i.contract_phase,
            contract_mission_seq: i.contract_mission_seq,
            contract_attempt_seq: i.contract_attempt_seq,
            contract_outcome: i.contract_outcome,
            contract_objective_active: i.contract_objective_active,
        }
    }
}

/// Pure, strictly read-only Stage 0 transition observer (`LARP_COOP_STORY_PROBE=1`).
///
/// Emits compact structured `story-probe:` log lines ONLY on meaningful transitions and
/// rate-limited mission-entity summary changes. Never mutates gameplay, HUD, saves, or memory.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StoryProbe {
    prev_flags: Option<ProbeFlagsKey>,
    prev_pos: Option<Vec3>,
    prev_wp: Option<(bool, Vec3)>,
    prev_world: Option<StoryProbeWorldSummary>,
    last_world_log_ms: f64,
}

impl StoryProbe {
    pub fn reset(&mut self) {
        *self = StoryProbe::default();
    }

    /// Evaluates one tick. Always returns `None` when `enabled == false`.
    pub fn step(&mut self, enabled: bool, input: &StoryProbeInput, now_ms: f64) -> Option<String> {
        if !enabled {
            if self.prev_flags.is_some() {
                self.reset();
            }
            return None;
        }

        let key = ProbeFlagsKey::of(input);
        let state_edge = self.prev_flags != Some(key);
        let prev_mission_or_fade = self.prev_flags.is_some_and(|p| p.mission_flag || p.faded_out || p.loading);
        let cur_mission_or_fade = input.mission_flag || input.faded_out || input.loading;

        let reloc_m = match (self.prev_pos, input.local_pos) {
            (Some(a), Some(b))
                if a.iter().all(|c| c.is_finite())
                    && b.iter().all(|c| c.is_finite())
                    && (prev_mission_or_fade || cur_mission_or_fade) =>
            {
                let d = far(a, b);
                (d >= STORY_PROBE_RELOC_M).then_some(d)
            }
            _ => None,
        };

        let wp_changed = match self.prev_wp {
            None => input.waypoint_active,
            Some((was_on, prev_at)) => {
                was_on != input.waypoint_active
                    || (input.waypoint_active
                        && input.waypoint_pos.iter().all(|c| c.is_finite())
                        && prev_at.iter().all(|c| c.is_finite())
                        && far(prev_at, input.waypoint_pos) >= 5.0)
            }
        };

        let world_relevant = input.mission_flag || input.world.mission_peds > 0 || input.world.mission_vehs > 0;
        let world_changed = world_relevant
            && self.prev_world != Some(input.world)
            && (state_edge || self.prev_world.is_none() || now_ms - self.last_world_log_ms >= STORY_PROBE_ENTITY_INTERVAL_MS);

        if input.local_pos.is_some_and(|p| p.iter().all(|c| c.is_finite())) {
            self.prev_pos = input.local_pos;
        }
        self.prev_flags = Some(key);
        self.prev_wp = Some((input.waypoint_active, input.waypoint_pos));

        if !state_edge && reloc_m.is_none() && !wp_changed && !world_changed {
            return None;
        }
        if world_changed {
            self.prev_world = Some(input.world);
            self.last_world_log_ms = now_ms;
        }

        let mut reason = String::with_capacity(32);
        if state_edge {
            reason.push_str("state");
        }
        if reloc_m.is_some() {
            if !reason.is_empty() {
                reason.push('+');
            }
            reason.push_str("reloc");
        }
        if wp_changed {
            if !reason.is_empty() {
                reason.push('+');
            }
            reason.push_str("wp");
        }
        if world_changed {
            if !reason.is_empty() {
                reason.push('+');
            }
            reason.push_str("ents");
        }

        let mut line = String::with_capacity(256);
        let _ = write!(
            line,
            "story-probe[{reason}]: mf={} m={} cs={} raw_cs={} gcam={} ccam={} fade={}/{} load={} sw={} pause={} veh={} dead={}",
            u8::from(input.mission_flag),
            u8::from(input.debounced_in_mission),
            u8::from(input.debounced_in_cutscene),
            u8::from(input.raw_cutscene),
            u8::from(input.gameplay_cam_raw),
            u8::from(input.cinematic_cam),
            u8::from(input.faded_out),
            u8::from(input.fading_out),
            u8::from(input.loading),
            u8::from(input.player_switching),
            u8::from(input.pause_or_frontend),
            u8::from(input.in_vehicle),
            u8::from(input.local_dead),
        );
        if let Some(d) = reloc_m {
            let _ = write!(line, " reloc={d:.1}m");
        }
        if let Some(p) = input.local_pos.filter(|p| p.iter().all(|c| c.is_finite())) {
            let _ = write!(line, " pos=({:.1},{:.1},{:.1})", p[0], p[1], p[2]);
        }
        if input.waypoint_active && input.waypoint_pos.iter().all(|c| c.is_finite()) {
            let _ = write!(
                line,
                " wp=({:.1},{:.1},{:.1})",
                input.waypoint_pos[0], input.waypoint_pos[1], input.waypoint_pos[2]
            );
        } else if wp_changed {
            line.push_str(" wp=off");
        }
        if input.contract_valid {
            let _ = write!(
                line,
                " contract={}(m{}#{} out={} obj={})",
                input.contract_phase.name(),
                input.contract_mission_seq,
                input.contract_attempt_seq,
                input.contract_outcome.name(),
                u8::from(input.contract_objective_active),
            );
        }
        if world_relevant {
            let w = &input.world;
            let _ = write!(
                line,
                " mveh={}/b{} mped={}(H{}/b{},F{}/b{},unk={},ally_cb={})",
                w.mission_vehs,
                w.blipped_mission_vehs,
                w.mission_peds,
                w.hostile_peds,
                w.blipped_hostile_peds,
                w.friendly_peds,
                w.blipped_friendly_peds,
                w.unknown_rel_peds,
                w.ally_in_combat_other_peds,
            );
            if w.verified_obj_active {
                line.push_str(" vobj=1");
            }
            let n = usize::from(w.sample_count).min(MAX_STORY_PROBE_PED_SAMPLES);
            if n > 0 {
                line.push_str(" peds=[");
                for (idx, s) in w.samples[..n].iter().enumerate() {
                    if idx > 0 {
                        line.push(',');
                    }
                    let cls = if s.classified_hostile {
                        'H'
                    } else if s.classified_friendly {
                        'F'
                    } else {
                        'N'
                    };
                    let fmt_rel = |r: Option<i32>| match r {
                        Some(v) => v.to_string(),
                        None => "?".to_owned(),
                    };
                    let fmt_cb = |c: Option<bool>| match c {
                        Some(true) => '1',
                        Some(false) => '0',
                        None => '?',
                    };
                    let _ = write!(
                        line,
                        "{cls}(r={}/{},sg={},cb={}/{},b={})",
                        fmt_rel(s.rel_ped_to_host_raw),
                        fmt_rel(s.rel_host_to_ped_raw),
                        u8::from(s.same_rel_group),
                        u8::from(s.in_combat_any),
                        fmt_cb(s.in_combat_with_host),
                        u8::from(s.has_blip),
                    );
                }
                line.push(']');
            }
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_ipc::story_flag;

    fn gameplay() -> Signals {
        Signals { gameplay_cam: true, ..Signals::default() }
    }

    #[test]
    fn a_cutscene_is_seen_from_the_camera_the_fade_and_the_loading_screen() {
        assert!(!gameplay().cutscene_now());
        assert!(Signals { gameplay_cam: false, ..gameplay() }.cutscene_now());
        assert!(Signals { cinematic_cam: true, ..gameplay() }.cutscene_now());
        assert!(!Signals { cinematic_cam: true, in_vehicle: true, ..gameplay() }.cutscene_now(), "the vehicle's cinematic camera is the player's choice");
        assert!(Signals { faded_out: true, ..gameplay() }.cutscene_now());
        assert!(Signals { fading_out: true, ..gameplay() }.cutscene_now());
        assert!(Signals { loading: true, ..gameplay() }.cutscene_now());
        assert!(!Signals { mission_flag: true, ..gameplay() }.cutscene_now(), "a mission alone is no cutscene");
    }

    #[test]
    fn decodes_network_story_flags_independently() {
        use coop_proto::pflag;
        assert_eq!(Story::of_pose(pflag::IN_MISSION), Story { in_mission: true, in_cutscene: false });
        assert_eq!(Story::of_pose(pflag::IN_CUTSCENE), Story { in_mission: false, in_cutscene: true });
        assert_eq!(Story::of_pose(pflag::IN_VEHICLE | pflag::PAUSED), Story::default());
    }

    #[test]
    fn the_story_state_is_debounced_and_sent_as_pose_bits() {
        let mut w = StoryWatch::default();
        assert_eq!(w.step(gameplay(), 0.0), (Story::default(), false));
        let (s, changed) = w.step(Signals { mission_flag: true, ..gameplay() }, 10.0);
        assert!(s.in_mission && !s.in_cutscene && changed, "the mission flag is taken at once");
        let cut = Signals { mission_flag: true, gameplay_cam: false, ..gameplay() };
        assert!(!w.step(cut, 100.0).0.in_cutscene, "not yet");
        assert!(!w.step(cut, 100.0 + CUTSCENE_ON_MS - 1.0).0.in_cutscene);
        let (s, changed) = w.step(cut, 100.0 + CUTSCENE_ON_MS);
        assert!(s.in_cutscene && changed);
        assert_eq!(s.pose_bits(), pose::IN_MISSION | pose::IN_CUTSCENE);
        assert_eq!(Story::of_pose(s.pose_bits()), s);
        // A one-frame flicker back to the gameplay camera ends nothing.
        let back = Signals { mission_flag: true, ..gameplay() };
        assert!(w.step(back, 1000.0).0.in_cutscene);
        assert!(w.step(cut, 1010.0).0.in_cutscene);
        assert!(w.step(back, 1020.0).0.in_cutscene);
        assert!(w.step(back, 1020.0 + CUTSCENE_OFF_MS - 1.0).0.in_cutscene);
        let (s, changed) = w.step(back, 1020.0 + CUTSCENE_OFF_MS);
        assert!(!s.in_cutscene && changed);
        // A short camera blip is no cutscene at all.
        assert!(!w.step(cut, 3000.0).0.in_cutscene);
        assert!(!w.step(back, 3100.0).0.in_cutscene);
        assert!(!w.step(cut, 3200.0).0.in_cutscene, "the wait starts again");
        assert!(!w.step(cut, 3200.0 + CUTSCENE_ON_MS - 1.0).0.in_cutscene);
        w.reset();
        assert_eq!(w.story(), Story::default());
        assert_eq!(Story::default().pose_bits(), 0);
        assert!(Story { in_mission: true, in_cutscene: false }.busy() && Story { in_mission: false, in_cutscene: true }.busy());
    }

    #[test]
    fn the_role_switch_and_the_npc_parking_yield_to_the_story() {
        let free = Story::default();
        let mission = Story { in_mission: true, in_cutscene: false };
        let cutscene = Story { in_mission: true, in_cutscene: true };
        assert_eq!(role_switch_gate(true, free, false), RoleGate::Run { enabled: true });
        assert_eq!(role_switch_gate(false, free, true), RoleGate::Run { enabled: false });
        // Not switched: nothing starts in a mission or a cutscene.
        assert_eq!(role_switch_gate(true, mission, false), RoleGate::Run { enabled: false });
        assert_eq!(role_switch_gate(true, cutscene, false), RoleGate::Run { enabled: false });
        // Switched: wait through a cutscene, then give the game its protagonist back.
        assert_eq!(role_switch_gate(true, cutscene, true), RoleGate::Hold);
        assert_eq!(role_switch_gate(true, Story { in_mission: false, in_cutscene: true }, true), RoleGate::Hold);
        assert_eq!(role_switch_gate(true, mission, true), RoleGate::Restore);
        assert!(dedup_allowed(true, free));
        assert!(!dedup_allowed(true, mission) && !dedup_allowed(true, cutscene));
        assert!(!dedup_allowed(false, free));
    }

    fn host(at: Vec3, cutscene: bool) -> Option<HostView> {
        Some(HostView { at, heading: 0.0, cutscene, down: false })
    }

    fn me(at: Vec3) -> Option<MeView> {
        Some(MeView { at, own_cutscene: false, busy: false })
    }

    fn step(h: &mut CutsceneHold, now: f64, host: Option<HostView>, me: Option<MeView>, loaded: bool, occupied: bool) -> HoldAction {
        h.step(now, true, host, me, || loaded, |_| occupied, |_| Some(4.0))
    }

    #[test]
    fn a_near_guest_waits_through_the_hosts_cutscene_and_is_let_go_where_it_stands() {
        let mut h = CutsceneHold::default();
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], false), me([5.0, 0.0, 0.0]), true, false), HoldAction::Nothing);
        assert_eq!(step(&mut h, 10.0, host([0.0; 3], true), me([5.0, 0.0, 0.0]), true, false), HoldAction::Freeze);
        assert!(h.holding());
        assert_eq!(step(&mut h, 5000.0, host([0.0; 3], true), me([5.0, 0.0, 0.0]), true, false), HoldAction::Nothing);
        // Over, and within 20 m: let go where they are.
        assert_eq!(step(&mut h, 6000.0, host([10.0, 0.0, 0.0], false), me([5.0, 0.0, 0.0]), true, false), HoldAction::Release { to: None, ground: None });
        assert!(!h.holding());
    }

    #[test]
    fn nobody_is_held_far_away_in_a_vehicle_in_their_own_cutscene_or_for_a_downed_host() {
        let mut h = CutsceneHold::default();
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), me([HOLD_RANGE_M + 1.0, 0.0, 0.0]), true, false), HoldAction::Nothing);
        let busy = Some(MeView { at: [1.0; 3], own_cutscene: false, busy: true });
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), busy, true, false), HoldAction::Nothing);
        let own = Some(MeView { at: [1.0; 3], own_cutscene: true, busy: false });
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), own, true, false), HoldAction::Nothing);
        let down = Some(HostView { at: [0.0; 3], heading: 0.0, cutscene: true, down: true });
        assert_eq!(step(&mut h, 0.0, down, me([1.0; 3]), true, false), HoldAction::Nothing);
        assert_eq!(h.step(0.0, false, host([0.0; 3], true), me([1.0; 3]), || true, |_| false, |_| None), HoldAction::Nothing, "not enabled");
        assert_eq!(step(&mut h, 0.0, None, me([1.0; 3]), true, false), HoldAction::Nothing);
    }

    #[test]
    fn a_far_guest_is_brought_behind_the_host_once_the_world_there_loaded() {
        let mut h = CutsceneHold::default();
        assert_eq!(step(&mut h, 0.0, host([0.0; 3], true), me([100.0, 0.0, 0.0]), true, false), HoldAction::Freeze);
        // The host moved during the cutscene; the guest is now 100 m off.
        let act = step(&mut h, 1000.0, host([0.0, 50.0, 10.0], false), me([100.0, 0.0, 0.0]), true, false);
        let HoldAction::Warp { to, heading } = act else { panic!("{act:?}") };
        assert!((to[0]).abs() < 1e-4 && (to[1] - 47.5).abs() < 1e-4 && to[2] == 11.0 && heading == 0.0, "{to:?}");
        // Waiting for the world there.
        assert_eq!(step(&mut h, 1100.0, host([0.0, 50.0, 10.0], false), me(to), false, false), HoldAction::Collision { at: to });
        assert!(h.holding());
        // Loaded, but someone stands there: the next spot.
        let act = step(&mut h, 1200.0, host([0.0, 50.0, 10.0], false), me(to), true, true);
        let HoldAction::Warp { to: next, .. } = act else { panic!("{act:?}") };
        assert_eq!(next, beside::beside_spot([0.0, 50.0, 10.0], 0.0, 0));
        // Free: put on the ground there and let go.
        assert_eq!(step(&mut h, 1300.0, host([0.0, 50.0, 10.0], false), me(next), true, false), HoldAction::Release { to: Some(next), ground: Some(4.0) });
        assert!(!h.holding());
    }

    #[test]
    fn a_world_that_never_loads_or_a_session_that_ends_lets_go() {
        let mut h = CutsceneHold::default();
        step(&mut h, 0.0, host([0.0; 3], true), me([100.0, 0.0, 0.0]), true, false);
        let HoldAction::Warp { to, .. } = step(&mut h, 1000.0, host([0.0; 3], false), me([100.0, 0.0, 0.0]), true, false) else { panic!() };
        assert_eq!(step(&mut h, 1000.0 + COLLISION_WAIT_MS, host([0.0; 3], false), me(to), false, false), HoldAction::Collision { at: to });
        assert_eq!(step(&mut h, 1001.0 + COLLISION_WAIT_MS, host([0.0; 3], false), me(to), false, false), HoldAction::Release { to: Some(to), ground: None });
        // Held, then the session goes: let go at once.
        let mut h = CutsceneHold::default();
        step(&mut h, 0.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        assert_eq!(h.step(10.0, false, host([0.0; 3], true), me([1.0; 3]), || true, |_| false, |_| None), HoldAction::Release { to: None, ground: None });
        // Held, then the host is gone from the session.
        step(&mut h, 20.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        assert_eq!(step(&mut h, 30.0, None, me([1.0; 3]), true, false), HoldAction::Release { to: None, ground: None });
        // Held, then the guest's own cutscene starts: the title holds them now.
        step(&mut h, 40.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        let own = Some(MeView { at: [1.0; 3], own_cutscene: true, busy: false });
        assert_eq!(step(&mut h, 50.0, host([0.0; 3], true), own, true, false), HoldAction::Release { to: None, ground: None });
        // Never longer than the cap.
        step(&mut h, 100.0, host([0.0; 3], true), me([1.0; 3]), true, false);
        assert_eq!(step(&mut h, 101.0 + HOLD_AT_MOST_MS, host([0.0; 3], true), me([1.0; 3]), true, false), HoldAction::Release { to: None, ground: None });
        // A second cutscene while being brought back: held again where they are.
        let mut h = CutsceneHold::default();
        step(&mut h, 0.0, host([0.0; 3], true), me([100.0, 0.0, 0.0]), true, false);
        step(&mut h, 10.0, host([0.0; 3], false), me([100.0, 0.0, 0.0]), true, false);
        assert_eq!(step(&mut h, 20.0, host([0.0; 3], true), me([0.0, -2.5, 1.0]), false, false), HoldAction::Nothing);
        assert!(matches!(h.state(), Hold::Held { .. }));
        assert!(h.reset());
        assert!(!h.reset());
    }

    #[test]
    fn stand_in_mutations_blocked_outside_gameplay_and_during_replay() {
        assert!(allows_stand_in_mutations(true, false, false, false, false, false));
        assert!(allows_stand_in_mutations(false, true, false, false, false, false));
        assert!(allows_stand_in_mutations(false, false, true, false, false, false));
        // Replay or cutscene (no gameplay cam, no bot cam, no pause menu): blocked.
        assert!(!allows_stand_in_mutations(false, false, false, false, false, false));
        // Loading, fade, or player switch: blocked even if cam reports true.
        assert!(!allows_stand_in_mutations(true, false, false, true, false, false));
        assert!(!allows_stand_in_mutations(true, false, false, false, true, false));
        assert!(!allows_stand_in_mutations(true, false, false, false, false, true));
    }

    fn remote_slot(id: u8, role: Protagonist, pos: Vec3, flags: u16) -> RemotePlayerSlot {
        RemotePlayerSlot {
            active: 1,
            player_id: id,
            role: role as u8,
            age_ms: 40,
            pos,
            heading: 0.0,
            flags,
            ..RemotePlayerSlot::default()
        }
    }

    fn local_ready(id: u8, role: Protagonist, pos: Vec3) -> LocalRegroupState {
        LocalRegroupState {
            local_id: id,
            assigned_role: role as u8,
            world_settled: true,
            server_connected: true,
            pos: Some(pos),
            ..LocalRegroupState::default()
        }
    }

    #[test]
    fn guest_story_guide_tracks_host_mission_and_cutscene_without_inferring_completion() {
        let mut guide = GuestStoryGuide::default();
        let guest_pos = Some([0.0, 0.0, 10.0]);
        let free = Story::default();

        // 1. Host enters mission nearby -> HostInMission (far = false).
        let near_host = [remote_slot(1, Protagonist::Primary, [15.0, 0.0, 10.0], pflag::IN_MISSION)];
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &near_host, 1_000.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(15), far: false })
        );

        // 2. Host starts mission cutscene -> advisory HostInCutscene (never freezes/warps).
        let cut_host = [remote_slot(1, Protagonist::Primary, [15.0, 0.0, 10.0], pflag::IN_MISSION | pflag::IN_CUTSCENE)];
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &cut_host, 2_000.0),
            Some(GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true })
        );

        // 3. Cutscene ends and host is now 120 m away -> neutral F1 regroup hint for POST_CUTSCENE_HINT_MS.
        let far_host = [remote_slot(1, Protagonist::Primary, [120.0, 0.0, 10.0], pflag::IN_MISSION)];
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &far_host, 5_000.0),
            Some(GuestStoryPhase::CutsceneEndedRegroup { host_id: 1, in_mission: true, dist_m: Some(120) })
        );
        // Voluntary F1 regroup clears the post-cutscene hint immediately.
        guide.on_voluntary_regroup();
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &far_host, 5_100.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(120), far: true })
        );

        // 4. Falling IN_MISSION flag NEVER infers mission completion or victory: clears cleanly to None.
        let free_host = [remote_slot(1, Protagonist::Primary, [120.0, 0.0, 10.0], 0)];
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &free_host, 6_000.0),
            None
        );

        // 5. Host cutscene ends at the same time IN_MISSION drops: neutral cutscene-ended regroup hint only, then None.
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &cut_host, 10_000.0),
            Some(GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true })
        );
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &free_host, 11_000.0),
            Some(GuestStoryPhase::CutsceneEndedRegroup { host_id: 1, in_mission: false, dist_m: Some(120) })
        );
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &free_host, 11_000.0 + POST_CUTSCENE_HINT_MS),
            None
        );

        // 6. Dead/downed host with IN_CUTSCENE (death screen) is NEVER treated as a story cutscene.
        let mut dead_host = remote_slot(1, Protagonist::Primary, [120.0, 0.0, 10.0], pflag::IN_MISSION | pflag::IN_CUTSCENE | pflag::DEAD);
        dead_host.revive = 1;
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[dead_host], 30_000.0),
            None
        );
        // When host recovers without having had a live cutscene, no spurious post-cutscene hint appears.
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &free_host, 31_000.0),
            None
        );

        // 7. Paused host in mission shows paused guidance; stale host clears; local host ignores guest cutscene.
        let paused_host = [remote_slot(1, Protagonist::Primary, [120.0, 0.0, 10.0], pflag::IN_MISSION | pflag::PAUSED)];
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &paused_host, 32_000.0),
            Some(GuestStoryPhase::HostMissionPaused { host_id: 1 })
        );
        let mut stale_host = cut_host[0];
        stale_host.age_ms = HOST_FRESH_MS + 1;
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[stale_host], 33_000.0),
            None
        );
        // Local Primary host is not a guest to a non-mission Secondary cutscene.
        let guest_cut = [remote_slot(2, Protagonist::Secondary, [50.0, 0.0, 10.0], pflag::IN_CUTSCENE)];
        assert_eq!(
            guide.step(true, true, 1, Protagonist::Primary as u8, free, guest_pos, 0, &guest_cut, 34_000.0),
            None
        );
        // Local in own mission suppresses guest guidance.
        assert_eq!(
            guide.step(true, true, 2, Protagonist::Secondary as u8, Story { in_mission: true, in_cutscene: false }, guest_pos, 0, &cut_host, 35_000.0),
            None
        );
        // Switching active host resets previous cutscene latch cleanly.
        assert_eq!(
            guide.step(true, true, 3, Protagonist::Secondary as u8, free, guest_pos, 0, &cut_host, 40_000.0),
            Some(GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true })
        );
        let new_host = [remote_slot(2, Protagonist::Secondary, [200.0, 0.0, 10.0], 0)];
        assert_eq!(
            guide.step(true, true, 3, Protagonist::Secondary as u8, free, guest_pos, 0, &new_host, 41_000.0),
            None
        );
    }

    #[test]
    fn voluntary_f1_regroup_requires_current_healthy_host_and_safe_local_state() {
        let local = local_ready(2, Protagonist::Secondary, [0.0, 0.0, 10.0]);
        let host = remote_slot(1, Protagonist::Primary, [150.0, 20.0, 12.0], pflag::IN_MISSION);
        let other_guest = remote_slot(3, Protagonist::Secondary, [60.0, 0.0, 10.0], 0);

        // 1. Local safety gates.
        assert_eq!(
            evaluate_voluntary_regroup(&LocalRegroupState { server_connected: false, ..local }, None, &[host], f64::MIN, 1_000.0),
            Err(RegroupBlockReason::NotConnected)
        );
        assert_eq!(
            evaluate_voluntary_regroup(&LocalRegroupState { dead_or_down: true, ..local }, None, &[host], f64::MIN, 1_000.0),
            Err(RegroupBlockReason::LocalDowned)
        );
        assert_eq!(
            evaluate_voluntary_regroup(&LocalRegroupState { in_cutscene: true, ..local }, None, &[host], f64::MIN, 1_000.0),
            Err(RegroupBlockReason::LocalBusy)
        );
        assert_eq!(
            evaluate_voluntary_regroup(&local, None, &[host], 500.0, 1_000.0),
            Err(RegroupBlockReason::Cooldown)
        );

        // 2. Guest targets current host (#1) even when guest #3 appears first in slice.
        let plan = evaluate_voluntary_regroup(
            &LocalRegroupState { in_vehicle_driver: true, ..local },
            None,
            &[other_guest, host],
            f64::MIN,
            5_000.0,
        )
        .expect("healthy host regroup allowed");
        assert_eq!(plan.player_id, 1);
        assert!(plan.is_host);
        // Host is in a story mission on foot: never drop guest's driven vehicle onto host's mission scene.
        assert!(!plan.bring_local_vehicle);
        assert_eq!(plan.dest_spot, beside::candidate_spots(host.pos, host.heading, BEHIND_M)[0]);

        // 3. Free-roam host on foot + guest driving brings vehicle 5 m beside host.
        let free_host = remote_slot(1, Protagonist::Primary, [150.0, 20.0, 12.0], 0);
        let veh_plan = evaluate_voluntary_regroup(
            &LocalRegroupState { in_vehicle_driver: true, ..local },
            None,
            &[free_host],
            f64::MIN,
            5_000.0,
        )
        .unwrap();
        assert!(veh_plan.bring_local_vehicle);
        assert_eq!(veh_plan.dest_spot, beside::beside_spot(free_host.pos, free_host.heading, 0));

        // 4. Unhealthy host states are declined cleanly (never redirected to guest #3).
        let cut_host = remote_slot(1, Protagonist::Primary, [150.0, 20.0, 12.0], pflag::IN_MISSION | pflag::IN_CUTSCENE);
        assert_eq!(
            evaluate_voluntary_regroup(&local, None, &[other_guest, cut_host], f64::MIN, 5_000.0),
            Err(RegroupBlockReason::HostInCutscene)
        );
        let paused_host = remote_slot(1, Protagonist::Primary, [150.0, 20.0, 12.0], pflag::PAUSED);
        assert_eq!(
            evaluate_voluntary_regroup(&local, None, &[other_guest, paused_host], f64::MIN, 5_000.0),
            Err(RegroupBlockReason::HostPaused)
        );
        let downed_host = RemotePlayerSlot { revive: 1, ..free_host };
        assert_eq!(
            evaluate_voluntary_regroup(&local, None, &[other_guest, downed_host], f64::MIN, 5_000.0),
            Err(RegroupBlockReason::HostDeadOrDown)
        );
        let stale_host = RemotePlayerSlot { age_ms: HOST_FRESH_MS + 50, ..free_host };
        assert_eq!(
            evaluate_voluntary_regroup(&local, None, &[stale_host], f64::MIN, 5_000.0),
            Err(RegroupBlockReason::HostStale)
        );
        let offmap_host = remote_slot(1, Protagonist::Primary, [4000.0, 4000.0, 20.0], 0);
        assert_eq!(
            evaluate_voluntary_regroup(&local, None, &[offmap_host], f64::MIN, 5_000.0),
            Err(RegroupBlockReason::HostInvalidPos)
        );

        // 5. Already near host on same floor declines; different floor or host in vehicle allows regroup.
        let near_local = local_ready(2, Protagonist::Secondary, [145.0, 20.0, 12.0]);
        assert_eq!(
            evaluate_voluntary_regroup(&near_local, None, &[free_host], f64::MIN, 5_000.0),
            Err(RegroupBlockReason::AlreadyNearHost)
        );
        let other_floor = local_ready(2, Protagonist::Secondary, [148.0, 20.0, 16.0]);
        assert!(evaluate_voluntary_regroup(&other_floor, None, &[free_host], f64::MIN, 5_000.0).is_ok());

        let mut car_host = free_host;
        car_host.flags |= pflag::IN_VEHICLE;
        car_host.vehicle_net_id = 42;
        assert!(evaluate_voluntary_regroup(&near_local, None, &[car_host], f64::MIN, 5_000.0).is_ok());
        assert_eq!(
            evaluate_voluntary_regroup(
                &LocalRegroupState { local_vehicle_net_id: 42, ..near_local },
                None,
                &[car_host],
                f64::MIN,
                5_000.0,
            ),
            Err(RegroupBlockReason::AlreadySameVehicle)
        );

        // 6. Spot clearance avoids a vehicle parked directly behind the host.
        let behind = beside::candidate_spots(free_host.pos, free_host.heading, BEHIND_M)[0];
        let clear = pick_clear_regroup_spot(free_host.pos, free_host.heading, false, &[behind]);
        assert_ne!(clear, behind);
        assert_eq!(clear, beside::beside_spot(free_host.pos, free_host.heading, 0));

        // 7. RegroupMenuHint matches host health and toast strings stay compact (<= 36 ASCII chars).
        assert_eq!(
            regroup_menu_hint(true, 2, Protagonist::Secondary as u8, false, Some([0.0, 0.0, 10.0]), 0, &[free_host]),
            RegroupMenuHint::HostReady { dist_m: Some(151) }
        );
        assert_eq!(
            regroup_menu_hint(true, 2, Protagonist::Secondary as u8, false, Some([0.0, 0.0, 10.0]), 0, &[cut_host]),
            RegroupMenuHint::HostWaiting("CUTSCENE")
        );
        assert_eq!(
            regroup_menu_hint(true, 2, Protagonist::Secondary as u8, false, Some([145.0, 20.0, 12.0]), 0, &[free_host]),
            RegroupMenuHint::AlreadyWithHost
        );
        assert_eq!(
            regroup_menu_hint(true, 1, Protagonist::Primary as u8, false, Some([0.0, 0.0, 10.0]), 0, &[other_guest]),
            RegroupMenuHint::Teammate
        );
        for r in [
            RegroupBlockReason::NotConnected,
            RegroupBlockReason::LocalDowned,
            RegroupBlockReason::LocalBusy,
            RegroupBlockReason::Cooldown,
            RegroupBlockReason::NoHost { is_guest: true },
            RegroupBlockReason::NoHost { is_guest: false },
            RegroupBlockReason::HostStale,
            RegroupBlockReason::HostInvalidPos,
            RegroupBlockReason::HostDeadOrDown,
            RegroupBlockReason::HostInCutscene,
            RegroupBlockReason::HostPaused,
            RegroupBlockReason::AlreadySameVehicle,
            RegroupBlockReason::AlreadyNearHost,
        ] {
            let t = r.toast();
            assert!(!t.is_empty() && t.len() <= 36 && t.is_ascii(), "bad toast {t:?}");
        }
    }

    fn ready_safety(local_id: u8, role: Protagonist) -> RegroupSafety {
        RegroupSafety {
            world_settled: true,
            server_connected: true,
            local_id,
            assigned_role: role as u8,
            ..RegroupSafety::default()
        }
    }

    fn host_in_car(id: u8, role: Protagonist, nid: u32, extra_flags: u16) -> RemotePlayerSlot {
        let mut s = remote_slot(id, role, [800.0, 120.0, 14.0], pflag::IN_VEHICLE | extra_flags);
        s.vehicle_net_id = nid;
        s.seat = coop_proto::DRIVER_SEAT;
        s
    }

    #[test]
    fn deferred_regroup_seat_aborts_mid_regroup_on_cutscene_loading_revival_host_change_and_disconnect() {
        let base_safety = ready_safety(2, Protagonist::Secondary);
        let host = host_in_car(1, Protagonist::Primary, 42, 0);

        // 1. Happy cross-map regroup: waits while waypoint ground streams, then seats once landed.
        let mut ds = DeferredRegroupSeat::default();
        ds.arm(1, true, 42, false, 1_000.0);
        assert!(ds.is_armed());
        assert_eq!(ds.step(&base_safety, &[host], true, 1_200.0), DeferredSeatStep::Waiting);
        assert_eq!(
            ds.step(&base_safety, &[host], false, 1_400.0),
            DeferredSeatStep::TrySeat { target_player_id: 1, is_host: true, vehicle_net_id: 42 }
        );
        ds.mark_seated();
        assert!(!ds.is_armed());
        assert_eq!(ds.step(&base_safety, &[host], false, 1_500.0), DeferredSeatStep::Idle);

        // 2. Local cutscene (even frame-0 before 400 ms debounce) or fade aborts BOTH streaming warp and deferred seat.
        for cutscene_safety in [
            RegroupSafety { local_cutscene: true, ..base_safety },
            RegroupSafety { faded: true, ..base_safety },
        ] {
            assert!(!cutscene_safety.allows_waypoint_tp());
            assert!(cutscene_safety.must_cancel_waypoint_tp(true, false));
            ds.arm(1, true, 42, false, 2_000.0);
            // Must abort IMMEDIATELY even while waypoint ground is still streaming.
            assert_eq!(
                ds.step(&cutscene_safety, &[host], true, 2_050.0),
                DeferredSeatStep::Aborted(RegroupAbortReason::LocalCutscene)
            );
            // Once cutscene ends, stale deferred seating must NOT resurrect.
            assert_eq!(ds.step(&base_safety, &[host], false, 2_500.0), DeferredSeatStep::Idle);
        }

        // 3. Loading screen or unsettled world mid-regroup cancels waypoint warp and aborts deferred seat.
        for load_safety in [
            RegroupSafety { loading: true, ..base_safety },
            RegroupSafety { world_settled: false, ..base_safety },
        ] {
            assert!(load_safety.must_cancel_waypoint_tp(true, false));
            ds.arm(1, true, 42, false, 3_000.0);
            assert_eq!(
                ds.step(&load_safety, &[host], true, 3_050.0),
                DeferredSeatStep::Aborted(RegroupAbortReason::Loading)
            );
        }

        // 4. Revival mid-regroup (local Downed/Reviving, reviving a teammate, team-wipe rejoin, or ped swap).
        for rev_safety in [
            RegroupSafety { local_dead_or_down: true, ..base_safety },
            RegroupSafety { revival_active: true, ..base_safety },
        ] {
            assert!(!rev_safety.allows_waypoint_tp());
            assert!(rev_safety.must_cancel_waypoint_tp(true, false));
            ds.arm(1, true, 42, false, 4_000.0);
            assert_eq!(
                ds.step(&rev_safety, &[host], false, 4_100.0),
                DeferredSeatStep::Aborted(RegroupAbortReason::Revival)
            );
        }
        let ped_swap = RegroupSafety { ped_changed: true, ..base_safety };
        assert!(ped_swap.must_cancel_waypoint_tp(true, false));
        ds.arm(1, true, 42, false, 4_200.0);
        assert_eq!(
            ds.step(&ped_swap, &[host], false, 4_250.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::PedChanged)
        );
        // Voluntary F1 regroup also declines starting while reviving an ally.
        let local_reviving = LocalRegroupState {
            reviving: true,
            ..local_ready(2, Protagonist::Secondary, [0.0, 0.0, 10.0])
        };
        assert_eq!(
            evaluate_voluntary_regroup(&local_reviving, None, &[host], f64::MIN, 4_500.0),
            Err(RegroupBlockReason::LocalBusy)
        );

        // 5. Host change mid-regroup:
        // (a) Player #3 starts a story mission while ex-host #1 is STILL healthy in vehicle #42 -> abort!
        let new_mission_host = remote_slot(3, Protagonist::Secondary, [1200.0, 0.0, 15.0], pflag::IN_MISSION);
        ds.arm(1, true, 42, false, 5_000.0);
        assert_eq!(
            ds.step(&base_safety, &[host, new_mission_host], true, 5_100.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::HostChanged)
        );
        // (b) Local role flips to Primary (local becomes host) while #1 is demoted to Secondary -> abort!
        let demoted = host_in_car(1, Protagonist::Secondary, 42, 0);
        let local_now_primary = RegroupSafety { assigned_role: Protagonist::Primary as u8, ..base_safety };
        ds.arm(1, true, 42, false, 5_200.0);
        assert_eq!(
            ds.step(&local_now_primary, &[demoted], false, 5_250.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::HostChanged)
        );
        // (c) Local starts a story mission mid-regroup -> cancels both regroup warp and deferred seat.
        let local_started_mission = RegroupSafety { local_in_mission: true, ..base_safety };
        assert!(local_started_mission.must_cancel_waypoint_tp(true, false));
        assert!(!local_started_mission.must_cancel_waypoint_tp(true, true));
        ds.arm(1, true, 42, false, 5_300.0);
        assert_eq!(
            ds.step(&local_started_mission, &[host], true, 5_350.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::LocalMission)
        );
        // (d) Host voluntarily TPing to teammate (`is_host = false`) keeps `is_host = false` for toast accuracy.
        let host_safety = ready_safety(1, Protagonist::Primary);
        let mate_in_car = host_in_car(2, Protagonist::Secondary, 77, 0);
        ds.arm(2, false, 77, false, 5_400.0);
        assert_eq!(
            ds.step(&host_safety, &[mate_in_car], false, 5_500.0),
            DeferredSeatStep::TrySeat { target_player_id: 2, is_host: false, vehicle_net_id: 77 }
        );
        ds.clear();

        // 6. Disconnect mid-regroup: deferred seat aborts IMMEDIATELY even while ground is streaming
        //    and does NOT resurrect on reconnect, while ground landing itself stays allowed to settle safely.
        let disconnected = RegroupSafety { server_connected: false, ..base_safety };
        assert!(!disconnected.must_cancel_waypoint_tp(true, false), "already-warped ped still settles onto ground");
        ds.arm(1, true, 42, false, 6_000.0);
        assert_eq!(
            ds.step(&disconnected, &[], true, 6_050.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::Disconnected)
        );
        assert_eq!(ds.step(&base_safety, &[host], false, 6_200.0), DeferredSeatStep::Idle);

        // 7. Discrete leave / despawn events, target vehicle exit/cutscene, local boarding, mute, and expiry.
        ds.arm(1, true, 42, false, 7_000.0);
        assert!(!ds.on_player_left(3));
        assert!(ds.on_player_left(1));
        assert!(!ds.is_armed());

        ds.arm(1, true, 42, false, 7_100.0);
        assert!(!ds.on_vehicle_despawn(99));
        assert!(ds.on_vehicle_despawn(42));
        assert!(!ds.is_armed());

        let host_on_foot = remote_slot(1, Protagonist::Primary, [800.0, 120.0, 14.0], 0);
        ds.arm(1, true, 42, false, 7_200.0);
        assert_eq!(
            ds.step(&base_safety, &[host_on_foot], false, 7_250.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::TargetLeftVehicle)
        );

        let host_cutscene_car = host_in_car(1, Protagonist::Primary, 42, pflag::IN_CUTSCENE);
        ds.arm(1, true, 42, false, 7_300.0);
        assert_eq!(
            ds.step(&base_safety, &[host_cutscene_car], false, 7_350.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::TargetUnavailable)
        );

        ds.arm(1, true, 42, false, 7_400.0);
        assert_eq!(
            ds.step(&RegroupSafety { local_in_vehicle: true, ..base_safety }, &[host], false, 7_450.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::AlreadyInVehicle)
        );

        ds.arm(1, true, 42, false, 7_500.0);
        assert_eq!(
            ds.step(&RegroupSafety { muted: true, ..base_safety }, &[host], false, 7_550.0),
            DeferredSeatStep::Aborted(RegroupAbortReason::Muted)
        );

        ds.arm(1, true, 42, false, 8_000.0);
        assert_eq!(
            ds.step(&base_safety, &[host], false, 8_000.0 + DEFERRED_SEAT_WINDOW_MS),
            DeferredSeatStep::Aborted(RegroupAbortReason::Expired)
        );
    }

    #[test]
    fn pick_free_passenger_seat_skips_locally_occupied_and_remotely_claimed_seats() {
        let mut claimed_p0 = host_in_car(3, Protagonist::Secondary, 42, 0);
        claimed_p0.seat = 0;
        let mut stale_p1 = host_in_car(4, Protagonist::Secondary, 42, 0);
        stale_p1.seat = 1;
        stale_p1.age_ms = HOST_FRESH_MS + 10;
        let mut other_car_p1 = host_in_car(5, Protagonist::Secondary, 99, 0);
        other_car_p1.seat = 1;

        // Seat 0 is claimed by fresh remote #3 (even before its stand-in seats locally); seat 1 is free.
        assert_eq!(
            pick_free_passenger_seat(3, 42, &[claimed_p0, stale_p1, other_car_p1], |_| false),
            Some(1)
        );
        // Seat 0 remotely claimed + seat 1 locally occupied -> picks seat 2.
        assert_eq!(
            pick_free_passenger_seat(3, 42, &[claimed_p0], |s| s == 1),
            Some(2)
        );
        // 2-seater (`max_passengers = 1`) with seat 0 remotely claimed -> no free seat.
        assert_eq!(pick_free_passenger_seat(1, 42, &[claimed_p0], |_| false), None);
    }

    #[test]
    fn mission_ped_classification_protects_blipped_allies_fighting_others_and_fails_closed() {
        // Strict decoding rejects 255 (NO_RELATIONSHIP), negative values, out-of-range, and None.
        assert_eq!(PedRelation::from_raw(Some(0)), PedRelation::Friendly);
        assert_eq!(PedRelation::from_raw(Some(1)), PedRelation::Friendly);
        assert_eq!(PedRelation::from_raw(Some(2)), PedRelation::Friendly);
        assert_eq!(PedRelation::from_raw(Some(3)), PedRelation::Neutral);
        assert_eq!(PedRelation::from_raw(Some(4)), PedRelation::Hostile);
        assert_eq!(PedRelation::from_raw(Some(5)), PedRelation::Hostile);
        assert_eq!(PedRelation::from_raw(Some(255)), PedRelation::Unknown);
        assert_eq!(PedRelation::from_raw(Some(-1)), PedRelation::Unknown);
        assert_eq!(PedRelation::from_raw(Some(6)), PedRelation::Unknown);
        assert_eq!(PedRelation::from_raw(None), PedRelation::Unknown);

        // 1. Confirmed bug repro: friendly blipped story companion (idle) MUST be mission_friendly, never MissionHostile.
        let friendly_blipped = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Friendly,
            rel_host_to_ped: PedRelation::Friendly,
            same_rel_group: false,
            in_combat_any: false,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(friendly_blipped.kind, PopPedKind::Ambient);
        assert_eq!(friendly_blipped.prio, 3);
        assert!(friendly_blipped.mission_friendly);
        assert!(!friendly_blipped.publish_combat_flag);

        // 2. Friendly blipped story ally actively shooting at mission enemies (`in_combat_any = true`,
        //    `in_combat_with_host = Some(false)`) MUST stay protected and NEVER publish COMBAT toward Guest.
        let ally_fighting_enemy = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Friendly,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(ally_fighting_enemy.kind, PopPedKind::Ambient);
        assert!(ally_fighting_enemy.mission_friendly);
        assert!(!ally_fighting_enemy.publish_combat_flag);

        // 3. Reverse relationship direction (one-way PLAYER -> ALLY Friendly, ALLY -> PLAYER Neutral)
        //    and same-group ally fighting enemies both stay protected.
        let one_way_host_likes_ally = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Friendly,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(one_way_host_likes_ally.kind, PopPedKind::Ambient);
        assert!(one_way_host_likes_ally.mission_friendly);
        assert!(!one_way_host_likes_ally.publish_combat_flag);

        let same_group_ally = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: true,
            in_combat_any: true,
            in_combat_with_host: Some(false),
            has_blip: false,
        });
        assert_eq!(same_group_ally.kind, PopPedKind::Ambient);
        assert!(same_group_ally.mission_friendly);
        assert!(!same_group_ally.publish_combat_flag);

        // 4. Genuine mission hostile via either relationship direction (ped->host or host->ped when ped not friendly).
        let enemy_ped_hates = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Hostile,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: Some(true),
            has_blip: true,
        });
        assert_eq!(enemy_ped_hates.kind, PopPedKind::MissionHostile);
        assert_eq!(enemy_ped_hates.prio, 0);
        assert!(!enemy_ped_hates.mission_friendly);
        assert!(enemy_ped_hates.publish_combat_flag);

        let enemy_host_hates = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Hostile,
            same_rel_group: false,
            in_combat_any: false,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(enemy_host_hates.kind, PopPedKind::MissionHostile);
        assert!(!enemy_host_hates.mission_friendly);

        // 5. Neutral ped fighting a THIRD party (`in_combat_any = true`, `in_combat_with_host = Some(false)`)
        //    is NOT MissionHostile; neutral ped attacking HOST (`in_combat_with_host = Some(true)`) IS MissionHostile.
        let neutral_fighting_other = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: Some(false),
            has_blip: false,
        });
        assert_eq!(neutral_fighting_other.kind, PopPedKind::Ambient);
        assert!(!neutral_fighting_other.publish_combat_flag);

        let neutral_attacking_host = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: Some(true),
            has_blip: true,
        });
        assert_eq!(neutral_attacking_host.kind, PopPedKind::MissionHostile);
        assert!(!neutral_attacking_host.mission_friendly);
        assert!(neutral_attacking_host.publish_combat_flag);

        // 6. Fail-closed checks: Unknown relation (None / 255), neutral blipped VIP/contact,
        //    and unverified combat target (`in_combat_any = true, in_combat_with_host = None`) MUST protect.
        let unknown_rel_blipped = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Unknown,
            rel_host_to_ped: PedRelation::Unknown,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(unknown_rel_blipped.kind, PopPedKind::Ambient);
        assert!(unknown_rel_blipped.mission_friendly);
        assert!(!unknown_rel_blipped.publish_combat_flag);

        let neutral_blipped_vip = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: false,
            in_combat_any: false,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(neutral_blipped_vip.kind, PopPedKind::Ambient);
        assert!(neutral_blipped_vip.mission_friendly);
        assert!(!neutral_blipped_vip.publish_combat_flag);

        let unverified_combat_target = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Neutral,
            rel_host_to_ped: PedRelation::Neutral,
            same_rel_group: false,
            in_combat_any: true,
            in_combat_with_host: None,
            has_blip: false,
        });
        assert_eq!(unverified_combat_target.kind, PopPedKind::Ambient);
        assert!(unverified_combat_target.mission_friendly);
        assert!(!unverified_combat_target.publish_combat_flag);

        // 7. Asymmetric contradiction: ped hates host wins -> hostile; ped likes host + host dislikes ped
        //    while not attacking host -> fail-closed friendly.
        let ped_hates_overrides = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Hostile,
            rel_host_to_ped: PedRelation::Friendly,
            same_rel_group: false,
            in_combat_any: false,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(ped_hates_overrides.kind, PopPedKind::MissionHostile);
        assert!(!ped_hates_overrides.mission_friendly);

        let ped_likes_fail_closed = classify_mission_ped(MissionPedSignals {
            rel_ped_to_host: PedRelation::Friendly,
            rel_host_to_ped: PedRelation::Hostile,
            same_rel_group: false,
            in_combat_any: false,
            in_combat_with_host: Some(false),
            has_blip: true,
        });
        assert_eq!(ped_likes_fail_closed.kind, PopPedKind::Ambient);
        assert!(ped_likes_fail_closed.mission_friendly);

        // 8. Mirror-side guard: MISSION_FRIENDLY is NEVER aggressive toward the Guest.
        assert!(!mirror_ped_is_aggressive(
            PopPedKind::MissionHostile as u8,
            pop_pflag::MISSION_FRIENDLY | pop_pflag::COMBAT,
            true,
            true,
            5,
        ));
        assert!(mirror_ped_is_aggressive(PopPedKind::MissionHostile as u8, 0, true, false, 0));
        assert!(!mirror_ped_is_aggressive(PopPedKind::Police as u8, 0, true, true, 0));
        assert!(mirror_ped_is_aggressive(PopPedKind::Police as u8, 0, true, true, 2));
    }

    #[allow(clippy::too_many_arguments)]
    fn story_snap(
        host_id: u8,
        phase: StoryPhase,
        session_id: u32,
        mission_seq: u32,
        attempt_seq: u32,
        flags: u8,
        objective: Option<Vec3>,
        last_outcome: StoryOutcome,
        last_outcome_mission_seq: u32,
    ) -> StorySnapshot {
        StorySnapshot {
            valid: 1,
            host_id,
            phase: phase as u8,
            last_outcome: last_outcome as u8,
            objective_active: u8::from(objective.is_some()),
            flags,
            session_id,
            mission_seq,
            attempt_seq,
            revision: 1,
            last_outcome_mission_seq,
            last_outcome_attempt_seq: u32::from(last_outcome != StoryOutcome::None),
            objective_pos: objective.unwrap_or([0.0; 3]),
            ..StorySnapshot::default()
        }
    }

    #[test]
    fn story_host_action_permissions_and_waypoint_validation_are_fail_closed() {
        let active = story_snap(
            1,
            StoryPhase::Active,
            7,
            1,
            1,
            story_flag::HOST_CONNECTED,
            None,
            StoryOutcome::None,
            0,
        );
        let pending = story_snap(
            1,
            StoryPhase::PendingOutcome,
            7,
            1,
            1,
            story_flag::HOST_CONNECTED,
            None,
            StoryOutcome::None,
            0,
        );
        let pending_retry_armed = story_snap(
            1,
            StoryPhase::PendingOutcome,
            7,
            1,
            2,
            story_flag::HOST_CONNECTED | story_flag::RETRY_ARMED,
            None,
            StoryOutcome::None,
            0,
        );
        let idle = story_snap(
            1,
            StoryPhase::Idle,
            7,
            0,
            0,
            story_flag::HOST_CONNECTED,
            None,
            StoryOutcome::None,
            0,
        );

        // 1. Guest (player 2) is strictly denied EVERY StoryAction in every phase.
        for action in [
            StoryAction::ConfirmRetry,
            StoryAction::ConfirmAbandon,
            StoryAction::ConfirmComplete,
            StoryAction::SetObjective,
            StoryAction::ClearObjective,
        ] {
            assert_eq!(
                evaluate_story_host_action(true, 2, Some(&active), action, Some([10.0, 20.0, 5.0])),
                Err(StoryCmdReject::NotHost)
            );
            assert_eq!(
                evaluate_story_host_action(true, 2, Some(&pending), action, Some([10.0, 20.0, 5.0])),
                Err(StoryCmdReject::NotHost)
            );
        }

        // 2. Disconnected or invalid snapshot is rejected cleanly.
        assert_eq!(
            evaluate_story_host_action(false, 1, Some(&pending), StoryAction::ConfirmComplete, None),
            Err(StoryCmdReject::NotConnected)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&StorySnapshot::default()), StoryAction::ConfirmComplete, None),
            Err(StoryCmdReject::NotConnected)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&idle), StoryAction::ConfirmRetry, None),
            Err(StoryCmdReject::InvalidSession)
        );

        // 2b. Rev 2 CAS guards: zero attempt_seq or zero revision must fail closed cleanly,
        //     and non-trivial / u32::MAX (attempt_seq, expected_revision) must pack without swap or truncation.
        let zero_attempt = StorySnapshot { attempt_seq: 0, ..active };
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&zero_attempt), StoryAction::ConfirmRetry, None),
            Err(StoryCmdReject::InvalidSession)
        );
        let zero_revision = StorySnapshot { revision: 0, ..active };
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&zero_revision), StoryAction::ConfirmRetry, None),
            Err(StoryCmdReject::InvalidSession)
        );
        let distinct_cas = StorySnapshot {
            session_id: 0x1234_5678,
            mission_seq: 4,
            attempt_seq: 3,
            revision: 9,
            ..active
        };
        let ev_distinct = evaluate_story_host_action(
            true,
            1,
            Some(&distinct_cas),
            StoryAction::SetObjective,
            Some([11.5, -22.25, 3.0]),
        )
        .unwrap();
        assert_eq!(
            ev_distinct.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::SetObjective,
                session_id: 0x1234_5678,
                mission_seq: 4,
                attempt_seq: 3,
                expected_revision: 9,
                objective_pos: Some([11.5, -22.25, 3.0]),
            })
        );
        let max_cas = StorySnapshot {
            session_id: u32::MAX,
            mission_seq: u32::MAX - 1,
            attempt_seq: u32::MAX,
            revision: u32::MAX - 2,
            ..pending
        };
        let ev_max = evaluate_story_host_action(true, 1, Some(&max_cas), StoryAction::ConfirmComplete, None).unwrap();
        assert_eq!(
            ev_max.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::ConfirmComplete,
                session_id: u32::MAX,
                mission_seq: u32::MAX - 1,
                attempt_seq: u32::MAX,
                expected_revision: u32::MAX - 2,
                objective_pos: None,
            })
        );

        // 3. Active mission: Retry + SetObjective (with valid waypoint only) allowed; Complete/Abandon/Clear(none) denied.
        let ev_retry = evaluate_story_host_action(true, 1, Some(&active), StoryAction::ConfirmRetry, None).unwrap();
        assert_eq!(
            ev_retry.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::ConfirmRetry,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: 1,
                objective_pos: None,
            })
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&active), StoryAction::ConfirmComplete, None),
            Err(StoryCmdReject::PhaseDisallowsAction)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&active), StoryAction::ConfirmAbandon, None),
            Err(StoryCmdReject::PhaseDisallowsAction)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&active), StoryAction::ClearObjective, None),
            Err(StoryCmdReject::NoActiveObjective)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&active), StoryAction::SetObjective, None),
            Err(StoryCmdReject::NoActiveWaypoint)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&active), StoryAction::SetObjective, Some([f32::NAN, 0.0, 0.0])),
            Err(StoryCmdReject::InvalidWaypointCoord)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&active), StoryAction::SetObjective, Some([25_000.0, 0.0, 0.0])),
            Err(StoryCmdReject::InvalidWaypointCoord)
        );
        let ev_obj = evaluate_story_host_action(
            true,
            1,
            Some(&active),
            StoryAction::SetObjective,
            Some([120.0, 240.0, 15.0]),
        )
        .unwrap();
        assert_eq!(
            ev_obj.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::SetObjective,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: 1,
                objective_pos: Some([120.0, 240.0, 15.0]),
            })
        );

        let active_with_obj = story_snap(
            1,
            StoryPhase::Active,
            7,
            1,
            1,
            story_flag::HOST_CONNECTED,
            Some([120.0, 240.0, 15.0]),
            StoryOutcome::None,
            0,
        );
        let ev_clr = evaluate_story_host_action(true, 1, Some(&active_with_obj), StoryAction::ClearObjective, None).unwrap();
        assert_eq!(
            ev_clr.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::ClearObjective,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: 1,
                objective_pos: None,
            })
        );

        // 4. PendingOutcome: Complete, Abandon, and Retry (once, until RETRY_ARMED) allowed; SetObjective denied.
        let ev_done = evaluate_story_host_action(true, 1, Some(&pending), StoryAction::ConfirmComplete, None).unwrap();
        assert_eq!(
            ev_done.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::ConfirmComplete,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: 1,
                objective_pos: None,
            })
        );
        let ev_ab = evaluate_story_host_action(true, 1, Some(&pending), StoryAction::ConfirmAbandon, None).unwrap();
        assert_eq!(
            ev_ab.decode_story_cmd(),
            Some(coop_ipc::StoryCmdEvent {
                action: StoryAction::ConfirmAbandon,
                session_id: 7,
                mission_seq: 1,
                attempt_seq: 1,
                expected_revision: 1,
                objective_pos: None,
            })
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&pending), StoryAction::SetObjective, Some([1.0, 2.0, 3.0])),
            Err(StoryCmdReject::PhaseDisallowsAction)
        );
        assert_eq!(
            evaluate_story_host_action(true, 1, Some(&pending_retry_armed), StoryAction::ConfirmRetry, None),
            Err(StoryCmdReject::RetryAlreadyArmed)
        );

        // 5. Toasts are strictly honest and never claim a save file was written.
        for action in [
            StoryAction::ConfirmRetry,
            StoryAction::ConfirmAbandon,
            StoryAction::ConfirmComplete,
            StoryAction::SetObjective,
            StoryAction::ClearObjective,
        ] {
            let t = story_host_toast(action);
            assert!(!t.contains("SAVE"), "confirmation toast must never imply disk save: {t}");
            assert!(t.len() <= 10, "toast too long for HUD cap: {t}");
        }
    }

    #[test]
    fn guest_story_guide_contract_transitions_objectives_retries_and_honest_outcomes() {
        let mut guide = GuestStoryGuide::default();
        let host_far = remote_slot(1, Protagonist::Primary, [200.0, 0.0, 10.0], pflag::IN_MISSION);
        let guest_pos = Some([0.0, 0.0, 10.0]);
        let free = Story::default();

        // 1. Active mission WITHOUT explicit objective -> zero objective marker, HostInMission.
        let active_no_obj = story_snap(1, StoryPhase::Active, 3, 1, 1, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        assert_eq!(guest_story_objective(true, true, 2, &active_no_obj), None);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_no_obj), 1_000.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );

        // 2. Host marks explicit waypoint objective -> Guest sees verified objective; Host itself gets None.
        let active_obj = story_snap(
            1,
            StoryPhase::Active,
            3,
            1,
            1,
            story_flag::HOST_CONNECTED,
            Some([0.0, 150.0, 10.0]),
            StoryOutcome::None,
            0,
        );
        assert_eq!(guest_story_objective(true, true, 2, &active_obj), Some([0.0, 150.0, 10.0]));
        assert_eq!(guest_story_objective(true, true, 1, &active_obj), None);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_obj), 1_500.0),
            Some(GuestStoryPhase::HostMissionObjective {
                host_id: 1,
                mission_seq: 1,
                attempt_seq: 1,
                obj_dist_m: Some(150),
                host_dist_m: Some(200),
                far: true,
            })
        );

        // 3. Explicit Host retry (`attempt_seq` 1 -> 2, objective cleared) -> CheckpointRetryRegroup hint,
        //    cleared immediately on voluntary F1 regroup.
        let active_retry = story_snap(1, StoryPhase::Active, 3, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        assert_eq!(guest_story_objective(true, true, 2, &active_retry), None);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_retry), 2_000.0),
            Some(GuestStoryPhase::CheckpointRetryRegroup { host_id: 1, attempt_seq: 2, dist_m: Some(200) })
        );
        guide.on_voluntary_regroup();
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_retry), 2_100.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );

        // 4. Falling IN_MISSION -> PendingOutcome: neutral waiting state, NEVER victory, zero objective.
        let pending = story_snap(1, StoryPhase::PendingOutcome, 3, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        assert_eq!(guest_story_objective(true, true, 2, &pending), None);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&pending), 3_000.0),
            Some(GuestStoryPhase::PendingHostOutcome { retry_armed: false })
        );

        // 5. Primary Host gets neutral F1 confirm reminder in PendingOutcome (and None in Idle).
        let mut host_guide = GuestStoryGuide::default();
        assert_eq!(
            host_guide.step_with_contract(true, true, 1, Protagonist::Primary as u8, free, Some([200.0, 0.0, 10.0]), 0, &[], Some(&pending), 3_000.0),
            Some(GuestStoryPhase::HostPendingConfirm { retry_armed: false })
        );

        // 6. Host confirms Complete -> Idle + OutcomeBanner shown ONCE, expires after OUTCOME_BANNER_MS,
        //    and does NOT replay on identical snapshots.
        let completed = story_snap(1, StoryPhase::Idle, 3, 0, 0, story_flag::HOST_CONNECTED, None, StoryOutcome::Completed, 1);
        let host_idle = remote_slot(1, Protagonist::Primary, [200.0, 0.0, 10.0], 0);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_idle], Some(&completed), 4_000.0),
            Some(GuestStoryPhase::OutcomeBanner { outcome: StoryOutcome::Completed, mission_seq: 1 })
        );
        assert_eq!(
            guide.step_with_contract(
                true,
                true,
                2,
                Protagonist::Secondary as u8,
                free,
                guest_pos,
                0,
                &[host_idle],
                Some(&completed),
                4_000.0 + OUTCOME_BANNER_MS + 10.0,
            ),
            None
        );
        // Same outcome replayed again -> stays None (never re-fires!).
        assert_eq!(
            guide.step_with_contract(
                true,
                true,
                2,
                Protagonist::Secondary as u8,
                free,
                guest_pos,
                0,
                &[host_idle],
                Some(&completed),
                4_000.0 + OUTCOME_BANNER_MS + 500.0,
            ),
            None
        );

        // 7. Wrap-safe attempt_seq transition (u32::MAX -> 1) triggers CheckpointRetryRegroup,
        //    while a stale regressive attempt_seq does not trigger a spurious retry banner.
        let mut wrap_guide = GuestStoryGuide::default();
        let active_max_attempt = story_snap(
            1,
            StoryPhase::Active,
            9,
            2,
            u32::MAX,
            story_flag::HOST_CONNECTED,
            None,
            StoryOutcome::None,
            0,
        );
        assert_eq!(
            wrap_guide.step_with_contract(
                true,
                true,
                2,
                Protagonist::Secondary as u8,
                free,
                guest_pos,
                0,
                &[host_far],
                Some(&active_max_attempt),
                10_000.0,
            ),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );
        let active_wrapped_attempt = story_snap(
            1,
            StoryPhase::Active,
            9,
            2,
            1,
            story_flag::HOST_CONNECTED,
            None,
            StoryOutcome::None,
            0,
        );
        assert_eq!(
            wrap_guide.step_with_contract(
                true,
                true,
                2,
                Protagonist::Secondary as u8,
                free,
                guest_pos,
                0,
                &[host_far],
                Some(&active_wrapped_attempt),
                10_500.0,
            ),
            Some(GuestStoryPhase::CheckpointRetryRegroup { host_id: 1, attempt_seq: 1, dist_m: Some(200) })
        );
        wrap_guide.on_voluntary_regroup();
        let active_attempt_5 = story_snap(1, StoryPhase::Active, 9, 2, 5, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let _ = wrap_guide.step_with_contract(
            true,
            true,
            2,
            Protagonist::Secondary as u8,
            free,
            guest_pos,
            0,
            &[host_far],
            Some(&active_attempt_5),
            11_000.0,
        );
        wrap_guide.on_voluntary_regroup();
        let stale_attempt_4 = story_snap(1, StoryPhase::Active, 9, 2, 4, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        assert_eq!(
            wrap_guide.step_with_contract(
                true,
                true,
                2,
                Protagonist::Secondary as u8,
                free,
                guest_pos,
                0,
                &[host_far],
                Some(&stale_attempt_4),
                11_200.0,
            ),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );
    }

    #[test]
    fn story_probe_is_silent_when_disabled_and_logs_only_real_transitions_when_enabled() {
        let mut probe = StoryProbe::default();
        let mut input = StoryProbeInput {
            gameplay_cam_raw: true,
            local_pos: Some([10.0, 20.0, 5.0]),
            ..StoryProbeInput::default()
        };

        // Strictly silent when opt-in flag is off.
        assert!(probe.step(false, &input, 100.0).is_none());
        input.mission_flag = true;
        assert!(probe.step(false, &input, 200.0).is_none());

        // Enabled: logs initial mission state + baseline entity summary, then stays silent on unchanged ticks.
        let line1 = probe.step(true, &input, 300.0).expect("first state log");
        assert!(line1.starts_with("story-probe[state+ents]: mf=1"), "{line1}");
        assert!(probe.step(true, &input, 400.0).is_none());

        // Sudden >= 20 m relocation during active mission (e.g. checkpoint retry) emits `reloc`.
        input.local_pos = Some([65.0, 20.0, 5.0]);
        let line2 = probe.step(true, &input, 500.0).expect("reloc log");
        assert!(line2.contains("reloc="));
        assert!(probe.step(true, &input, 600.0).is_none());

        // Waypoint toggle and mission-entity ally-in-combat summary emit cleanly (and rate-limit).
        input.waypoint_active = true;
        input.waypoint_pos = [300.0, 400.0, 12.0];
        input.world.mission_vehs = 1;
        input.world.blipped_mission_vehs = 1;
        input.world.mission_peds = 2;
        input.world.friendly_peds = 1;
        input.world.blipped_friendly_peds = 1;
        input.world.ally_in_combat_other_peds = 1;
        input.world.hostile_peds = 1;
        input.world.push_sample(StoryProbePedSample {
            rel_ped_to_host_raw: Some(0),
            rel_host_to_ped_raw: Some(0),
            same_rel_group: true,
            in_combat_any: true,
            in_combat_with_host: Some(false),
            has_blip: true,
            classified_hostile: false,
            classified_friendly: true,
        });
        let line3 = probe.step(true, &input, 700.0).expect("wp + ents log");
        assert!(line3.contains("wp=(300.0,400.0,12.0)"));
        assert!(line3.contains("ally_cb=1"));
        assert!(line3.contains("F(r=0/0,sg=1,cb=1/0,b=1)"));

        // Rapid entity count churn within STORY_PROBE_ENTITY_INTERVAL_MS is rate-limited.
        input.world.hostile_peds = 2;
        assert!(probe.step(true, &input, 1_000.0).is_none());
        let line4 = probe.step(true, &input, 700.0 + STORY_PROBE_ENTITY_INTERVAL_MS + 10.0).expect("rate-limited ents");
        assert!(line4.contains("story-probe[ents]:"));
    }

    #[test]
    fn retry_regroup_banner_fires_exactly_once_across_pending_cutscene_and_paused_transitions() {
        let host_far = remote_slot(1, Protagonist::Primary, [200.0, 0.0, 10.0], pflag::IN_MISSION);
        let guest_pos = Some([0.0, 0.0, 10.0]);
        let guest_near = Some([198.0, 0.0, 10.0]);
        let free = Story::default();
        let local_cutscene = Story { in_mission: false, in_cutscene: true };

        // 1. PendingOutcome (a=1) -> ConfirmRetry armed in PendingOutcome (a=2) -> Active (a=2):
        //    CheckpointRetryRegroup MUST appear once on return to Active, then NEVER replay
        //    after expiry, Paused -> Active, or Cutscene -> Active on the same attempt.
        let mut guide = GuestStoryGuide::default();
        let active_a1 = story_snap(1, StoryPhase::Active, 11, 1, 1, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let pending_a1 = story_snap(1, StoryPhase::PendingOutcome, 11, 1, 1, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let pending_a2_armed = story_snap(
            1,
            StoryPhase::PendingOutcome,
            11,
            1,
            2,
            story_flag::HOST_CONNECTED | story_flag::RETRY_ARMED,
            None,
            StoryOutcome::None,
            0,
        );
        let active_a2 = story_snap(1, StoryPhase::Active, 11, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let paused_a2 = story_snap(1, StoryPhase::Paused, 11, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);

        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_a1), 1_000.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&pending_a1), 2_000.0),
            Some(GuestStoryPhase::PendingHostOutcome { retry_armed: false })
        );
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&pending_a2_armed), 3_000.0),
            Some(GuestStoryPhase::PendingHostOutcome { retry_armed: true })
        );
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_a2), 4_000.0),
            Some(GuestStoryPhase::CheckpointRetryRegroup { host_id: 1, attempt_seq: 2, dist_m: Some(200) })
        );
        // After expiry, same attempt never replays even across Paused -> Active.
        let after_expiry = 4_000.0 + POST_CUTSCENE_HINT_MS + 100.0;
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_a2), after_expiry),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&paused_a2), after_expiry + 100.0),
            Some(GuestStoryPhase::HostMissionPaused { host_id: 1 })
        );
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_a2), after_expiry + 200.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );

        // 2. Retry armed during Cutscene (a=1 -> Cutscene a=2 -> Active a=2):
        //    surfaces CheckpointRetryRegroup ONCE without doubling CutsceneEndedRegroup.
        let mut cs_guide = GuestStoryGuide::default();
        let cut_a2 = story_snap(1, StoryPhase::Cutscene, 12, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let active12_a1 = story_snap(1, StoryPhase::Active, 12, 1, 1, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let active12_a2 = story_snap(1, StoryPhase::Active, 12, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let _ = cs_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active12_a1), 1_000.0);
        assert_eq!(
            cs_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&cut_a2), 1_500.0),
            Some(GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true })
        );
        assert_eq!(
            cs_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active12_a2), 2_000.0),
            Some(GuestStoryPhase::CheckpointRetryRegroup { host_id: 1, attempt_seq: 2, dist_m: Some(200) })
        );
        cs_guide.on_voluntary_regroup();
        assert_eq!(
            cs_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active12_a2), 2_100.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );

        // 3. Retry armed during Paused (a=1 -> Paused a=2 -> Active a=2) surfaces CheckpointRetryRegroup ONCE.
        let mut p_guide = GuestStoryGuide::default();
        let paused13_a2 = story_snap(1, StoryPhase::Paused, 13, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let active13_a1 = story_snap(1, StoryPhase::Active, 13, 1, 1, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let active13_a2 = story_snap(1, StoryPhase::Active, 13, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        let _ = p_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active13_a1), 1_000.0);
        let _ = p_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&paused13_a2), 1_200.0);
        assert_eq!(
            p_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active13_a2), 1_400.0),
            Some(GuestStoryPhase::CheckpointRetryRegroup { host_id: 1, attempt_seq: 2, dist_m: Some(200) })
        );

        // 4. Guest already near Host on retry consumes the attempt without showing a banner
        //    and does NOT trigger belatedly if the Guest walks away later.
        let mut near_guide = GuestStoryGuide::default();
        let _ = near_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_near, 0, &[host_far], Some(&active_a1), 1_000.0);
        let _ = near_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_near, 0, &[host_far], Some(&pending_a2_armed), 2_000.0);
        assert_eq!(
            near_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_near, 0, &[host_far], Some(&active_a2), 3_000.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(2), far: false })
        );
        assert_eq!(
            near_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_a2), 3_500.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );

        // 5. Late join mid-mission at attempt 3 does not emit a fake retry banner, and local cutscene stays strictly non-intrusive.
        let mut late_guide = GuestStoryGuide::default();
        let active_a3 = story_snap(1, StoryPhase::Active, 14, 1, 3, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0);
        assert_eq!(
            late_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_far], Some(&active_a3), 1_000.0),
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true })
        );
        assert_eq!(
            late_guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, local_cutscene, guest_pos, 0, &[host_far], Some(&active_a3), 1_100.0),
            None
        );
    }

    #[test]
    fn late_guest_join_ignores_historical_idle_outcome_but_displays_fresh_outcomes_once() {
        let host_idle = remote_slot(1, Protagonist::Primary, [200.0, 0.0, 10.0], 0);
        let guest_pos = Some([0.0, 0.0, 10.0]);
        let free = Story::default();

        // 1. Freshly connected Guest joining an Idle session with historical Completed / Abandoned / HostLeft
        //    must baseline silently and NEVER flash a stale outcome banner.
        for outcome in [StoryOutcome::Completed, StoryOutcome::Abandoned, StoryOutcome::HostLeft] {
            let mut late = GuestStoryGuide::default();
            let hist_idle = story_snap(1, StoryPhase::Idle, 21, 0, 0, story_flag::HOST_CONNECTED, None, outcome, 1);
            assert_eq!(
                late.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_idle], Some(&hist_idle), 1_000.0),
                None,
                "late join must not show historical outcome {outcome:?}"
            );
            assert_eq!(
                late.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_idle], Some(&hist_idle), 1_500.0),
                None
            );
        }

        // 2. After joining silently on historical m=1, a NEW mission completion (m=2) in the same session
        //    DOES display OutcomeBanner exactly once.
        let mut guide = GuestStoryGuide::default();
        let hist_m1 = story_snap(1, StoryPhase::Idle, 22, 0, 0, story_flag::HOST_CONNECTED, None, StoryOutcome::Completed, 1);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_idle], Some(&hist_m1), 1_000.0),
            None
        );
        let fresh_m2 = story_snap(1, StoryPhase::Idle, 22, 0, 0, story_flag::HOST_CONNECTED, None, StoryOutcome::Completed, 2);
        assert_eq!(
            guide.step_with_contract(true, true, 2, Protagonist::Secondary as u8, free, guest_pos, 0, &[host_idle], Some(&fresh_m2), 5_000.0),
            Some(GuestStoryPhase::OutcomeBanner { outcome: StoryOutcome::Completed, mission_seq: 2 })
        );
        assert_eq!(
            guide.step_with_contract(
                true,
                true,
                2,
                Protagonist::Secondary as u8,
                free,
                guest_pos,
                0,
                &[host_idle],
                Some(&fresh_m2),
                5_000.0 + OUTCOME_BANNER_MS + 50.0,
            ),
            None
        );
    }

    #[test]
    fn story_submit_never_reports_sent_when_spsc_queue_is_full_and_recovers_when_drained() {
        let dir = std::env::temp_dir().join(format!("larp-dll-story-qfull-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ipc_path = dir.join(coop_ipc::FILE_NAME);
        let ipc = coop_ipc::Ipc::open(&ipc_path).expect("open temp v25 IPC");

        // Fill the real `game_to_client` SPSC ring buffer completely (`QUEUE_CAP = 64`).
        for i in 0..coop_ipc::QUEUE_CAP {
            let filler = IpcEvent::waypoint(1, true, [i as f32, 0.0, 0.0]);
            // SAFETY: single-threaded unit test is the sole producer.
            assert!(unsafe { ipc.game_to_client().push(filler) }, "fill slot {i}");
        }
        assert_eq!(ipc.game_to_client().len(), coop_ipc::QUEUE_CAP as u32);
        assert_eq!(ipc.game_to_client().dropped(), 0);

        let pending = StorySnapshot {
            session_id: 77,
            mission_seq: 2,
            attempt_seq: 3,
            revision: 12,
            ..story_snap(1, StoryPhase::PendingOutcome, 77, 2, 3, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0)
        };
        let expected_cmd = coop_ipc::StoryCmdEvent {
            action: StoryAction::ConfirmComplete,
            session_id: 77,
            mission_seq: 2,
            attempt_seq: 3,
            expected_revision: 12,
            objective_pos: None,
        };

        // 1. Queue full: MUST report `QueueFull` + `"QUEUE FULL"` toast (NEVER `"DONE OK"`).
        let full_res = submit_story_host_action(
            true,
            1,
            Some(&pending),
            StoryAction::ConfirmComplete,
            None,
            // SAFETY: single-threaded unit test is sole producer.
            |ev| unsafe { ipc.game_to_client().push(ev) },
        );
        assert_eq!(full_res, StorySubmitOutcome::QueueFull(expected_cmd));
        assert_eq!(full_res.toast(), "QUEUE FULL");
        assert!(full_res.toast().len() <= 10);
        assert!(!full_res.toast().contains("SAVE"));
        assert_eq!(ipc.game_to_client().dropped(), 1);

        // 2. Drain one slot and retry: now queues cleanly and reports `"DONE OK"`.
        // SAFETY: single-threaded unit test is sole consumer.
        let popped_filler = unsafe { ipc.game_to_client().pop() };
        assert!(popped_filler.is_some());
        let ok_res = submit_story_host_action(
            true,
            1,
            Some(&pending),
            StoryAction::ConfirmComplete,
            None,
            // SAFETY: single-threaded unit test is sole producer.
            |ev| unsafe { ipc.game_to_client().push(ev) },
        );
        assert_eq!(ok_res, StorySubmitOutcome::Queued(expected_cmd));
        assert_eq!(ok_res.toast(), "DONE OK");

        // Drain the remaining 63 fillers and verify our exact `StoryCmdEvent` is at the tail.
        for _ in 0..(coop_ipc::QUEUE_CAP - 1) {
            let _ = unsafe { ipc.game_to_client().pop() };
        }
        let queued_ev = unsafe { ipc.game_to_client().pop() }.expect("queued story cmd");
        assert_eq!(queued_ev.decode_story_cmd(), Some(expected_cmd));

        drop(ipc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn story_set_objective_uses_live_waypoint_without_menu_poll_lag_and_keeps_bounds_fail_closed() {
        let active = StorySnapshot {
            session_id: 88,
            mission_seq: 1,
            attempt_seq: 2,
            revision: 5,
            ..story_snap(1, StoryPhase::Active, 88, 1, 2, story_flag::HOST_CONNECTED, None, StoryOutcome::None, 0)
        };

        // Simulates F1 Row 13 pressed <500 ms after placing a map waypoint (cached menu flag still false,
        // live `rt::waypoint()` already returns the real coordinates): must queue cleanly with `"OBJ SET"`.
        let mut pushed = None;
        let ok = submit_story_host_action(
            true,
            1,
            Some(&active),
            StoryAction::SetObjective,
            Some([145.5, -310.25, 18.0]),
            |ev| {
                pushed = Some(ev);
                true
            },
        );
        assert_eq!(
            ok,
            StorySubmitOutcome::Queued(coop_ipc::StoryCmdEvent {
                action: StoryAction::SetObjective,
                session_id: 88,
                mission_seq: 1,
                attempt_seq: 2,
                expected_revision: 5,
                objective_pos: Some([145.5, -310.25, 18.0]),
            })
        );
        assert_eq!(ok.toast(), "OBJ SET");
        assert!(pushed.is_some());

        // When live `rt::waypoint()` has NO active waypoint or invalid/out-of-bounds coords, fail closed
        // without calling `enqueue`.
        for (bad_wp, expected_reject, expected_toast) in [
            (None, StoryCmdReject::NoActiveWaypoint, "SET WP"),
            (Some([f32::NAN, 0.0, 0.0]), StoryCmdReject::InvalidWaypointCoord, "BAD WP"),
            (Some([MAX_STORY_COORD + 1.0, 0.0, 0.0]), StoryCmdReject::InvalidWaypointCoord, "BAD WP"),
        ] {
            let mut called = false;
            let res = submit_story_host_action(true, 1, Some(&active), StoryAction::SetObjective, bad_wp, |_| {
                called = true;
                true
            });
            assert_eq!(res, StorySubmitOutcome::Rejected(expected_reject));
            assert_eq!(res.toast(), expected_toast);
            assert!(!called, "invalid waypoint must never enqueue StoryCmd");
        }
    }

    #[test]
    fn select_current_host_ranks_primary_over_secondary_over_any_and_ignores_extra_mission_flag() {
        // 1. When Primary is absent and Extra (`Any`) has a lower player_id (#1) than Secondary (#2),
        //    Secondary MUST outrank Extra (`Any`) as designated host, even if Extra flags `IN_MISSION`.
        let extra_id1_mission = remote_slot(1, Protagonist::Any, [50.0, 0.0, 10.0], pflag::IN_MISSION);
        let secondary_id2 = remote_slot(2, Protagonist::Secondary, [60.0, 0.0, 10.0], 0);
        let remotes = [extra_id1_mission, secondary_id2];
        let extra_id4_local_host = select_current_host(4, Protagonist::Any as u8, false, &remotes);
        assert_eq!(
            extra_id4_local_host.map(|r| r.player_id),
            Some(2),
            "Secondary (id=2) must outrank Extra Any (id=1) even when Extra has IN_MISSION"
        );
        // From Secondary's perspective, Extra Any (id=1, IN_MISSION) is NOT host (Secondary is host -> None).
        assert!(
            select_current_host(2, Protagonist::Secondary as u8, false, &[extra_id1_mission]).is_none(),
            "Secondary must not yield host priority to an Extra Any peer"
        );

        // 2. When Primary (#1) is present, Extra Any (#3) with `local_in_mission == true` still follows Primary (#1).
        let primary_id1 = remote_slot(1, Protagonist::Primary, [100.0, 0.0, 10.0], 0);
        assert_eq!(
            select_current_host(3, Protagonist::Any as u8, true, &[primary_id1, secondary_id2]).map(|r| r.player_id),
            Some(1),
            "Extra Any with local IN_MISSION must never hijack mission-host priority from Primary"
        );
    }

    #[test]
    fn all_participant_missions_support_extra_and_secondary_leaders_dual_conflict_and_multi_slot_regroup() {
        let p1_idle = remote_slot(1, Protagonist::Primary, [10.0, 0.0, 10.0], 0);
        let p2_idle = remote_slot(2, Protagonist::Secondary, [20.0, 0.0, 10.0], 0);
        let p3_extra_mission = remote_slot(3, Protagonist::Any, [250.0, 40.0, 10.0], pflag::IN_MISSION);
        let p3_extra_cutscene =
            remote_slot(3, Protagonist::Any, [250.0, 40.0, 10.0], pflag::IN_MISSION | pflag::IN_CUTSCENE);
        let p4_idle = remote_slot(4, Protagonist::Any, [30.0, 0.0, 10.0], 0);

        // 1. Canonical host (`select_current_host`) stays Primary #1 (save/story authority untouched),
        //    while `select_active_mission_leader` recognizes Extra #3 as the live mission leader for
        //    Primary #1, Secondary #2, AND Extra #4!
        assert_eq!(
            select_active_mission_leader(1, Protagonist::Primary as u8, false, &[p2_idle, p3_extra_mission, p4_idle])
                .map(|r| r.player_id),
            Some(3)
        );
        assert_eq!(
            select_active_mission_leader(2, Protagonist::Secondary as u8, false, &[p1_idle, p3_extra_mission, p4_idle])
                .map(|r| r.player_id),
            Some(3)
        );
        assert_eq!(
            select_active_mission_leader(4, Protagonist::Any as u8, false, &[p1_idle, p2_idle, p3_extra_mission])
                .map(|r| r.player_id),
            Some(3)
        );

        // 2. Primary #1 (`snap.is_host(1) == true`, `StoryPhase::Idle`) STILL receives live HUD guidance
        //    when Extra #3 launches a mission and enters/exits a mission cutscene!
        let idle_snap = story_snap(1, StoryPhase::Idle, 1, 0, 0, 0, None, StoryOutcome::None, 0);
        let mut p1_guide = GuestStoryGuide::default();
        assert_eq!(
            p1_guide.step_with_contract(
                true,
                true,
                1,
                Protagonist::Primary as u8,
                Story::default(),
                Some([10.0, 0.0, 10.0]),
                0,
                &[p2_idle, p3_extra_mission, p4_idle],
                Some(&idle_snap),
                1_000.0,
            ),
            Some(GuestStoryPhase::HostInMission { host_id: 3, dist_m: Some(243), far: true })
        );
        assert_eq!(
            p1_guide.step_with_contract(
                true,
                true,
                1,
                Protagonist::Primary as u8,
                Story::default(),
                Some([10.0, 0.0, 10.0]),
                0,
                &[p2_idle, p3_extra_cutscene, p4_idle],
                Some(&idle_snap),
                2_000.0,
            ),
            Some(GuestStoryPhase::HostInCutscene { host_id: 3, in_mission: true })
        );
        assert_eq!(
            p1_guide.step_with_contract(
                true,
                true,
                1,
                Protagonist::Primary as u8,
                Story::default(),
                Some([10.0, 0.0, 10.0]),
                0,
                &[p2_idle, p3_extra_mission, p4_idle],
                Some(&idle_snap),
                3_000.0,
            ),
            Some(GuestStoryPhase::CutsceneEndedRegroup { host_id: 3, in_mission: true, dist_m: Some(243) })
        );
        // Primary #1 F1 regroup targets Extra #3 (the active mission leader), not idle Secondary #2.
        let p1_local = local_ready(1, Protagonist::Primary, [10.0, 0.0, 10.0]);
        let p1_regroup = evaluate_voluntary_regroup(
            &p1_local,
            None,
            &[p2_idle, p3_extra_mission, p4_idle],
            f64::MIN,
            5_000.0,
        )
        .expect("Primary can regroup to Extra running a mission");
        assert_eq!(p1_regroup.player_id, 3);
        assert!(!p1_regroup.is_host);

        // Extra #4 F1 regroup also targets Extra #3 (active mission leader) when Primary #1 is idle.
        let p4_local = local_ready(4, Protagonist::Any, [30.0, 0.0, 10.0]);
        let p4_regroup = evaluate_voluntary_regroup(
            &p4_local,
            None,
            &[p1_idle, p2_idle, p3_extra_mission],
            f64::MIN,
            5_000.0,
        )
        .expect("Extra #4 regroups directly to Extra #3 mission leader");
        assert_eq!(p4_regroup.player_id, 3);
        assert!(!p4_regroup.is_host);

        // 3. Dual-mission conflict detection flags simultaneous local + remote `IN_MISSION`
        //    without ever disabling local mission/cutscene safety guards.
        assert_eq!(detect_dual_mission_conflict(1, false, &[p3_extra_mission]), None);
        assert_eq!(detect_dual_mission_conflict(1, true, &[p2_idle, p4_idle]), None);
        assert_eq!(detect_dual_mission_conflict(1, true, &[p2_idle, p3_extra_mission]), Some(3));
        assert_eq!(
            role_switch_gate(true, Story { in_mission: true, in_cutscene: false }, false),
            RoleGate::Run { enabled: false }
        );
        assert_eq!(
            role_switch_gate(true, Story { in_mission: true, in_cutscene: false }, true),
            RoleGate::Restore
        );
        assert!(!dedup_allowed(true, Story { in_mission: true, in_cutscene: false }));

        // 4. Multi-slot regroup spacing assigns distinct non-overlapping landing spots across 3 guests.
        let host_p1 = remote_slot(1, Protagonist::Primary, [300.0, 100.0, 15.0], pflag::IN_MISSION);
        let plan_p2 = evaluate_voluntary_regroup(
            &local_ready(2, Protagonist::Secondary, [0.0, 0.0, 10.0]),
            None,
            &[host_p1, remote_slot(3, Protagonist::Any, [0.0, 5.0, 10.0], 0), p4_idle],
            f64::MIN,
            5_000.0,
        )
        .unwrap();
        let plan_p3 = evaluate_voluntary_regroup(
            &local_ready(3, Protagonist::Any, [0.0, 5.0, 10.0]),
            None,
            &[host_p1, p2_idle, p4_idle],
            f64::MIN,
            5_000.0,
        )
        .unwrap();
        let plan_p4 = evaluate_voluntary_regroup(
            &local_ready(4, Protagonist::Any, [0.0, 10.0, 10.0]),
            None,
            &[host_p1, p2_idle, remote_slot(3, Protagonist::Any, [0.0, 5.0, 10.0], 0)],
            f64::MIN,
            5_000.0,
        )
        .unwrap();
        assert_eq!((plan_p2.regroup_slot, plan_p3.regroup_slot, plan_p4.regroup_slot), (0, 1, 2));
        assert_ne!(plan_p2.dest_spot, plan_p3.dest_spot);
        assert_ne!(plan_p3.dest_spot, plan_p4.dest_spot);
        assert_ne!(plan_p2.dest_spot, plan_p4.dest_spot);
        let s0 = pick_clear_regroup_spot_for_slot(host_p1.pos, host_p1.heading, false, &[], plan_p2.regroup_slot);
        let s1 = pick_clear_regroup_spot_for_slot(host_p1.pos, host_p1.heading, false, &[], plan_p3.regroup_slot);
        assert_ne!(s0, s1);

        // 5. Verified blipped mission objective selector: explicit contract > blipped veh > hostile > ally; never invents coords.
        let cands = [
            MissionObjectiveCandidate { kind: MissionObjectiveKind::MissionAllyPed, pos: [100.0, 10.0, 10.0] },
            MissionObjectiveCandidate { kind: MissionObjectiveKind::MissionHostilePed, pos: [120.0, 10.0, 10.0] },
            MissionObjectiveCandidate { kind: MissionObjectiveKind::MissionVehicle, pos: [180.0, 10.0, 10.0] },
            MissionObjectiveCandidate { kind: MissionObjectiveKind::MissionVehicle, pos: [130.0, 10.0, 10.0] },
        ];
        assert_eq!(
            select_verified_mission_objective(Some([500.0, 500.0, 20.0]), Some([100.0, 10.0, 10.0]), &cands),
            Some([500.0, 500.0, 20.0])
        );
        assert_eq!(
            select_verified_mission_objective(None, Some([100.0, 10.0, 10.0]), &cands),
            Some([130.0, 10.0, 10.0])
        );
        assert_eq!(
            select_verified_mission_objective(
                None,
                Some([100.0, 10.0, 10.0]),
                &[
                    MissionObjectiveCandidate { kind: MissionObjectiveKind::MissionVehicle, pos: [0.0, 0.0, 0.0] },
                    MissionObjectiveCandidate { kind: MissionObjectiveKind::MissionHostilePed, pos: [f32::NAN, 1.0, 1.0] },
                ],
            ),
            None,
            "invalid or zero coordinates must never be accepted or fabricated"
        );
    }
}
