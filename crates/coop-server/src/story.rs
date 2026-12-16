//! Pure, deterministic server-authoritative story mission state machine (Beta.1 Option B).
//!
//! Enforces every safety invariant from `qa/STORY_CONTRACT.md`:
//! - Only the live `Primary` host may drive mission phases or submit explicit F1 commands.
//! - Falling `pflag::IN_MISSION` (`1 -> 0`) transitions strictly to `StoryPhase::PendingOutcome`
//!   and NEVER infers victory.
//! - Every command is bound by `(session_id, mission_seq, attempt_seq, expected_revision)` CAS
//!   and wrap-aware per-run `cmd_seq` (`seq_gt`), preventing double-click retries and stale-attempt
//!   mutations.
//! - Zero timestamps / wall-clock bets, zero cash/balance/reward state, and zero per-mission hardcoding.

use std::collections::BTreeSet;

use coop_proto::reliable::seq_gt;
use coop_proto::{
    PLACEHOLDER_MODEL_KEY, Protagonist, StoryAction, StoryCmd, StoryOutcome, StoryPhase, StoryState, pflag, story_flag,
};

/// Horizontal deduplication threshold (m) for repeated `SetObjective` coordinates.
pub const STORY_OBJECTIVE_DEDUP_XY_M: f32 = 1.0;
/// Maximum vertical difference (m) for objective deduplication and 3D proximity checks.
pub const STORY_OBJECTIVE_MAX_DZ_M: f32 = 5.0;

/// Returns `true` when two 3D story objective positions represent the same floor & spot
/// (`dist_xy < 1.0 m` and `|dz| <= 5.0 m`); targets separated vertically by `> 5 m` are distinct.
pub fn same_objective_3d(a: [f32; 3], b: [f32; 3]) -> bool {
    a.iter().chain(&b).all(|c| c.is_finite())
        && (a[0] - b[0]).hypot(a[1] - b[1]) < STORY_OBJECTIVE_DEDUP_XY_M
        && (a[2] - b[2]).abs() <= STORY_OBJECTIVE_MAX_DZ_M
}

/// Returns `true` when `player_pos` is within horizontal `radius_xy_m` and `|dz| <= 5.0 m`
/// of `obj_pos`, preventing false arrival triggers across stacked building floors.
pub fn is_within_story_objective(player_pos: [f32; 3], obj_pos: [f32; 3], radius_xy_m: f32) -> bool {
    player_pos.iter().chain(&obj_pos).all(|c| c.is_finite())
        && (player_pos[0] - obj_pos[0]).hypot(player_pos[1] - obj_pos[1]) <= radius_xy_m
        && (player_pos[2] - obj_pos[2]).abs() <= STORY_OBJECTIVE_MAX_DZ_M
}

#[inline]
fn next_nonzero(v: u32) -> u32 {
    v.wrapping_add(1).max(1)
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoryCoordinator {
    state: StoryState,
    has_had_host: bool,
    next_mission_seq: u32,
    last_cmd_seq: Option<u32>,
    cutscene_viewers: BTreeSet<u8>,
}

impl StoryCoordinator {
    pub fn new(initial_session_id: u32) -> StoryCoordinator {
        StoryCoordinator {
            state: StoryState::idle(initial_session_id),
            has_had_host: false,
            next_mission_seq: 1,
            last_cmd_seq: None,
            cutscene_viewers: BTreeSet::new(),
        }
    }

    /// Updates cutscene viewer count for any connected co-op participant (Primary or Guest).
    /// Leaving peers must call [`on_participant_left`] so counters never leak.
    pub fn on_participant_cutscene(&mut self, peer_id: u8, in_cutscene: bool) {
        if peer_id == 0 {
            return;
        }
        if in_cutscene {
            self.cutscene_viewers.insert(peer_id);
        } else {
            self.cutscene_viewers.remove(&peer_id);
        }
    }

    pub fn on_participant_left(&mut self, peer_id: u8) {
        self.cutscene_viewers.remove(&peer_id);
    }

    pub fn cutscene_viewer_count(&self) -> usize {
        self.cutscene_viewers.len()
    }

    pub fn any_participant_in_cutscene(&self) -> bool {
        !self.cutscene_viewers.is_empty()
    }

    pub fn snapshot(&self) -> StoryState {
        self.state
    }

    pub fn phase(&self) -> StoryPhase {
        self.state.phase
    }

    pub fn host_id(&self) -> u8 {
        self.state.host_id
    }

    /// Whether Phase 4 mini-activities should be blocked from starting (`phase != Idle`).
    pub fn blocks_activity_start(&self) -> bool {
        self.state.phase != StoryPhase::Idle
    }

    fn bump_revision(&mut self) {
        self.state.revision = next_nonzero(self.state.revision);
        debug_assert!(self.state.is_well_formed());
    }

    /// Registers a newly connected `Primary` host. Advances `session_id` wrap-safely on host
    /// handover so delayed commands from any prior host session can never apply to the new host.
    pub fn on_host_joined(&mut self, host_id: u8) -> Option<StoryState> {
        if host_id == 0 || self.state.host_id == host_id {
            return None;
        }
        if self.has_had_host {
            self.state.session_id = next_nonzero(self.state.session_id);
        }
        self.has_had_host = true;
        self.state.host_id = host_id;
        self.state.phase = StoryPhase::Idle;
        self.state.last_outcome = StoryOutcome::None;
        self.state.flags = story_flag::HOST_CONNECTED;
        self.state.mission_seq = 0;
        self.state.attempt_seq = 0;
        self.state.last_outcome_mission_seq = 0;
        self.state.last_outcome_attempt_seq = 0;
        self.state.objective_pos = None;
        self.next_mission_seq = 1;
        self.last_cmd_seq = None;
        self.bump_revision();
        Some(self.state)
    }

    /// Resets per-run command sequence tracking when the existing `Primary` host resumes
    /// on the same endpoint without losing its active mission or `session_id`.
    pub fn on_host_resumed(&mut self, host_id: u8) {
        if host_id != 0 && self.state.host_id == host_id {
            self.last_cmd_seq = None;
        }
    }

    /// Cleans up cleanly when the live `Primary` host leaves or times out.
    /// Leaving Guests (`peer_id != host_id`) never affect authoritative story state.
    pub fn on_host_left(&mut self, peer_id: u8) -> Option<StoryState> {
        if peer_id == 0 || self.state.host_id != peer_id {
            return None;
        }
        if self.state.phase != StoryPhase::Idle {
            self.state.last_outcome = StoryOutcome::HostLeft;
            self.state.last_outcome_mission_seq = self.state.mission_seq;
            self.state.last_outcome_attempt_seq = self.state.attempt_seq;
        }
        self.state.host_id = 0;
        self.state.phase = StoryPhase::Idle;
        self.state.flags = 0;
        self.state.mission_seq = 0;
        self.state.attempt_seq = 0;
        self.state.objective_pos = None;
        self.last_cmd_seq = None;
        self.bump_revision();
        Some(self.state)
    }

    /// Processes validated `PlayerState` flags (already gated by BLAKE3 auth, `ReplayGuard`,
    /// run check, and wrap-aware `accept_player_state_pkt`).
    ///
    /// Returns `Some((new_state, entered_live_mission))` when authoritative state changed.
    pub fn on_player_flags(
        &mut self,
        sender_id: u8,
        sender_role: Protagonist,
        flags: u16,
        model_key: u64,
    ) -> Option<(StoryState, bool)> {
        if sender_role != Protagonist::Primary || sender_id == 0 || sender_id != self.state.host_id {
            return None;
        }
        if model_key == PLACEHOLDER_MODEL_KEY {
            return None;
        }
        let in_mission = flags & pflag::IN_MISSION != 0;
        let in_cutscene = flags & pflag::IN_CUTSCENE != 0;
        let paused = flags & pflag::PAUSED != 0;

        if !in_mission {
            return match self.state.phase {
                StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused => {
                    // Falling IN_MISSION NEVER infers victory: move strictly to PendingOutcome.
                    self.state.phase = StoryPhase::PendingOutcome;
                    self.state.objective_pos = None;
                    self.state.flags = story_flag::HOST_CONNECTED;
                    self.bump_revision();
                    Some((self.state, false))
                }
                StoryPhase::Idle | StoryPhase::PendingOutcome => None,
            };
        }

        let live_phase = if in_cutscene {
            StoryPhase::Cutscene
        } else if paused {
            StoryPhase::Paused
        } else {
            StoryPhase::Active
        };

        match self.state.phase {
            StoryPhase::Idle => {
                let seq = self.next_mission_seq;
                self.next_mission_seq = next_nonzero(self.next_mission_seq);
                self.state.phase = live_phase;
                self.state.mission_seq = seq;
                self.state.attempt_seq = 1;
                self.state.last_outcome = StoryOutcome::None;
                self.state.last_outcome_mission_seq = 0;
                self.state.last_outcome_attempt_seq = 0;
                self.state.objective_pos = None;
                self.state.flags = story_flag::HOST_CONNECTED;
                self.bump_revision();
                Some((self.state, true))
            }
            StoryPhase::PendingOutcome => {
                if self.state.flags & story_flag::RETRY_ARMED != 0 {
                    // Host explicitly confirmed checkpoint retry before IN_MISSION rose again:
                    // resume the SAME mission_seq at the bumped attempt_seq.
                    self.state.flags = story_flag::HOST_CONNECTED;
                    self.state.phase = live_phase;
                    self.state.objective_pos = None;
                    self.bump_revision();
                    Some((self.state, true))
                } else {
                    // Host entered a new mission without confirming the previous outcome:
                    // allocate a fresh mission_seq without ever fabricating a Completed outcome.
                    let seq = self.next_mission_seq;
                    self.next_mission_seq = next_nonzero(self.next_mission_seq);
                    self.state.phase = live_phase;
                    self.state.mission_seq = seq;
                    self.state.attempt_seq = 1;
                    self.state.last_outcome = StoryOutcome::None;
                    self.state.last_outcome_mission_seq = 0;
                    self.state.last_outcome_attempt_seq = 0;
                    self.state.objective_pos = None;
                    self.state.flags = story_flag::HOST_CONNECTED;
                    self.bump_revision();
                    Some((self.state, true))
                }
            }
            StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused => {
                if self.state.phase != live_phase {
                    self.state.phase = live_phase;
                    self.bump_revision();
                    Some((self.state, false))
                } else {
                    None
                }
            }
        }
    }

    /// Processes an explicit reliable Host F1 story command.
    /// Enforces exact `(session_id, mission_seq, attempt_seq, expected_revision)` CAS,
    /// wrap-aware `cmd_seq` monotonicity, Primary authority, and phase gates.
    pub fn on_command(&mut self, sender_id: u8, sender_role: Protagonist, cmd: StoryCmd) -> Option<StoryState> {
        if !cmd.is_well_formed() {
            return None;
        }
        if sender_role != Protagonist::Primary || sender_id == 0 || sender_id != self.state.host_id {
            return None;
        }
        if cmd.session_id != self.state.session_id {
            return None;
        }
        if self.state.mission_seq == 0 || cmd.mission_seq != self.state.mission_seq {
            return None;
        }
        if self.state.attempt_seq == 0 || cmd.attempt_seq != self.state.attempt_seq {
            return None;
        }
        if cmd.expected_revision != self.state.revision {
            return None;
        }
        if self.last_cmd_seq.is_some_and(|prev| !seq_gt(cmd.cmd_seq, prev)) {
            return None;
        }

        match cmd.action {
            StoryAction::ConfirmRetry => {
                let allowed = match self.state.phase {
                    StoryPhase::Active | StoryPhase::Cutscene | StoryPhase::Paused => true,
                    StoryPhase::PendingOutcome => self.state.flags & story_flag::RETRY_ARMED == 0,
                    StoryPhase::Idle => false,
                };
                if !allowed {
                    return None;
                }
                self.state.attempt_seq = next_nonzero(self.state.attempt_seq);
                self.state.objective_pos = None;
                if self.state.phase == StoryPhase::PendingOutcome {
                    self.state.flags |= story_flag::RETRY_ARMED;
                }
                self.last_cmd_seq = Some(cmd.cmd_seq);
                self.bump_revision();
                Some(self.state)
            }
            StoryAction::ConfirmAbandon => {
                if self.state.phase != StoryPhase::PendingOutcome {
                    return None;
                }
                self.state.last_outcome = StoryOutcome::Abandoned;
                self.state.last_outcome_mission_seq = self.state.mission_seq;
                self.state.last_outcome_attempt_seq = self.state.attempt_seq;
                self.state.phase = StoryPhase::Idle;
                self.state.mission_seq = 0;
                self.state.attempt_seq = 0;
                self.state.objective_pos = None;
                self.state.flags = story_flag::HOST_CONNECTED;
                self.last_cmd_seq = Some(cmd.cmd_seq);
                self.bump_revision();
                Some(self.state)
            }
            StoryAction::ConfirmComplete => {
                if self.state.phase != StoryPhase::PendingOutcome {
                    return None;
                }
                self.state.last_outcome = StoryOutcome::Completed;
                self.state.last_outcome_mission_seq = self.state.mission_seq;
                self.state.last_outcome_attempt_seq = self.state.attempt_seq;
                self.state.phase = StoryPhase::Idle;
                self.state.mission_seq = 0;
                self.state.attempt_seq = 0;
                self.state.objective_pos = None;
                self.state.flags = story_flag::HOST_CONNECTED;
                self.last_cmd_seq = Some(cmd.cmd_seq);
                self.bump_revision();
                Some(self.state)
            }
            StoryAction::SetObjective => {
                if !self.state.phase.is_live_mission() {
                    return None;
                }
                let pos = cmd.objective_pos?;
                self.last_cmd_seq = Some(cmd.cmd_seq);
                if self.state.objective_pos.is_some_and(|prev| same_objective_3d(prev, pos)) {
                    return None;
                }
                self.state.objective_pos = Some(pos);
                self.bump_revision();
                Some(self.state)
            }
            StoryAction::ClearObjective => {
                if self.state.phase == StoryPhase::Idle || self.state.objective_pos.is_none() {
                    return None;
                }
                self.state.objective_pos = None;
                self.last_cmd_seq = Some(cmd.cmd_seq);
                self.bump_revision();
                Some(self.state)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_proto::PRIMARY_MODEL_KEY;

    fn cmd_for(st: &StoryState, action: StoryAction, cmd_seq: u32, objective_pos: Option<[f32; 3]>) -> StoryCmd {
        StoryCmd {
            action,
            session_id: st.session_id,
            mission_seq: st.mission_seq,
            attempt_seq: st.attempt_seq,
            expected_revision: st.revision,
            cmd_seq,
            objective_pos,
        }
    }

    #[test]
    fn falling_mission_flag_enters_pending_and_never_infers_victory() {
        let mut sc = StoryCoordinator::new(10);
        let st = sc.on_host_joined(1).unwrap();
        assert_eq!((st.host_id, st.phase, st.session_id, st.revision), (1, StoryPhase::Idle, 10, 2));

        // Guest flags and loading placeholder ped are ignored.
        assert!(sc.on_player_flags(2, Protagonist::Secondary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).is_none());
        assert!(sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PLACEHOLDER_MODEL_KEY).is_none());

        // Host enters Mission 1.
        let (st, entered) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        assert!(entered);
        assert_eq!((st.phase, st.mission_seq, st.attempt_seq), (StoryPhase::Active, 1, 1));

        // Out-of-phase confirmations while Active must be rejected.
        assert!(sc.on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::ConfirmComplete, 1, None)).is_none());
        assert!(sc.on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::ConfirmAbandon, 1, None)).is_none());

        // Host sets explicit objective, then IN_MISSION drops -> PendingOutcome, objective cleared, NO Completed outcome.
        let st = sc
            .on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::SetObjective, 1, Some([100.0, 200.0, 15.0])))
            .unwrap();
        assert_eq!(st.objective_pos, Some([100.0, 200.0, 15.0]));

        let (st_pending, entered) = sc.on_player_flags(1, Protagonist::Primary, 0, PRIMARY_MODEL_KEY).unwrap();
        assert!(!entered);
        assert_eq!(st_pending.phase, StoryPhase::PendingOutcome);
        assert_eq!(st_pending.last_outcome, StoryOutcome::None);
        assert_eq!(st_pending.objective_pos, None);
        assert_eq!((st_pending.mission_seq, st_pending.attempt_seq), (1, 1));

        // Guest cannot confirm outcome on Host's behalf.
        assert!(sc.on_command(2, Protagonist::Secondary, cmd_for(&st_pending, StoryAction::ConfirmComplete, 2, None)).is_none());

        // Explicit Host ConfirmComplete settles Mission 1 cleanly.
        let st_done = sc
            .on_command(1, Protagonist::Primary, cmd_for(&st_pending, StoryAction::ConfirmComplete, 2, None))
            .unwrap();
        assert_eq!(st_done.phase, StoryPhase::Idle);
        assert_eq!(st_done.last_outcome, StoryOutcome::Completed);
        assert_eq!((st_done.last_outcome_mission_seq, st_done.last_outcome_attempt_seq), (1, 1));
        assert_eq!((st_done.mission_seq, st_done.attempt_seq), (0, 0));

        // Duplicate / replayed ConfirmComplete is strictly rejected.
        assert!(sc.on_command(1, Protagonist::Primary, cmd_for(&st_pending, StoryAction::ConfirmComplete, 3, None)).is_none());
    }

    #[test]
    fn double_click_retry_and_stale_attempt_confirm_complete_are_strictly_rejected() {
        let mut sc = StoryCoordinator::new(77);
        sc.on_host_joined(1).unwrap();
        let (st_a1, _) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();

        // Double-click Retry: two commands created against the SAME (attempt=1, rev=st_a1.revision).
        let retry_click_1 = cmd_for(&st_a1, StoryAction::ConfirmRetry, 1, None);
        let retry_click_2 = cmd_for(&st_a1, StoryAction::ConfirmRetry, 2, None);
        let st_a2 = sc.on_command(1, Protagonist::Primary, retry_click_1).unwrap();
        assert_eq!((st_a2.mission_seq, st_a2.attempt_seq), (1, 2));
        assert!(
            sc.on_command(1, Protagonist::Primary, retry_click_2).is_none(),
            "double-click Retry bound to attempt 1 / stale rev must not jump to attempt 3"
        );
        assert_eq!(sc.snapshot().attempt_seq, 2);

        // Drop Attempt 2 into PendingOutcome; capture a stale Complete from Attempt 1 & stale revision.
        let (st_a2_pending, _) = sc.on_player_flags(1, Protagonist::Primary, 0, PRIMARY_MODEL_KEY).unwrap();
        let stale_attempt1_complete = StoryCmd {
            action: StoryAction::ConfirmComplete,
            session_id: st_a2_pending.session_id,
            mission_seq: 1,
            attempt_seq: 1,
            expected_revision: st_a2_pending.revision,
            cmd_seq: 3,
            objective_pos: None,
        };
        let stale_rev_complete = StoryCmd {
            action: StoryAction::ConfirmComplete,
            session_id: st_a2_pending.session_id,
            mission_seq: 1,
            attempt_seq: 2,
            expected_revision: st_a2.revision,
            cmd_seq: 4,
            objective_pos: None,
        };
        assert!(sc.on_command(1, Protagonist::Primary, stale_attempt1_complete).is_none(), "attempt 1 complete must not settle attempt 2");
        assert!(sc.on_command(1, Protagonist::Primary, stale_rev_complete).is_none(), "stale revision complete must not settle pending state");
        assert_eq!(sc.snapshot().phase, StoryPhase::PendingOutcome);

        // Fresh ConfirmComplete bound to (attempt=2, rev=st_a2_pending.revision) succeeds.
        let st_done = sc.on_command(1, Protagonist::Primary, cmd_for(&st_a2_pending, StoryAction::ConfirmComplete, 5, None)).unwrap();
        assert_eq!((st_done.phase, st_done.last_outcome, st_done.last_outcome_attempt_seq), (StoryPhase::Idle, StoryOutcome::Completed, 2));
    }

    #[test]
    fn wrap_around_of_session_mission_attempt_revision_and_cmd_seq_stays_monotonic_and_nonzero() {
        let mut sc = StoryCoordinator::new(u32::MAX);
        sc.state.revision = u32::MAX;

        // First host join wraps revision u32::MAX -> 1 while keeping initial session_id = u32::MAX.
        let st = sc.on_host_joined(1).unwrap();
        assert_eq!((st.session_id, st.revision), (u32::MAX, 1));

        // Mission start allocates u32::MAX and advances next_mission_seq -> 1.
        sc.next_mission_seq = u32::MAX;
        let (st, _) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        assert_eq!((st.mission_seq, st.attempt_seq, st.revision), (u32::MAX, 1, 2));

        // Force attempt_seq = u32::MAX and last_cmd_seq = u32::MAX, then confirm retry with cmd_seq = 1 (wrap!).
        sc.state.attempt_seq = u32::MAX;
        sc.last_cmd_seq = Some(u32::MAX);
        let cur = sc.snapshot();
        let st = sc.on_command(1, Protagonist::Primary, cmd_for(&cur, StoryAction::ConfirmRetry, 1, None)).unwrap();
        assert_eq!((st.mission_seq, st.attempt_seq, st.revision), (u32::MAX, 1, 3));
        // Replayed pre-wrap cmd_seq = u32::MAX must now be rejected because seq_gt(u32::MAX, 1) == false.
        assert!(sc.on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::ConfirmRetry, u32::MAX, None)).is_none());

        // End + ConfirmComplete -> next mission wraps cleanly to mission_seq = 1.
        let (st_pend, _) = sc.on_player_flags(1, Protagonist::Primary, 0, PRIMARY_MODEL_KEY).unwrap();
        sc.on_command(1, Protagonist::Primary, cmd_for(&st_pend, StoryAction::ConfirmComplete, 2, None)).unwrap();
        let (st_m2, _) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        assert_eq!(st_m2.mission_seq, 1);

        // Host handover wraps session_id u32::MAX -> 1 cleanly.
        sc.on_host_left(1).unwrap();
        let st_h2 = sc.on_host_joined(2).unwrap();
        assert_eq!((st_h2.host_id, st_h2.session_id), (2, 1));
    }

    #[test]
    fn two_missions_with_retry_abandon_and_host_change() {
        let mut sc = StoryCoordinator::new(1);
        sc.on_host_joined(1).unwrap();

        let (_, _) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        let (st, _) = sc
            .on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION | pflag::IN_CUTSCENE, PRIMARY_MODEL_KEY)
            .unwrap();
        assert_eq!(st.phase, StoryPhase::Cutscene);
        let st = sc.on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::ConfirmRetry, 1, None)).unwrap();
        assert_eq!((st.mission_seq, st.attempt_seq), (1, 2));

        let (st_pend, _) = sc.on_player_flags(1, Protagonist::Primary, 0, PRIMARY_MODEL_KEY).unwrap();
        let st_armed = sc.on_command(1, Protagonist::Primary, cmd_for(&st_pend, StoryAction::ConfirmRetry, 2, None)).unwrap();
        assert_eq!((st_armed.phase, st_armed.mission_seq, st_armed.attempt_seq), (StoryPhase::PendingOutcome, 1, 3));
        assert_ne!(st_armed.flags & story_flag::RETRY_ARMED, 0);
        // Duplicate ConfirmRetry while already armed (even against new revision) is rejected.
        assert!(sc.on_command(1, Protagonist::Primary, cmd_for(&st_armed, StoryAction::ConfirmRetry, 3, None)).is_none());

        let (st_resumed, entered) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        assert!(entered);
        assert_eq!((st_resumed.phase, st_resumed.mission_seq, st_resumed.attempt_seq, st_resumed.flags & story_flag::RETRY_ARMED), (StoryPhase::Active, 1, 3, 0));

        let (st_pend2, _) = sc.on_player_flags(1, Protagonist::Primary, 0, PRIMARY_MODEL_KEY).unwrap();
        let st_ab = sc.on_command(1, Protagonist::Primary, cmd_for(&st_pend2, StoryAction::ConfirmAbandon, 4, None)).unwrap();
        assert_eq!((st_ab.phase, st_ab.last_outcome, st_ab.last_outcome_mission_seq, st_ab.last_outcome_attempt_seq), (StoryPhase::Idle, StoryOutcome::Abandoned, 1, 3));

        let (st_m2, entered) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        assert!(entered);
        assert_eq!((st_m2.mission_seq, st_m2.attempt_seq, st_m2.last_outcome), (2, 1, StoryOutcome::None));

        let st_left = sc.on_host_left(1).unwrap();
        assert_eq!((st_left.host_id, st_left.phase, st_left.last_outcome, st_left.last_outcome_mission_seq), (0, StoryPhase::Idle, StoryOutcome::HostLeft, 2));

        let st_h2 = sc.on_host_joined(2).unwrap();
        assert_eq!((st_h2.host_id, st_h2.session_id, st_h2.phase, st_h2.last_outcome), (2, 2, StoryPhase::Idle, StoryOutcome::None));
        let (st_h2_m1, _) = sc.on_player_flags(2, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();
        assert!(sc
            .on_command(
                2,
                Protagonist::Primary,
                StoryCmd {
                    action: StoryAction::SetObjective,
                    session_id: 1,
                    mission_seq: 1,
                    attempt_seq: 1,
                    expected_revision: st_h2_m1.revision,
                    cmd_seq: 1,
                    objective_pos: Some([1.0, 2.0, 3.0]),
                }
            )
            .is_none());
    }

    #[test]
    fn story_objective_dedup_respects_vertical_floor_band_and_tracks_cutscene_viewers() {
        let mut sc = StoryCoordinator::new(9);
        sc.on_host_joined(1).unwrap();
        let (st, _) = sc.on_player_flags(1, Protagonist::Primary, pflag::IN_MISSION, PRIMARY_MODEL_KEY).unwrap();

        let st = sc
            .on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::SetObjective, 1, Some([100.0, 50.0, 10.0])))
            .unwrap();
        // Same floor within < 1 m XY and <= 5 m Z deduplicates (no redundant revision bump).
        assert!(
            sc.on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::SetObjective, 2, Some([100.4, 50.2, 12.0])))
                .is_none()
        );
        // Same XY on a DIFFERENT floor (|dz| = 8 m > 5 m) must NOT deduplicate!
        let st_upper = sc
            .on_command(1, Protagonist::Primary, cmd_for(&st, StoryAction::SetObjective, 3, Some([100.0, 50.0, 18.0])))
            .expect("objective on another floor must update");
        assert_eq!(st_upper.objective_pos, Some([100.0, 50.0, 18.0]));
        assert!(is_within_story_objective([102.0, 50.0, 15.0], [100.0, 50.0, 18.0], 5.0));
        assert!(!is_within_story_objective([102.0, 50.0, 10.0], [100.0, 50.0, 18.0], 5.0));

        // Cutscene viewer count tracks guests too and cleans up on leave without changing Primary authority.
        sc.on_participant_cutscene(2, true);
        assert_eq!(sc.cutscene_viewer_count(), 1);
        assert!(sc.any_participant_in_cutscene());
        sc.on_participant_left(2);
        assert_eq!(sc.cutscene_viewer_count(), 0);
        assert!(!sc.any_participant_in_cutscene());
    }
}
