//! Beta.1 Option B authoritative co-op story protocol types.
//!
//! Pure data definitions and strict structural validation shared between
//! `coop-proto` (wire v26), `coop-server`, and `coop-client`.
//! Contains zero currency/balance/reward fields and zero mission-specific hardcoding.

use crate::MAX_COORD;

/// Bitmask of auxiliary authoritative story state flags carried on [`StoryState`].
pub mod story_flag {
    /// Host explicitly confirmed a checkpoint retry while in [`super::StoryPhase::PendingOutcome`];
    /// the next `IN_MISSION` rising edge resumes the same `mission_seq` at the bumped `attempt_seq`.
    pub const RETRY_ARMED: u8 = 1 << 0;
    /// Live authoritative `Primary` host is currently connected (`host_id != 0`).
    pub const HOST_CONNECTED: u8 = 1 << 1;
    /// All known valid flag bits.
    pub const KNOWN: u8 = RETRY_ARMED | HOST_CONNECTED;
}

/// Authoritative story mission phase (identical discriminants in `coop-ipc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum StoryPhase {
    #[default]
    Idle = 0,
    Active = 1,
    Cutscene = 2,
    Paused = 3,
    PendingOutcome = 4,
}

impl StoryPhase {
    pub fn from_u8(v: u8) -> Option<StoryPhase> {
        match v {
            0 => Some(StoryPhase::Idle),
            1 => Some(StoryPhase::Active),
            2 => Some(StoryPhase::Cutscene),
            3 => Some(StoryPhase::Paused),
            4 => Some(StoryPhase::PendingOutcome),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StoryPhase::Idle => "Idle",
            StoryPhase::Active => "Active",
            StoryPhase::Cutscene => "Cutscene",
            StoryPhase::Paused => "Paused",
            StoryPhase::PendingOutcome => "PendingOutcome",
        }
    }

    /// Whether the live authoritative Primary host is currently inside a story mission (`IN_MISSION == 1`).
    pub fn is_live_mission(self) -> bool {
        matches!(self, StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused)
    }
}

/// Manually confirmed (or host-disconnect) story mission outcome (identical discriminants in `coop-ipc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum StoryOutcome {
    #[default]
    None = 0,
    Completed = 1,
    Abandoned = 2,
    HostLeft = 3,
}

impl StoryOutcome {
    pub fn from_u8(v: u8) -> Option<StoryOutcome> {
        match v {
            0 => Some(StoryOutcome::None),
            1 => Some(StoryOutcome::Completed),
            2 => Some(StoryOutcome::Abandoned),
            3 => Some(StoryOutcome::HostLeft),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StoryOutcome::None => "None",
            StoryOutcome::Completed => "Completed",
            StoryOutcome::Abandoned => "Abandoned",
            StoryOutcome::HostLeft => "HostLeft",
        }
    }
}

/// Explicit Primary host F1 actions sent over the reliable channel (identical discriminants in `coop-ipc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StoryAction {
    ConfirmRetry = 1,
    ConfirmAbandon = 2,
    ConfirmComplete = 3,
    SetObjective = 4,
    ClearObjective = 5,
}

impl StoryAction {
    pub fn from_u8(v: u8) -> Option<StoryAction> {
        match v {
            1 => Some(StoryAction::ConfirmRetry),
            2 => Some(StoryAction::ConfirmAbandon),
            3 => Some(StoryAction::ConfirmComplete),
            4 => Some(StoryAction::SetObjective),
            5 => Some(StoryAction::ClearObjective),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StoryAction::ConfirmRetry => "ConfirmRetry",
            StoryAction::ConfirmAbandon => "ConfirmAbandon",
            StoryAction::ConfirmComplete => "ConfirmComplete",
            StoryAction::SetObjective => "SetObjective",
            StoryAction::ClearObjective => "ClearObjective",
        }
    }
}

/// Reliable Host client -> server explicit F1 story confirmation or objective command.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoryCmd {
    pub action: StoryAction,
    pub session_id: u32,
    pub mission_seq: u32,
    pub attempt_seq: u32,
    pub expected_revision: u32,
    pub cmd_seq: u32,
    pub objective_pos: Option<[f32; 3]>,
}

impl StoryCmd {
    pub fn is_well_formed(&self) -> bool {
        if self.session_id == 0
            || self.mission_seq == 0
            || self.attempt_seq == 0
            || self.expected_revision == 0
            || self.cmd_seq == 0
        {
            return false;
        }
        match (self.action, self.objective_pos) {
            (StoryAction::SetObjective, Some(pos)) => {
                pos.iter().all(|c| c.is_finite() && c.abs() <= MAX_COORD)
            }
            (StoryAction::SetObjective, None) => false,
            (_, None) => true,
            (_, Some(_)) => false,
        }
    }
}

/// Reliable Server -> all clients authoritative story mission state snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoryState {
    pub host_id: u8,
    pub phase: StoryPhase,
    pub last_outcome: StoryOutcome,
    pub flags: u8,
    pub session_id: u32,
    pub mission_seq: u32,
    pub attempt_seq: u32,
    pub revision: u32,
    pub last_outcome_mission_seq: u32,
    pub last_outcome_attempt_seq: u32,
    pub objective_pos: Option<[f32; 3]>,
}

impl StoryState {
    /// Initial disconnected/idle state for a new server session (`session_id` and `revision` are non-zero).
    pub fn idle(session_id: u32) -> StoryState {
        StoryState {
            host_id: 0,
            phase: StoryPhase::Idle,
            last_outcome: StoryOutcome::None,
            flags: 0,
            session_id: session_id.max(1),
            mission_seq: 0,
            attempt_seq: 0,
            revision: 1,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: None,
        }
    }

    /// Verifies every cross-field structural invariant before accepting from the wire.
    pub fn is_well_formed(&self) -> bool {
        if self.session_id == 0 || self.revision == 0 || self.flags & !story_flag::KNOWN != 0 {
            return false;
        }
        let host_connected = self.flags & story_flag::HOST_CONNECTED != 0;
        if (self.host_id != 0) != host_connected {
            return false;
        }
        let retry_armed = self.flags & story_flag::RETRY_ARMED != 0;
        match self.phase {
            StoryPhase::Idle => {
                if self.mission_seq != 0 || self.attempt_seq != 0 || self.objective_pos.is_some() || retry_armed {
                    return false;
                }
            }
            StoryPhase::PendingOutcome => {
                if self.host_id == 0 || self.mission_seq == 0 || self.attempt_seq == 0 || self.objective_pos.is_some() {
                    return false;
                }
            }
            StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused => {
                if self.host_id == 0 || self.mission_seq == 0 || self.attempt_seq == 0 || retry_armed {
                    return false;
                }
            }
        }
        match self.last_outcome {
            StoryOutcome::None => {
                if self.last_outcome_mission_seq != 0 || self.last_outcome_attempt_seq != 0 {
                    return false;
                }
            }
            StoryOutcome::Completed | StoryOutcome::Abandoned | StoryOutcome::HostLeft => {
                if self.last_outcome_mission_seq == 0 || self.last_outcome_attempt_seq == 0 {
                    return false;
                }
            }
        }
        if let Some(pos) = self.objective_pos
            && pos.iter().any(|c| !c.is_finite() || c.abs() > MAX_COORD)
        {
            return false;
        }
        true
    }
}
