//! Server-authoritative cooperative activities engine for `larp-coop` v2.
//!
//! Because single-player story scripts assume a single protagonist, this engine
//! runs 100%-synchronized multiplayer activities directly on `coop-server`
//! (pure Rust `std`, zero external dependencies) and emits deterministic state
//! snapshots and side effects ready for `coop-proto` broadcast and
//! `coop-launcher` status display.
//!
//! Lifecycle state machine:
//! ```text
//!   Idle -> Lobby -> Countdown -> Active { objective, timer_ms, score, progress_pct }
//!                                    |
//!                        +-----------+-----------+
//!                        v                       v
//!                    Completed                Failed
//!                        +-----------+-----------+
//!                                    v
//!                                Cooldown -> Idle
//! ```
//!
//! Built-in templates:
//! 1. [`ActivityTemplate::WantedEscape`] — Police survival & escape (raises party
//!    wanted level, tracks survival timer, wins when all active players clear
//!    wanted to 0 continuously for 5 s).
//! 2. [`ActivityTemplate::CheckpointRun`] — Server-authoritative convoy / point-to-point
//!    checkpoint race (`FirstArrival` or `AllPlayers`, splits & best times).
//! 3. [`ActivityTemplate::Holdout`] — Area defense holdout integrated with
//!    [`ReviveKind`] (continues while teammates revive; fails only if all
//!    active participants are simultaneously `Dead` or abandon the zone).

use std::collections::{BTreeMap, BTreeSet};

/// Default pre-start lobby countdown (ms).
pub const DEFAULT_COUNTDOWN_MS: u64 = 5_000;
/// Default post-activity cooldown before returning to `Idle` (ms).
pub const DEFAULT_COOLDOWN_MS: u64 = 10_000;
/// Default continuous zero-wanted hold required to complete `WantedEscape` (ms).
pub const DEFAULT_ESCAPE_CLEAR_HOLD_MS: u64 = 5_000;
/// Maximum wanted stars (matches `coop_proto::MAX_WANTED`).
pub const MAX_WANTED_STARS: u8 = 6;
/// Maximum vertical height difference (m) allowed when validating 3D objective proximity,
/// preventing players on a different floor or overpass from falsely triggering an objective.
pub const OBJECTIVE_MAX_DZ_M: f32 = 5.0;

/// Server-authoritative revive state (matches `coop_proto::ReviveKind` wire values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ReviveKind {
    #[default]
    Alive = 0,
    Downed = 1,
    Reviving = 2,
    Dead = 3,
}

/// How a [`CheckpointRunConfig`] advances from one checkpoint to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrivalMode {
    /// Advances as soon as any active player enters the checkpoint radius.
    FirstArrival,
    /// Advances once every active participant has entered the checkpoint radius.
    AllPlayers,
}

/// One waypoint checkpoint in a convoy / race route.
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    pub name: String,
    pub pos: [f32; 3],
    pub radius_m: f32,
}

/// Split timing recorded for one completed checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSplit {
    pub checkpoint_idx: usize,
    pub first_player_id: u8,
    pub first_arrival_ms: u64,
    pub completed_ms: u64,
}

/// Configuration for [`ActivityTemplate::WantedEscape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedEscapeConfig {
    pub id: String,
    pub title: String,
    /// Target party wanted level applied when the activity starts (`1..=6`).
    pub target_stars: u8,
    /// Minimum time the party must survive before escape completion can trigger (ms).
    pub min_survive_ms: u64,
    /// Continuous time all players must hold wanted level 0 to complete (ms).
    pub clear_hold_ms: u64,
    /// Overall activity time limit (ms; `0` means no limit).
    pub time_limit_ms: u64,
}

impl WantedEscapeConfig {
    pub fn preset_heat_escape(target_stars: u8) -> WantedEscapeConfig {
        WantedEscapeConfig {
            id: format!("wanted_escape_{}s", target_stars.clamp(1, MAX_WANTED_STARS)),
            title: format!("{}-Star Police Escape", target_stars.clamp(1, MAX_WANTED_STARS)),
            target_stars: target_stars.clamp(1, MAX_WANTED_STARS),
            min_survive_ms: 30_000,
            clear_hold_ms: DEFAULT_ESCAPE_CLEAR_HOLD_MS,
            time_limit_ms: 300_000,
        }
    }
}

/// Configuration for [`ActivityTemplate::CheckpointRun`].
#[derive(Debug, Clone, PartialEq)]
pub struct CheckpointRunConfig {
    pub id: String,
    pub title: String,
    pub checkpoints: Vec<Checkpoint>,
    pub mode: ArrivalMode,
    /// Overall time limit (ms; `0` means no limit).
    pub time_limit_ms: u64,
}

/// Configuration for [`ActivityTemplate::Holdout`].
#[derive(Debug, Clone, PartialEq)]
pub struct HoldoutConfig {
    pub id: String,
    pub title: String,
    pub zone_name: String,
    pub center: [f32; 3],
    pub radius_m: f32,
    pub hold_duration_ms: u64,
    /// Grace period when all alive players step outside the holdout radius (ms).
    pub leave_grace_ms: u64,
    /// Optional wanted level applied while defending (`0` for none).
    pub target_wanted: u8,
}

/// Built-in cooperative activity templates.
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityTemplate {
    WantedEscape(WantedEscapeConfig),
    CheckpointRun(CheckpointRunConfig),
    Holdout(HoldoutConfig),
}

impl ActivityTemplate {
    pub fn id(&self) -> &str {
        match self {
            ActivityTemplate::WantedEscape(c) => &c.id,
            ActivityTemplate::CheckpointRun(c) => &c.id,
            ActivityTemplate::Holdout(c) => &c.id,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            ActivityTemplate::WantedEscape(c) => &c.title,
            ActivityTemplate::CheckpointRun(c) => &c.title,
            ActivityTemplate::Holdout(c) => &c.title,
        }
    }

    pub fn kind_code(&self) -> u8 {
        match self {
            ActivityTemplate::WantedEscape(_) => 1,
            ActivityTemplate::CheckpointRun(_) => 2,
            ActivityTemplate::Holdout(_) => 3,
        }
    }
}

/// Why an activity ended in [`ActivityPhase::Failed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FailReason {
    TimeExpired = 1,
    PartyWiped = 2,
    AbandonedZone = 3,
    AllPlayersDisconnected = 4,
    Cancelled = 5,
}

impl FailReason {
    pub fn label(self) -> &'static str {
        match self {
            FailReason::TimeExpired => "TIME EXPIRED",
            FailReason::PartyWiped => "PARTY WIPED",
            FailReason::AbandonedZone => "ZONE ABANDONED",
            FailReason::AllPlayersDisconnected => "ALL DISCONNECTED",
            FailReason::Cancelled => "CANCELLED",
        }
    }
}

/// High-level phase of the cooperative activity state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityPhase {
    Idle,
    Lobby {
        activity_id: String,
        title: String,
        ready_players: Vec<u8>,
    },
    Countdown {
        activity_id: String,
        title: String,
        remaining_ms: u64,
    },
    Active {
        activity_id: String,
        title: String,
        objective: String,
        timer_ms: u64,
        score: u32,
        progress_pct: u8,
    },
    Completed {
        activity_id: String,
        title: String,
        score: u32,
        elapsed_ms: u64,
        summary: String,
    },
    Failed {
        activity_id: String,
        title: String,
        reason: FailReason,
        elapsed_ms: u64,
    },
    Cooldown {
        remaining_ms: u64,
    },
}

impl ActivityPhase {
    pub fn phase_code(&self) -> u8 {
        match self {
            ActivityPhase::Idle => 0,
            ActivityPhase::Lobby { .. } => 1,
            ActivityPhase::Countdown { .. } => 2,
            ActivityPhase::Active { .. } => 3,
            ActivityPhase::Completed { .. } => 4,
            ActivityPhase::Failed { .. } => 5,
            ActivityPhase::Cooldown { .. } => 6,
        }
    }
}

/// Side effects emitted by [`ActivityEngine`] for `coop-server` to broadcast.
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityEffect {
    /// Broadcast a deterministic status snapshot to all clients & launcher.
    BroadcastSnapshot(ActivitySnapshot),
    /// Override the authoritative party wanted level.
    SetPartyWanted { level: u8 },
    /// Set or clear the shared activity waypoint across all clients.
    SetSharedWaypoint { active: bool, pos: [f32; 3], label: String },
    /// Announce a short player-facing event banner.
    Announce { text: String },
}

/// Commands accepted from `coop-launcher` or in-game chat/hotkeys.
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityCommand {
    /// Open a lobby for `template` (or skip straight to countdown if `auto_countdown`).
    Start {
        template: ActivityTemplate,
        auto_countdown: bool,
    },
    /// Mark `sender_id` ready in the lobby; starts countdown when all players are ready.
    Ready,
    /// Cancel the current lobby, countdown, or active activity.
    Cancel,
    /// Request an immediate status snapshot broadcast.
    Status,
}

/// Deterministic status snapshot ready to serialize over `coop-proto` and show in `coop-launcher`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySnapshot {
    pub phase_code: u8,
    pub kind_code: u8,
    pub progress_pct: u8,
    pub fail_reason: u8,
    pub score: u32,
    pub timer_ms: u64,
    pub participant_count: u8,
    pub activity_id: String,
    pub title: String,
    pub objective: String,
}

#[cfg(test)]
impl ActivitySnapshot {
    /// Formats a compact JSON representation for `coop-launcher` / diagnostics.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"phase_code\":{},\"kind_code\":{},\"progress_pct\":{},\"fail_reason\":{},\"score\":{},\"timer_ms\":{},\"participants\":{},\"id\":{},\"title\":{},\"objective\":{}}}",
            self.phase_code,
            self.kind_code,
            self.progress_pct,
            self.fail_reason,
            self.score,
            self.timer_ms,
            self.participant_count,
            json_str(&self.activity_id),
            json_str(&self.title),
            json_str(&self.objective),
        )
    }

    /// Encodes this snapshot into a compact binary payload (`<= 300 B`, well under MTU).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(96);
        out.extend_from_slice(b"A4");
        out.push(self.phase_code);
        out.push(self.kind_code);
        out.push(self.progress_pct);
        out.push(self.fail_reason);
        out.extend_from_slice(&self.score.to_le_bytes());
        out.extend_from_slice(&self.timer_ms.to_le_bytes());
        out.push(self.participant_count);
        write_str(&mut out, &self.activity_id, 48);
        write_str(&mut out, &self.title, 64);
        write_str(&mut out, &self.objective, 128);
        out
    }

    /// Decodes a snapshot previously produced by [`ActivitySnapshot::encode`].
    pub fn decode(bytes: &[u8]) -> Result<ActivitySnapshot, &'static str> {
        if bytes.len() < 19 || &bytes[0..2] != b"A4" {
            return Err("invalid activity snapshot header");
        }
        let phase_code = bytes[2];
        let kind_code = bytes[3];
        let progress_pct = bytes[4];
        let fail_reason = bytes[5];
        let score = u32::from_le_bytes(bytes[6..10].try_into().expect("4"));
        let timer_ms = u64::from_le_bytes(bytes[10..18].try_into().expect("8"));
        let participant_count = bytes[18];
        let mut pos = 19usize;
        let activity_id = read_str(bytes, &mut pos)?;
        let title = read_str(bytes, &mut pos)?;
        let objective = read_str(bytes, &mut pos)?;
        if pos != bytes.len() {
            return Err("trailing bytes");
        }
        Ok(ActivitySnapshot {
            phase_code,
            kind_code,
            progress_pct,
            fail_reason,
            score,
            timer_ms,
            participant_count,
            activity_id,
            title,
            objective,
        })
    }
}

#[derive(Debug, Clone)]
struct Participant {
    #[allow(dead_code)]
    name: String,
    pos: Option<[f32; 3]>,
    revive: ReviveKind,
    wanted: u8,
}

#[derive(Debug, Clone)]
enum ActiveRuntime {
    WantedEscape {
        cfg: WantedEscapeConfig,
        elapsed_ms: u64,
        clear_hold_ms: u64,
        score: u32,
    },
    CheckpointRun {
        cfg: CheckpointRunConfig,
        elapsed_ms: u64,
        current_idx: usize,
        arrived_this_cp: BTreeSet<u8>,
        first_for_cp: Option<(u8, u64)>,
        splits: Vec<CheckpointSplit>,
        score: u32,
    },
    Holdout {
        cfg: HoldoutConfig,
        elapsed_ms: u64,
        held_ms: u64,
        outside_ms: u64,
        score: u32,
    },
}

impl ActiveRuntime {
    fn kind_code(&self) -> u8 {
        match self {
            ActiveRuntime::WantedEscape { .. } => 1,
            ActiveRuntime::CheckpointRun { .. } => 2,
            ActiveRuntime::Holdout { .. } => 3,
        }
    }
}

#[derive(Debug, Clone)]
struct LastOutcome {
    kind_code: u8,
    activity_id: String,
    title: String,
    score: u32,
    progress_pct: u8,
    fail_reason: u8,
    headline: String,
}

/// Server-authoritative cooperative activity manager.
#[derive(Debug, Clone)]
pub struct ActivityEngine {
    countdown_ms: u64,
    cooldown_ms: u64,
    phase: ActivityPhase,
    pending_template: Option<ActivityTemplate>,
    ready_players: BTreeSet<u8>,
    cutscene_viewers: BTreeSet<u8>,
    runtime: Option<ActiveRuntime>,
    last_outcome: Option<LastOutcome>,
    participants: BTreeMap<u8, Participant>,
    best_times_ms: BTreeMap<String, u64>,
    last_splits: Vec<CheckpointSplit>,
    /// Auto-transition completed/failed banner into cooldown after this hold (ms).
    result_hold_ms: u64,
    result_elapsed_ms: u64,
}

impl Default for ActivityEngine {
    fn default() -> ActivityEngine {
        ActivityEngine::new(DEFAULT_COUNTDOWN_MS, DEFAULT_COOLDOWN_MS)
    }
}

impl ActivityEngine {
    pub fn new(countdown_ms: u64, cooldown_ms: u64) -> ActivityEngine {
        ActivityEngine {
            countdown_ms,
            cooldown_ms,
            phase: ActivityPhase::Idle,
            pending_template: None,
            ready_players: BTreeSet::new(),
            cutscene_viewers: BTreeSet::new(),
            runtime: None,
            last_outcome: None,
            participants: BTreeMap::new(),
            best_times_ms: BTreeMap::new(),
            last_splits: Vec::new(),
            result_hold_ms: 2_000,
            result_elapsed_ms: 0,
        }
    }

    pub fn phase(&self) -> &ActivityPhase {
        &self.phase
    }

    /// Best completion time (ms) recorded for a given activity ID.
    #[cfg(test)]
    pub fn best_time_ms(&self, activity_id: &str) -> Option<u64> {
        self.best_times_ms.get(activity_id).copied()
    }

    /// All recorded best completion times (ms), keyed by activity ID.
    pub fn best_times(&self) -> &BTreeMap<String, u64> {
        &self.best_times_ms
    }

    /// Merges previously persisted best completion times (keeping the fastest per activity).
    pub fn restore_best_times(&mut self, times: BTreeMap<String, u64>) {
        for (id, ms) in times {
            self.best_times_ms
                .entry(id)
                .and_modify(|cur| *cur = (*cur).min(ms))
                .or_insert(ms);
        }
    }

    /// Updates whether `player_id` is currently viewing a cutscene; active activity
    /// timers pause while at least one live participant is in a cutscene.
    pub fn on_player_cutscene(&mut self, player_id: u8, in_cutscene: bool) {
        if in_cutscene && self.participants.contains_key(&player_id) {
            self.cutscene_viewers.insert(player_id);
        } else {
            self.cutscene_viewers.remove(&player_id);
        }
    }

    /// Returns `true` when any live participant is watching a cutscene.
    pub fn any_in_cutscene(&self) -> bool {
        !self.cutscene_viewers.is_empty()
    }

    /// Checkpoint splits recorded during the current or most recent `CheckpointRun`.
    #[cfg(test)]
    pub fn last_splits(&self) -> &[CheckpointSplit] {
        &self.last_splits
    }

    /// Deterministic snapshot of the current engine state.
    pub fn snapshot(&self) -> ActivitySnapshot {
        let kind_code = self
            .pending_template
            .as_ref()
            .map(ActivityTemplate::kind_code)
            .or_else(|| self.runtime.as_ref().map(ActiveRuntime::kind_code))
            .or_else(|| self.last_outcome.as_ref().map(|o| o.kind_code))
            .unwrap_or(0);
        let participant_count = self.participants.len().min(u8::MAX as usize) as u8;
        match &self.phase {
            ActivityPhase::Idle => ActivitySnapshot {
                phase_code: self.phase.phase_code(),
                kind_code: 0,
                progress_pct: 0,
                fail_reason: 0,
                score: 0,
                timer_ms: 0,
                participant_count,
                activity_id: String::new(),
                title: String::new(),
                objective: "IDLE".to_owned(),
            },
            ActivityPhase::Lobby { activity_id, title, ready_players } => ActivitySnapshot {
                phase_code: self.phase.phase_code(),
                kind_code,
                progress_pct: 0,
                fail_reason: 0,
                score: 0,
                timer_ms: 0,
                participant_count,
                activity_id: activity_id.clone(),
                title: title.clone(),
                objective: format!("LOBBY READY {}/{}", ready_players.len(), self.participants.len()),
            },
            ActivityPhase::Countdown { activity_id, title, remaining_ms } => ActivitySnapshot {
                phase_code: self.phase.phase_code(),
                kind_code,
                progress_pct: 0,
                fail_reason: 0,
                score: 0,
                timer_ms: *remaining_ms,
                participant_count,
                activity_id: activity_id.clone(),
                title: title.clone(),
                objective: format!("STARTING IN {}S", remaining_ms.div_ceil(1_000)),
            },
            ActivityPhase::Active { activity_id, title, objective, timer_ms, score, progress_pct } => {
                ActivitySnapshot {
                    phase_code: self.phase.phase_code(),
                    kind_code,
                    progress_pct: *progress_pct,
                    fail_reason: 0,
                    score: *score,
                    timer_ms: *timer_ms,
                    participant_count,
                    activity_id: activity_id.clone(),
                    title: title.clone(),
                    objective: objective.clone(),
                }
            }
            ActivityPhase::Completed { activity_id, title, score, elapsed_ms, summary } => ActivitySnapshot {
                phase_code: self.phase.phase_code(),
                kind_code,
                progress_pct: 100,
                fail_reason: 0,
                score: *score,
                timer_ms: *elapsed_ms,
                participant_count,
                activity_id: activity_id.clone(),
                title: title.clone(),
                objective: summary.clone(),
            },
            ActivityPhase::Failed { activity_id, title, reason, elapsed_ms } => ActivitySnapshot {
                phase_code: self.phase.phase_code(),
                kind_code,
                progress_pct: 0,
                fail_reason: *reason as u8,
                score: 0,
                timer_ms: *elapsed_ms,
                participant_count,
                activity_id: activity_id.clone(),
                title: title.clone(),
                objective: format!("FAILED - {}", reason.label()),
            },
            ActivityPhase::Cooldown { remaining_ms } => {
                let rem_s = remaining_ms.div_ceil(1_000);
                if let Some(last) = &self.last_outcome {
                    ActivitySnapshot {
                        phase_code: self.phase.phase_code(),
                        kind_code: last.kind_code,
                        progress_pct: last.progress_pct,
                        fail_reason: last.fail_reason,
                        score: last.score,
                        timer_ms: *remaining_ms,
                        participant_count,
                        activity_id: last.activity_id.clone(),
                        title: last.title.clone(),
                        objective: format!("{} ({rem_s}S)", last.headline),
                    }
                } else {
                    ActivitySnapshot {
                        phase_code: self.phase.phase_code(),
                        kind_code: 0,
                        progress_pct: 0,
                        fail_reason: 0,
                        score: 0,
                        timer_ms: *remaining_ms,
                        participant_count,
                        activity_id: String::new(),
                        title: String::new(),
                        objective: format!("COOLDOWN {rem_s}S"),
                    }
                }
            }
        }
    }

    /// Registers a connected player as an activity participant.
    pub fn on_player_join(&mut self, player_id: u8, name: &str) {
        self.participants.insert(
            player_id,
            Participant {
                name: name.to_owned(),
                pos: None,
                revive: ReviveKind::Alive,
                wanted: 0,
            },
        );
    }

    /// Handles a player disconnecting mid-lobby or mid-activity.
    pub fn on_player_leave(&mut self, player_id: u8, _now_ms: u64) -> Vec<ActivityEffect> {
        self.participants.remove(&player_id);
        self.cutscene_viewers.remove(&player_id);
        self.ready_players.remove(&player_id);

        let mut effects = Vec::new();
        match &self.phase {
            ActivityPhase::Lobby { .. } => {
                if self.participants.is_empty() {
                    self.pending_template = None;
                    self.phase = ActivityPhase::Idle;
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                } else {
                    self.maybe_start_countdown_from_lobby(&mut effects);
                }
            }
            ActivityPhase::Countdown { .. } => {
                if self.participants.is_empty() {
                    self.pending_template = None;
                    self.phase = ActivityPhase::Idle;
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                }
            }
            ActivityPhase::Active { .. } => {
                if self.participants.is_empty() {
                    self.fail_active(FailReason::AllPlayersDisconnected, &mut effects);
                    return effects;
                }
                // Check if remaining players are all dead -> party wipe.
                if self.all_participants_dead() {
                    self.fail_active(FailReason::PartyWiped, &mut effects);
                    return effects;
                }
                // For AllPlayers checkpoint runs, removing a missing player may satisfy arrival!
                self.check_checkpoint_progress(&mut effects);
            }
            _ => {}
        }
        effects
    }

    /// Updates a player's latest world position and evaluates spatial objectives.
    pub fn on_player_pos(&mut self, player_id: u8, pos: [f32; 3], _now_ms: u64) -> Vec<ActivityEffect> {
        if let Some(p) = self.participants.get_mut(&player_id) {
            p.pos = Some(pos);
        } else {
            return Vec::new();
        }
        let mut effects = Vec::new();
        if matches!(self.phase, ActivityPhase::Active { .. }) {
            self.check_checkpoint_progress(&mut effects);
        }
        effects
    }

    /// Updates a player's server-authoritative [`ReviveKind`] state.
    pub fn on_player_revive(
        &mut self,
        player_id: u8,
        state: ReviveKind,
        _now_ms: u64,
    ) -> Vec<ActivityEffect> {
        if let Some(p) = self.participants.get_mut(&player_id) {
            p.revive = state;
        } else {
            return Vec::new();
        }
        let mut effects = Vec::new();
        if matches!(self.phase, ActivityPhase::Active { .. }) && self.all_participants_dead() {
            self.fail_active(FailReason::PartyWiped, &mut effects);
        }
        effects
    }

    /// Updates a player's reported wanted level (`0..=6`).
    pub fn on_wanted_change(&mut self, player_id: u8, level: u8, _now_ms: u64) -> Vec<ActivityEffect> {
        if let Some(p) = self.participants.get_mut(&player_id) {
            p.wanted = level.min(MAX_WANTED_STARS);
        }
        if let Some(ActiveRuntime::WantedEscape { clear_hold_ms, .. }) = self.runtime.as_mut()
            && level > 0
        {
            *clear_hold_ms = 0;
        }
        Vec::new()
    }

    /// Handles a player or launcher activity command.
    pub fn on_command(
        &mut self,
        sender_id: u8,
        cmd: ActivityCommand,
        _now_ms: u64,
    ) -> Vec<ActivityEffect> {
        let mut effects = Vec::new();
        match cmd {
            ActivityCommand::Status => {
                effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
            }
            ActivityCommand::Start { template, auto_countdown } => {
                if !matches!(self.phase, ActivityPhase::Idle) || self.participants.is_empty() {
                    return effects;
                }
                if let ActivityTemplate::CheckpointRun(ref c) = template
                    && c.checkpoints.is_empty()
                {
                    return effects;
                }
                let id = template.id().to_owned();
                let title = template.title().to_owned();
                self.last_outcome = None;
                self.pending_template = Some(template);
                self.ready_players.clear();
                if sender_id != 0 && self.participants.contains_key(&sender_id) {
                    self.ready_players.insert(sender_id);
                }
                if auto_countdown || self.ready_players.len() >= self.participants.len() {
                    self.phase = ActivityPhase::Countdown {
                        activity_id: id,
                        title: title.clone(),
                        remaining_ms: self.countdown_ms,
                    };
                    effects.push(ActivityEffect::Announce {
                        text: format!("{title} starting soon"),
                    });
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                } else {
                    self.phase = ActivityPhase::Lobby {
                        activity_id: id,
                        title: title.clone(),
                        ready_players: self.ready_players.iter().copied().collect(),
                    };
                    effects.push(ActivityEffect::Announce {
                        text: format!("Lobby opened for {title}"),
                    });
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                }
            }
            ActivityCommand::Ready => {
                if matches!(self.phase, ActivityPhase::Lobby { .. })
                    && self.participants.contains_key(&sender_id)
                {
                    self.ready_players.insert(sender_id);
                    self.maybe_start_countdown_from_lobby(&mut effects);
                }
            }
            ActivityCommand::Cancel => match &self.phase {
                ActivityPhase::Lobby { .. } | ActivityPhase::Countdown { .. } => {
                    self.pending_template = None;
                    self.last_outcome = None;
                    self.ready_players.clear();
                    self.phase = ActivityPhase::Idle;
                    effects.push(ActivityEffect::Announce {
                        text: "Activity lobby cancelled".to_owned(),
                    });
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                }
                ActivityPhase::Active { .. } => {
                    self.fail_active(FailReason::Cancelled, &mut effects);
                }
                _ => {}
            },
        }
        effects
    }

    /// Advances timers and evaluates continuous objectives by `dt_ms`.
    pub fn tick(&mut self, dt_ms: u64, _now_ms: u64) -> Vec<ActivityEffect> {
        let mut effects = Vec::new();
        match &mut self.phase {
            ActivityPhase::Idle | ActivityPhase::Lobby { .. } => {}
            ActivityPhase::Countdown { remaining_ms, .. } => {
                *remaining_ms = remaining_ms.saturating_sub(dt_ms);
                if *remaining_ms == 0 {
                    self.activate_pending(&mut effects);
                }
            }
            ActivityPhase::Active { .. } => {
                if !self.any_in_cutscene() {
                    self.tick_active(dt_ms, &mut effects);
                }
            }
            ActivityPhase::Completed { .. } | ActivityPhase::Failed { .. } => {
                self.result_elapsed_ms += dt_ms;
                if self.result_elapsed_ms >= self.result_hold_ms {
                    self.result_elapsed_ms = 0;
                    if self.cooldown_ms == 0 {
                        self.last_outcome = None;
                        self.phase = ActivityPhase::Idle;
                    } else {
                        self.phase = ActivityPhase::Cooldown { remaining_ms: self.cooldown_ms };
                    }
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                }
            }
            ActivityPhase::Cooldown { remaining_ms } => {
                *remaining_ms = remaining_ms.saturating_sub(dt_ms);
                if *remaining_ms == 0 {
                    self.last_outcome = None;
                    self.phase = ActivityPhase::Idle;
                    effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                }
            }
        }
        effects
    }

    fn maybe_start_countdown_from_lobby(&mut self, effects: &mut Vec<ActivityEffect>) {
        if self.ready_players.len() >= self.participants.len() && !self.participants.is_empty() {
            if let Some(tpl) = &self.pending_template {
                let id = tpl.id().to_owned();
                let title = tpl.title().to_owned();
                self.phase = ActivityPhase::Countdown {
                    activity_id: id,
                    title: title.clone(),
                    remaining_ms: self.countdown_ms,
                };
                effects.push(ActivityEffect::Announce {
                    text: format!("All players ready! {title} starting"),
                });
                effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
            }
        } else if let ActivityPhase::Lobby { ready_players, .. } = &mut self.phase {
            *ready_players = self.ready_players.iter().copied().collect();
            effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
        }
    }

    fn activate_pending(&mut self, effects: &mut Vec<ActivityEffect>) {
        let Some(template) = self.pending_template.take() else {
            self.phase = ActivityPhase::Idle;
            return;
        };
        self.last_splits.clear();
        self.last_outcome = None;
        match template {
            ActivityTemplate::WantedEscape(cfg) => {
                let stars = cfg.target_stars.clamp(1, MAX_WANTED_STARS);
                for p in self.participants.values_mut() {
                    p.wanted = stars;
                }
                let objective = if cfg.min_survive_ms > 0 {
                    format!("SURVIVE {stars}-STAR HEAT ({}S)", cfg.min_survive_ms.div_ceil(1_000))
                } else {
                    "EVADE POLICE - LOSE ALL STARS".to_owned()
                };
                self.phase = ActivityPhase::Active {
                    activity_id: cfg.id.clone(),
                    title: cfg.title.clone(),
                    objective,
                    timer_ms: 0,
                    score: 0,
                    progress_pct: 0,
                };
                self.runtime = Some(ActiveRuntime::WantedEscape {
                    cfg,
                    elapsed_ms: 0,
                    clear_hold_ms: 0,
                    score: 0,
                });
                effects.push(ActivityEffect::SetPartyWanted { level: stars });
                effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
            }
            ActivityTemplate::CheckpointRun(cfg) => {
                let first = cfg.checkpoints[0].clone();
                let total = cfg.checkpoints.len();
                let objective = checkpoint_objective(0, total, &first.name);
                self.phase = ActivityPhase::Active {
                    activity_id: cfg.id.clone(),
                    title: cfg.title.clone(),
                    objective,
                    timer_ms: 0,
                    score: 0,
                    progress_pct: 0,
                };
                self.runtime = Some(ActiveRuntime::CheckpointRun {
                    cfg,
                    elapsed_ms: 0,
                    current_idx: 0,
                    arrived_this_cp: BTreeSet::new(),
                    first_for_cp: None,
                    splits: Vec::new(),
                    score: 0,
                });
                effects.push(ActivityEffect::SetSharedWaypoint {
                    active: true,
                    pos: first.pos,
                    label: first.name,
                });
                effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
                // Check in case players are already standing inside checkpoint 0.
                self.check_checkpoint_progress(effects);
            }
            ActivityTemplate::Holdout(cfg) => {
                let target_wanted = cfg.target_wanted.min(MAX_WANTED_STARS);
                let center = cfg.center;
                let zone_name = cfg.zone_name.clone();
                let rem = cfg.hold_duration_ms.div_ceil(1_000);
                let objective = format!("HOLD ZONE - WAVE 1 ({rem}S)");
                self.phase = ActivityPhase::Active {
                    activity_id: cfg.id.clone(),
                    title: cfg.title.clone(),
                    objective,
                    timer_ms: 0,
                    score: 0,
                    progress_pct: 0,
                };
                self.runtime = Some(ActiveRuntime::Holdout {
                    cfg,
                    elapsed_ms: 0,
                    held_ms: 0,
                    outside_ms: 0,
                    score: 0,
                });
                effects.push(ActivityEffect::SetSharedWaypoint {
                    active: true,
                    pos: center,
                    label: zone_name,
                });
                if target_wanted > 0 {
                    effects.push(ActivityEffect::SetPartyWanted { level: target_wanted });
                }
                effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
            }
        }
    }

    fn tick_active(&mut self, dt_ms: u64, effects: &mut Vec<ActivityEffect>) {
        if self.participants.is_empty() {
            self.fail_active(FailReason::AllPlayersDisconnected, effects);
            return;
        }
        if self.all_participants_dead() {
            self.fail_active(FailReason::PartyWiped, effects);
            return;
        }

        let all_clear = self.participants.values().all(|p| p.wanted == 0);
        let any_alive_in_zone = |center: [f32; 3], radius_m: f32| -> bool {
            self.participants.values().any(|p| {
                p.revive == ReviveKind::Alive
                    && p.pos.is_some_and(|pos| within_objective_3d(pos, center, radius_m, OBJECTIVE_MAX_DZ_M))
            })
        };

        enum Outcome {
            Continue,
            Complete { id: String, title: String, score: u32, elapsed_ms: u64, summary: String },
            Fail(FailReason),
        }

        let outcome = match self.runtime.as_mut() {
            Some(ActiveRuntime::WantedEscape { cfg, elapsed_ms, clear_hold_ms, score }) => {
                *elapsed_ms += dt_ms;
                if cfg.time_limit_ms > 0 && *elapsed_ms >= cfg.time_limit_ms {
                    Outcome::Fail(FailReason::TimeExpired)
                } else {
                    let survived = *elapsed_ms >= cfg.min_survive_ms;
                    if survived && all_clear {
                        *clear_hold_ms += dt_ms;
                    } else {
                        *clear_hold_ms = 0;
                    }
                    let surv_pct = ((*elapsed_ms).min(cfg.min_survive_ms) * 50)
                        .checked_div(cfg.min_survive_ms)
                        .unwrap_or(50);
                    let esc_pct = ((*clear_hold_ms).min(cfg.clear_hold_ms) * 50)
                        .checked_div(cfg.clear_hold_ms)
                        .unwrap_or(if survived && all_clear { 50 } else { 0 });
                    let progress_pct = (surv_pct + esc_pct).min(100) as u8;
                    *score = (*elapsed_ms / 1_000) as u32 * u32::from(cfg.target_stars) * 10;

                    if survived && *clear_hold_ms >= cfg.clear_hold_ms {
                        let bonus = 500 * u32::from(cfg.target_stars);
                        let final_score = *score + bonus;
                        Outcome::Complete {
                            id: cfg.id.clone(),
                            title: cfg.title.clone(),
                            score: final_score,
                            elapsed_ms: *elapsed_ms,
                            summary: format!("VICTORY! SCORE {final_score}"),
                        }
                    } else {
                        let objective = if !survived {
                            let rem = (cfg.min_survive_ms - *elapsed_ms).div_ceil(1_000);
                            format!("SURVIVE {}-STAR HEAT ({rem}S)", cfg.target_stars)
                        } else if all_clear {
                            let rem = (cfg.clear_hold_ms - *clear_hold_ms).div_ceil(1_000);
                            format!("CLEAR! HOLD 0 STARS ({rem}S)")
                        } else {
                            "EVADE POLICE - LOSE ALL STARS".to_owned()
                        };
                        if let ActivityPhase::Active {
                            objective: obj,
                            timer_ms,
                            score: sc,
                            progress_pct: pct,
                            ..
                        } = &mut self.phase
                        {
                            *obj = objective;
                            *timer_ms = *elapsed_ms;
                            *sc = *score;
                            *pct = progress_pct;
                        }
                        Outcome::Continue
                    }
                }
            }
            Some(ActiveRuntime::CheckpointRun { cfg, elapsed_ms, current_idx, score, .. }) => {
                *elapsed_ms += dt_ms;
                if cfg.time_limit_ms > 0 && *elapsed_ms >= cfg.time_limit_ms {
                    Outcome::Fail(FailReason::TimeExpired)
                } else {
                    let total = cfg.checkpoints.len().max(1);
                    let pct = ((*current_idx * 100) / total).min(100) as u8;
                    if let ActivityPhase::Active { timer_ms, score: sc, progress_pct, .. } = &mut self.phase {
                        *timer_ms = *elapsed_ms;
                        *sc = *score;
                        *progress_pct = pct;
                    }
                    Outcome::Continue
                }
            }
            Some(ActiveRuntime::Holdout { cfg, elapsed_ms, held_ms, outside_ms, score }) => {
                *elapsed_ms += dt_ms;
                if any_alive_in_zone(cfg.center, cfg.radius_m) {
                    *outside_ms = 0;
                    *held_ms = (*held_ms + dt_ms).min(cfg.hold_duration_ms);
                    *score = (*held_ms / 1_000) as u32 * 25;
                } else {
                    *outside_ms += dt_ms;
                    if *outside_ms >= cfg.leave_grace_ms {
                        // Abandoned the holdout area too long.
                        return self.fail_active(FailReason::AbandonedZone, effects);
                    }
                }
                let pct = (*held_ms * 100)
                    .checked_div(cfg.hold_duration_ms)
                    .map_or(100, |v| v.min(100) as u8);
                if *held_ms >= cfg.hold_duration_ms {
                    let final_score = *score + 1_000;
                    Outcome::Complete {
                        id: cfg.id.clone(),
                        title: cfg.title.clone(),
                        score: final_score,
                        elapsed_ms: *elapsed_ms,
                        summary: format!("VICTORY! SCORE {final_score}"),
                    }
                } else {
                    let rem = cfg.hold_duration_ms.saturating_sub(*held_ms).div_ceil(1_000);
                    let wave = holdout_wave(*held_ms, cfg.hold_duration_ms);
                    let obj_text = if *outside_ms > 0 {
                        let grace = cfg.leave_grace_ms.saturating_sub(*outside_ms).div_ceil(1_000);
                        format!("RETURN TO ZONE! ({grace}S)")
                    } else {
                        format!("HOLD ZONE - WAVE {wave} ({rem}S)")
                    };
                    if let ActivityPhase::Active {
                        objective,
                        timer_ms,
                        score: sc,
                        progress_pct,
                        ..
                    } = &mut self.phase
                    {
                        *objective = obj_text;
                        *timer_ms = *elapsed_ms;
                        *sc = *score;
                        *progress_pct = pct;
                    }
                    Outcome::Continue
                }
            }
            None => Outcome::Continue,
        };

        match outcome {
            Outcome::Continue => {}
            Outcome::Complete { id, title, score, elapsed_ms, summary } => {
                self.complete_active(id, title, score, elapsed_ms, summary, effects);
            }
            Outcome::Fail(reason) => {
                self.fail_active(reason, effects);
            }
        }
    }

    fn check_checkpoint_progress(&mut self, effects: &mut Vec<ActivityEffect>) {
        let participant_ids: Vec<u8> = self.participants.keys().copied().collect();
        if participant_ids.is_empty() {
            return;
        }

        let mut finish_data: Option<(String, String, u32, u64, String, Vec<CheckpointSplit>)> = None;
        let mut next_wp: Option<([f32; 3], String)> = None;

        if let Some(ActiveRuntime::CheckpointRun {
            cfg,
            elapsed_ms,
            current_idx,
            arrived_this_cp,
            first_for_cp,
            splits,
            score,
        }) = self.runtime.as_mut()
        {
            while *current_idx < cfg.checkpoints.len() {
                let cp = &cfg.checkpoints[*current_idx];
                for &pid in &participant_ids {
                    if let Some(p) = self.participants.get(&pid)
                        && p.revive == ReviveKind::Alive
                        && p.pos.is_some_and(|pos| within_objective_3d(pos, cp.pos, cp.radius_m, OBJECTIVE_MAX_DZ_M))
                        && arrived_this_cp.insert(pid)
                        && first_for_cp.is_none()
                    {
                        *first_for_cp = Some((pid, *elapsed_ms));
                    }
                }
                // Drop disconnected players from the arrival set.
                arrived_this_cp.retain(|pid| self.participants.contains_key(pid));

                let cp_done = match cfg.mode {
                    ArrivalMode::FirstArrival => !arrived_this_cp.is_empty(),
                    ArrivalMode::AllPlayers => participant_ids.iter().all(|pid| arrived_this_cp.contains(pid)),
                };
                if !cp_done {
                    break;
                }

                let (first_pid, first_ms) = first_for_cp.unwrap_or((participant_ids[0], *elapsed_ms));
                splits.push(CheckpointSplit {
                    checkpoint_idx: *current_idx,
                    first_player_id: first_pid,
                    first_arrival_ms: first_ms,
                    completed_ms: *elapsed_ms,
                });
                *score += 250;
                *current_idx += 1;
                arrived_this_cp.clear();
                *first_for_cp = None;

                if *current_idx >= cfg.checkpoints.len() {
                    let final_score = *score + 500;
                    let summary = format!("VICTORY! SCORE {final_score}");
                    finish_data = Some((
                        cfg.id.clone(),
                        cfg.title.clone(),
                        final_score,
                        *elapsed_ms,
                        summary,
                        splits.clone(),
                    ));
                    break;
                } else {
                    let next = &cfg.checkpoints[*current_idx];
                    let total = cfg.checkpoints.len();
                    let pct = ((*current_idx * 100) / total).min(100) as u8;
                    if let ActivityPhase::Active { objective, score: sc, progress_pct, .. } = &mut self.phase {
                        *objective = checkpoint_objective(*current_idx, total, &next.name);
                        *sc = *score;
                        *progress_pct = pct;
                    }
                    next_wp = Some((next.pos, next.name.clone()));
                }
            }
        }

        if let Some((id, title, score, elapsed_ms, summary, splits)) = finish_data {
            self.last_splits = splits;
            self.complete_active(id, title, score, elapsed_ms, summary, effects);
        } else if let Some((pos, label)) = next_wp {
            effects.push(ActivityEffect::SetSharedWaypoint { active: true, pos, label });
            effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
        }
    }

    fn all_participants_dead(&self) -> bool {
        !self.participants.is_empty()
            && self.participants.values().all(|p| p.revive == ReviveKind::Dead)
    }

    fn complete_active(
        &mut self,
        id: String,
        title: String,
        score: u32,
        elapsed_ms: u64,
        summary: String,
        effects: &mut Vec<ActivityEffect>,
    ) {
        let prev_best = self.best_times_ms.get(&id).copied();
        if prev_best.is_none_or(|best| elapsed_ms < best) {
            self.best_times_ms.insert(id.clone(), elapsed_ms);
        }
        let kind_code = self.runtime.as_ref().map_or(0, ActiveRuntime::kind_code);
        let had_wp = matches!(
            self.runtime,
            Some(ActiveRuntime::CheckpointRun { .. } | ActiveRuntime::Holdout { .. })
        );
        self.runtime = None;
        self.result_elapsed_ms = 0;
        self.last_outcome = Some(LastOutcome {
            kind_code,
            activity_id: id.clone(),
            title: title.clone(),
            score,
            progress_pct: 100,
            fail_reason: 0,
            headline: summary.clone(),
        });
        self.phase = ActivityPhase::Completed {
            activity_id: id,
            title: title.clone(),
            score,
            elapsed_ms,
            summary: summary.clone(),
        };
        if had_wp {
            effects.push(ActivityEffect::SetSharedWaypoint {
                active: false,
                pos: [0.0; 3],
                label: String::new(),
            });
        }
        effects.push(ActivityEffect::Announce {
            text: format!("{title} completed! {summary}"),
        });
        effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
    }

    fn fail_active(&mut self, reason: FailReason, effects: &mut Vec<ActivityEffect>) {
        let kind_code = self.runtime.as_ref().map_or(0, ActiveRuntime::kind_code);
        let (id, title, elapsed_ms, had_wp) = match &self.runtime {
            Some(ActiveRuntime::WantedEscape { cfg, elapsed_ms, .. }) => {
                (cfg.id.clone(), cfg.title.clone(), *elapsed_ms, false)
            }
            Some(ActiveRuntime::CheckpointRun { cfg, elapsed_ms, .. }) => {
                (cfg.id.clone(), cfg.title.clone(), *elapsed_ms, true)
            }
            Some(ActiveRuntime::Holdout { cfg, elapsed_ms, .. }) => {
                (cfg.id.clone(), cfg.title.clone(), *elapsed_ms, true)
            }
            None => (String::new(), String::new(), 0, false),
        };
        self.runtime = None;
        self.result_elapsed_ms = 0;
        let headline = format!("FAILED - {}", reason.label());
        self.last_outcome = Some(LastOutcome {
            kind_code,
            activity_id: id.clone(),
            title: title.clone(),
            score: 0,
            progress_pct: 0,
            fail_reason: reason as u8,
            headline,
        });
        self.phase = ActivityPhase::Failed {
            activity_id: id,
            title: title.clone(),
            reason,
            elapsed_ms,
        };
        if had_wp {
            effects.push(ActivityEffect::SetSharedWaypoint {
                active: false,
                pos: [0.0; 3],
                label: String::new(),
            });
        }
        effects.push(ActivityEffect::Announce {
            text: format!("{title} failed: {}", reason.label()),
        });
        effects.push(ActivityEffect::BroadcastSnapshot(self.snapshot()));
    }
}

fn holdout_wave(held_ms: u64, total_ms: u64) -> u64 {
    const WAVES: u64 = 3;
    ((held_ms.saturating_mul(WAVES)) / total_ms.max(1)).min(WAVES - 1) + 1
}

fn checkpoint_objective(idx: usize, total: usize, name: &str) -> String {
    let cleaned = ascii_clean_upper(name, 20);
    let short = cleaned.strip_prefix("CHECKPOINT ").unwrap_or(&cleaned).trim();
    if short.is_empty() {
        format!("CHECKPOINT {}/{total}", idx + 1)
    } else {
        format!("CHECKPOINT {}/{total} - {short}", idx + 1)
    }
}

fn ascii_clean_upper(s: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_len));
    let mut prev_space = true;
    for ch in s.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, ':' | '%' | '/' | '-' | '!' | '.' | '+' | '*' | '[' | ']' | '(' | ')') {
            out.push(ch.to_ascii_uppercase());
            prev_space = false;
        } else if ch.is_whitespace() && !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Returns `true` when `pos` is inside horizontal `radius_xy_m` AND within vertical
/// height band `|dz| <= max_dz_m` of `target` (rejecting false multi-floor triggers).
pub fn within_objective_3d(pos: [f32; 3], target: [f32; 3], radius_xy_m: f32, max_dz_m: f32) -> bool {
    pos.iter().chain(&target).all(|c| c.is_finite())
        && dist_xy(pos, target) <= radius_xy_m
        && (pos[2] - target[2]).abs() <= max_dz_m
}

fn dist_xy(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}

#[cfg(test)]
fn write_str(out: &mut Vec<u8>, s: &str, max_bytes: usize) {
    let mut cut = s.len().min(max_bytes);
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let bytes = &s.as_bytes()[..cut];
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
}

#[cfg(test)]
fn read_str(buf: &[u8], pos: &mut usize) -> Result<String, &'static str> {
    if *pos >= buf.len() {
        return Err("truncated string len");
    }
    let len = usize::from(buf[*pos]);
    *pos += 1;
    let end = pos.checked_add(len).ok_or("overflow")?;
    if end > buf.len() {
        return Err("truncated string body");
    }
    let s = std::str::from_utf8(&buf[*pos..end]).map_err(|_| "invalid utf8")?;
    *pos = end;
    Ok(s.to_owned())
}

#[cfg(test)]
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_checkpoints(mode: ArrivalMode) -> CheckpointRunConfig {
        CheckpointRunConfig {
            id: "harbor_convoy".to_owned(),
            title: "Harbor Convoy Run".to_owned(),
            checkpoints: vec![
                Checkpoint { name: "Pier Gate".to_owned(), pos: [100.0, 0.0, 0.0], radius_m: 15.0 },
                Checkpoint { name: "Bridge Span".to_owned(), pos: [300.0, 0.0, 0.0], radius_m: 15.0 },
                Checkpoint { name: "Depot Yard".to_owned(), pos: [500.0, 0.0, 0.0], radius_m: 20.0 },
            ],
            mode,
            time_limit_ms: 120_000,
        }
    }

    fn sample_holdout() -> HoldoutConfig {
        HoldoutConfig {
            id: "warehouse_defense".to_owned(),
            title: "Warehouse Holdout".to_owned(),
            zone_name: "North Warehouse".to_owned(),
            center: [50.0, 50.0, 0.0],
            radius_m: 25.0,
            hold_duration_ms: 10_000,
            leave_grace_ms: 5_000,
            target_wanted: 2,
        }
    }

    #[test]
    fn full_lifecycle_idle_lobby_countdown_active_completed_cooldown_idle() {
        let mut eng = ActivityEngine::new(3_000, 4_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");
        assert_eq!(*eng.phase(), ActivityPhase::Idle);

        let tpl = ActivityTemplate::Holdout(sample_holdout());
        let fx = eng.on_command(1, ActivityCommand::Start { template: tpl, auto_countdown: false }, 0);
        assert!(matches!(eng.phase(), ActivityPhase::Lobby { ready_players, .. } if ready_players == &vec![1]));
        assert!(!fx.is_empty());

        // Player 2 readies -> transitions to Countdown.
        eng.on_command(2, ActivityCommand::Ready, 500);
        assert!(matches!(eng.phase(), ActivityPhase::Countdown { remaining_ms: 3_000, .. }));

        // Countdown finishes -> Active, sets waypoint & wanted level.
        let fx = eng.tick(3_000, 3_500);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));
        assert!(fx.iter().any(|e| matches!(e, ActivityEffect::SetSharedWaypoint { active: true, .. })));
        assert!(fx.iter().any(|e| matches!(e, ActivityEffect::SetPartyWanted { level: 2 })));

        // Stand inside zone for 10 s -> Completed.
        eng.on_player_pos(1, [50.0, 50.0, 0.0], 3_500);
        eng.tick(5_000, 8_500);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 50, .. }));
        let fx_done = eng.tick(5_000, 13_500);
        assert!(matches!(eng.phase(), ActivityPhase::Completed { .. }));
        assert!(fx_done.iter().any(|e| matches!(e, ActivityEffect::SetSharedWaypoint { active: false, .. })));

        // Result banner holds 2 s -> Cooldown (4 s) -> Idle.
        eng.tick(2_000, 15_500);
        assert!(matches!(eng.phase(), ActivityPhase::Cooldown { remaining_ms: 4_000 }));
        eng.tick(4_000, 19_500);
        assert_eq!(*eng.phase(), ActivityPhase::Idle);
    }

    #[test]
    fn wanted_escape_raises_wanted_and_wins_after_5s_continuous_clear() {
        let mut eng = ActivityEngine::new(1_000, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");
        let cfg = WantedEscapeConfig {
            id: "escape_3".to_owned(),
            title: "3-Star Escape".to_owned(),
            target_stars: 3,
            min_survive_ms: 10_000,
            clear_hold_ms: 5_000,
            time_limit_ms: 60_000,
        };
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::WantedEscape(cfg), auto_countdown: true }, 0);
        let fx = eng.tick(1_000, 1_000);
        assert!(fx.contains(&ActivityEffect::SetPartyWanted { level: 3 }));

        // Survive 10 s while wanted.
        eng.tick(10_000, 11_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 50, .. }));

        // Player 1 clears wanted, Player 2 still wanted -> does NOT advance clear timer.
        eng.on_wanted_change(1, 0, 11_000);
        eng.tick(6_000, 17_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 50, .. }));

        // Both clear for 3 s, then Player 2 gets spotted again -> clear hold resets!
        eng.on_wanted_change(2, 0, 17_000);
        eng.tick(3_000, 20_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 80, .. }));
        eng.on_wanted_change(2, 1, 20_000);
        eng.tick(1_000, 21_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 50, .. }));

        // Both clear continuously for 5 s -> Completed!
        eng.on_wanted_change(2, 0, 21_000);
        eng.tick(4_900, 25_900);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));
        eng.tick(100, 26_000);
        assert!(matches!(eng.phase(), ActivityPhase::Completed { .. }));
        assert_eq!(eng.best_time_ms("escape_3"), Some(25_000));
    }

    #[test]
    fn wanted_escape_fails_on_time_limit_expiry() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        let cfg = WantedEscapeConfig {
            id: "escape_timed".to_owned(),
            title: "Timed Escape".to_owned(),
            target_stars: 4,
            min_survive_ms: 0,
            clear_hold_ms: 5_000,
            time_limit_ms: 15_000,
        };
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::WantedEscape(cfg), auto_countdown: true }, 0);
        eng.tick(0, 0);
        eng.tick(15_000, 15_000);
        assert!(matches!(eng.phase(), ActivityPhase::Failed { reason: FailReason::TimeExpired, .. }));
    }

    #[test]
    fn checkpoint_run_first_arrival_tracks_splits_and_best_times() {
        let mut eng = ActivityEngine::new(0, 0);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");

        let tpl = ActivityTemplate::CheckpointRun(sample_checkpoints(ArrivalMode::FirstArrival));
        eng.on_command(1, ActivityCommand::Start { template: tpl.clone(), auto_countdown: true }, 0);
        eng.tick(0, 0);

        // Alpha hits CP 0 at t=4s.
        eng.tick(4_000, 4_000);
        let fx = eng.on_player_pos(1, [102.0, 3.0, 0.0], 4_000);
        assert!(fx.iter().any(|e| matches!(e, ActivityEffect::SetSharedWaypoint { active: true, label, .. } if label == "Bridge Span")));

        // Bravo hits CP 1 at t=9s.
        eng.tick(5_000, 9_000);
        let fx2 = eng.on_player_pos(2, [298.0, 0.0, 0.0], 9_000);
        assert!(fx2.iter().any(|e| matches!(e, ActivityEffect::SetSharedWaypoint { active: true, label, .. } if label == "Depot Yard")));

        // Alpha hits final CP 2 at t=15s -> Completed with 3 splits and best time 15000 ms!
        eng.tick(6_000, 15_000);
        eng.on_player_pos(1, [500.0, 5.0, 0.0], 15_000);
        assert!(matches!(eng.phase(), ActivityPhase::Completed { elapsed_ms: 15_000, .. }));
        assert_eq!(eng.last_splits().len(), 3);
        assert_eq!(eng.last_splits()[0].first_player_id, 1);
        assert_eq!(eng.last_splits()[1].first_player_id, 2);
        assert_eq!(eng.best_time_ms("harbor_convoy"), Some(15_000));

        // Return to idle and run faster (10 s) -> best time updates!
        eng.tick(2_000, 17_000);
        assert_eq!(*eng.phase(), ActivityPhase::Idle);
        eng.on_player_pos(1, [0.0, 0.0, 0.0], 17_000);
        eng.on_player_pos(2, [0.0, 0.0, 0.0], 17_000);
        eng.on_command(1, ActivityCommand::Start { template: tpl, auto_countdown: true }, 17_000);
        eng.tick(0, 17_000);
        eng.tick(3_000, 20_000);
        eng.on_player_pos(1, [100.0, 0.0, 0.0], 20_000);
        eng.tick(3_000, 23_000);
        eng.on_player_pos(1, [300.0, 0.0, 0.0], 23_000);
        eng.tick(4_000, 27_000);
        eng.on_player_pos(1, [500.0, 0.0, 0.0], 27_000);
        assert_eq!(eng.best_time_ms("harbor_convoy"), Some(10_000));
    }

    #[test]
    fn checkpoint_run_all_players_mode_waits_for_every_participant() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");

        let mut cfg = sample_checkpoints(ArrivalMode::AllPlayers);
        cfg.checkpoints.truncate(2);
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::CheckpointRun(cfg), auto_countdown: true }, 0);
        eng.tick(0, 0);

        // Alpha arrives at CP 0 -> still waiting for Bravo.
        eng.tick(2_000, 2_000);
        eng.on_player_pos(1, [100.0, 0.0, 0.0], 2_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 0, .. }));

        // Bravo arrives at CP 0 -> advances to CP 1 (50%).
        eng.tick(3_000, 5_000);
        eng.on_player_pos(2, [105.0, 0.0, 0.0], 5_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { progress_pct: 50, .. }));
    }

    #[test]
    fn holdout_survives_single_downed_or_dead_player_and_fails_only_on_full_party_wipe() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 0);
        eng.tick(0, 0);
        eng.on_player_pos(1, [50.0, 50.0, 0.0], 0);
        eng.on_player_pos(2, [52.0, 50.0, 0.0], 0);

        // Alpha is Downed -> activity stays Active (Bravo is still defending & can revive).
        eng.on_player_revive(1, ReviveKind::Downed, 1_000);
        eng.tick(2_000, 3_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));

        // Alpha bleeds out to Dead, Bravo is still Alive -> STILL Active!
        eng.on_player_revive(1, ReviveKind::Dead, 3_000);
        eng.tick(2_000, 5_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));

        // Bravo is Downed (not yet Dead) -> STILL Active!
        eng.on_player_revive(2, ReviveKind::Downed, 5_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));

        // Bravo also bleeds out to Dead while Alpha is Dead -> PartyWiped!
        eng.on_player_revive(2, ReviveKind::Dead, 6_000);
        assert!(matches!(eng.phase(), ActivityPhase::Failed { reason: FailReason::PartyWiped, .. }));
    }

    #[test]
    fn holdout_fails_when_zone_abandoned_past_grace_period() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 0);
        eng.tick(0, 0);

        // Step inside for 3 s, then leave for 4 s (< 5 s grace), then return -> grace resets!
        eng.on_player_pos(1, [50.0, 50.0, 0.0], 0);
        eng.tick(3_000, 3_000);
        eng.on_player_pos(1, [200.0, 200.0, 0.0], 3_000);
        eng.tick(4_000, 7_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));
        eng.on_player_pos(1, [50.0, 50.0, 0.0], 7_000);
        eng.tick(1_000, 8_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));

        // Now leave for full 5 s grace -> AbandonedZone failure!
        eng.on_player_pos(1, [200.0, 200.0, 0.0], 8_000);
        eng.tick(5_000, 13_000);
        assert!(matches!(eng.phase(), ActivityPhase::Failed { reason: FailReason::AbandonedZone, .. }));
    }

    #[test]
    fn mid_activity_disconnect_unblocks_all_players_checkpoint_and_fails_when_empty() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");

        let mut cfg = sample_checkpoints(ArrivalMode::AllPlayers);
        cfg.checkpoints.truncate(1);
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::CheckpointRun(cfg), auto_countdown: true }, 0);
        eng.tick(0, 0);

        // Alpha reaches the only checkpoint, waiting on Bravo.
        eng.tick(3_000, 3_000);
        eng.on_player_pos(1, [100.0, 0.0, 0.0], 3_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));

        // Bravo disconnects mid-activity -> Alpha's arrival now satisfies AllPlayers -> Completed!
        eng.on_player_leave(2, 3_500);
        assert!(matches!(eng.phase(), ActivityPhase::Completed { .. }));

        // Start another activity with only Alpha, then Alpha disconnects -> AllPlayersDisconnected.
        eng.tick(2_000, 5_500);
        eng.tick(1_000, 6_500);
        assert_eq!(*eng.phase(), ActivityPhase::Idle);
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 6_500);
        eng.tick(0, 6_500);
        eng.on_player_leave(1, 7_000);
        assert!(matches!(eng.phase(), ActivityPhase::Failed { reason: FailReason::AllPlayersDisconnected, .. }));
    }

    #[test]
    fn disconnect_of_last_alive_player_triggers_party_wipe() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 0);
        eng.tick(0, 0);

        eng.on_player_revive(1, ReviveKind::Dead, 1_000);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));
        // Bravo (the only alive teammate) disconnects -> only dead Alpha remains -> PartyWiped!
        eng.on_player_leave(2, 2_000);
        assert!(matches!(eng.phase(), ActivityPhase::Failed { reason: FailReason::PartyWiped, .. }));
    }

    #[test]
    fn cancel_command_works_in_lobby_and_active_phases() {
        let mut eng = ActivityEngine::new(2_000, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_player_join(2, "Bravo");

        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: false }, 0);
        assert!(matches!(eng.phase(), ActivityPhase::Lobby { .. }));
        eng.on_command(1, ActivityCommand::Cancel, 100);
        assert_eq!(*eng.phase(), ActivityPhase::Idle);

        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 200);
        eng.tick(2_000, 2_200);
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));
        let fx = eng.on_command(2, ActivityCommand::Cancel, 2_500);
        assert!(matches!(eng.phase(), ActivityPhase::Failed { reason: FailReason::Cancelled, .. }));
        assert!(fx.iter().any(|e| matches!(e, ActivityEffect::SetSharedWaypoint { active: false, .. })));
    }

    #[test]
    fn snapshot_binary_and_json_serialization_roundtrips_cleanly() {
        let mut eng = ActivityEngine::new(0, 1_000);
        eng.on_player_join(1, "Alpha");
        eng.on_command(
            1,
            ActivityCommand::Start {
                template: ActivityTemplate::WantedEscape(WantedEscapeConfig::preset_heat_escape(4)),
                auto_countdown: true,
            },
            0,
        );
        eng.tick(0, 0);
        eng.tick(5_000, 5_000);

        let snap = eng.snapshot();
        let wire = snap.encode();
        assert!(wire.len() <= 300, "snapshot wire payload must be compact ({} B)", wire.len());
        let decoded = ActivitySnapshot::decode(&wire).expect("valid snapshot decode");
        assert_eq!(decoded, snap);

        let json = snap.to_json();
        assert!(json.contains("\"phase_code\":3"));
        assert!(json.contains("\"id\":\"wanted_escape_4s\""));
        assert!(json.contains("\"participants\":1"));
    }

    #[test]
    fn empty_checkpoints_or_start_during_cooldown_are_safely_ignored() {
        let mut eng = ActivityEngine::new(0, 5_000);
        eng.on_player_join(1, "Alpha");
        let empty_cp = CheckpointRunConfig {
            id: "bad".to_owned(),
            title: "Bad".to_owned(),
            checkpoints: Vec::new(),
            mode: ArrivalMode::FirstArrival,
            time_limit_ms: 0,
        };
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::CheckpointRun(empty_cp), auto_countdown: true }, 0);
        assert_eq!(*eng.phase(), ActivityPhase::Idle);

        // Enter cooldown via cancel and verify Start is rejected until Idle.
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 0);
        eng.tick(0, 0);
        eng.on_command(1, ActivityCommand::Cancel, 100);
        eng.tick(2_000, 2_100);
        assert!(matches!(eng.phase(), ActivityPhase::Cooldown { .. }));
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 2_200);
        assert!(matches!(eng.phase(), ActivityPhase::Cooldown { .. }));
    }

    #[test]
    fn labels_are_crisp_ascii_and_outcome_persists_during_cooldown() {
        let mut eng = ActivityEngine::new(0, 6_000);
        eng.on_player_join(1, "Alpha");

        // 1. CheckpointRun labels & victory cooldown retention.
        let cp_tpl = ActivityTemplate::CheckpointRun(sample_checkpoints(ArrivalMode::FirstArrival));
        eng.on_command(1, ActivityCommand::Start { template: cp_tpl, auto_countdown: true }, 0);
        eng.tick(0, 0);
        let s0 = eng.snapshot();
        assert_eq!(s0.objective, "CHECKPOINT 1/3 - PIER GATE");
        assert!(s0.objective.is_ascii());

        eng.on_player_pos(1, [100.0, 0.0, 0.0], 1_000);
        assert_eq!(eng.snapshot().objective, "CHECKPOINT 2/3 - BRIDGE SPAN");
        eng.on_player_pos(1, [300.0, 0.0, 0.0], 2_000);
        assert_eq!(eng.snapshot().objective, "CHECKPOINT 3/3 - DEPOT YARD");
        eng.on_player_pos(1, [500.0, 0.0, 0.0], 3_000);

        let win_snap = eng.snapshot();
        assert_eq!(win_snap.phase_code, 4);
        assert_eq!(win_snap.kind_code, 2);
        assert!(win_snap.objective.starts_with("VICTORY!"));
        assert!(format!("{}: {}", win_snap.title, win_snap.objective).len() < 64);

        // Advance into Cooldown -> victory label, score, and kind_code stay visible!
        eng.tick(2_000, 5_000);
        assert!(matches!(eng.phase(), ActivityPhase::Cooldown { .. }));
        let cd_snap = eng.snapshot();
        assert_eq!(cd_snap.phase_code, 6);
        assert_eq!(cd_snap.kind_code, 2);
        assert_eq!(cd_snap.score, win_snap.score);
        assert_eq!(cd_snap.progress_pct, 100);
        assert!(cd_snap.objective.starts_with("VICTORY!"));
        assert!(format!("{}: {}", cd_snap.title, cd_snap.objective).len() < 64);

        // Cooldown expires -> clean Idle reset.
        eng.tick(6_000, 11_000);
        let idle_snap = eng.snapshot();
        assert_eq!(idle_snap.phase_code, 0);
        assert_eq!(idle_snap.kind_code, 0);
        assert_eq!(idle_snap.score, 0);

        // 2. Holdout wave progression & failure cooldown retention.
        eng.on_command(1, ActivityCommand::Start { template: ActivityTemplate::Holdout(sample_holdout()), auto_countdown: true }, 12_000);
        eng.tick(0, 12_000);
        eng.on_player_pos(1, [50.0, 50.0, 0.0], 12_000);
        eng.tick(4_000, 16_000);
        let hold_snap = eng.snapshot();
        assert!(hold_snap.objective.starts_with("HOLD ZONE - WAVE 2"));

        eng.on_player_pos(1, [200.0, 200.0, 0.0], 16_000);
        eng.tick(1_000, 17_000);
        assert!(eng.snapshot().objective.starts_with("RETURN TO ZONE!"));

        // Abandon zone -> Failed -> Cooldown retains FAILED headline and fail_reason.
        eng.tick(4_000, 21_000);
        let fail_snap = eng.snapshot();
        assert_eq!(fail_snap.phase_code, 5);
        assert_eq!(fail_snap.kind_code, 3);
        assert!(fail_snap.objective.starts_with("FAILED - ZONE ABANDONED"));

        eng.tick(2_000, 23_000);
        let fail_cd = eng.snapshot();
        assert_eq!(fail_cd.phase_code, 6);
        assert_eq!(fail_cd.kind_code, 3);
        assert_eq!(fail_cd.fail_reason, FailReason::AbandonedZone as u8);
        assert!(fail_cd.objective.starts_with("FAILED - ZONE ABANDONED"));
    }

    #[test]
    fn objective_height_guard_rejects_wrong_floor_and_cutscene_pauses_active_timers() {
        let mut eng = ActivityEngine::new(0, 0);
        eng.on_player_join(1, "Host");
        eng.on_player_join(2, "Guest");
        eng.on_command(
            1,
            ActivityCommand::Start { template: ActivityTemplate::CheckpointRun(sample_checkpoints(ArrivalMode::FirstArrival)), auto_countdown: true },
            0,
        );
        eng.tick(0, 0);

        // Standing directly over Checkpoint 1 (100, 0, 0) on a higher floor (z = 12 m -> |dz| > 5 m) must NOT trigger!
        eng.on_player_pos(1, [100.0, 0.0, 12.0], 1_000);
        assert_eq!(eng.snapshot().progress_pct, 0, "wrong floor (|dz|=12m) must not trigger checkpoint");

        // Moving onto the matching floor (z = 4.5 m -> |dz| <= 5 m) triggers Checkpoint 1 cleanly.
        eng.on_player_pos(1, [100.0, 0.0, 4.5], 1_500);
        assert!(eng.snapshot().progress_pct > 0, "matching floor (|dz|=4.5m) must advance checkpoint");

        // Cutscene viewer pauses active timer completely, preventing timeout until viewer exits or leaves.
        let before = eng.snapshot().timer_ms;
        eng.on_player_cutscene(2, true);
        assert!(eng.any_in_cutscene());
        eng.tick(300_000, 302_000);
        assert_eq!(eng.snapshot().timer_ms, before, "active timer must stay paused during cutscene");
        assert!(matches!(eng.phase(), ActivityPhase::Active { .. }));

        // Viewer disconnecting clears cutscene pause cleanly so timer resumes.
        eng.on_player_leave(2, 303_000);
        assert!(!eng.any_in_cutscene());
        eng.tick(2_000, 305_000);
        assert_eq!(eng.snapshot().timer_ms, before + 2_000);
    }
}
