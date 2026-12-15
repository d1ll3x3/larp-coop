//! Unified Layer-1 on-foot ped animation arbiter and movement clipset sync.
//!
//! Designed as a pure, entity-agnostic state machine reusable for both remote
//! player stand-ins and future synced world NPCs. Exactly one [`OnFootMode`]
//! owns primary ped tasks on any tick, preventing competing controllers
//! (locomotion, jump, crouch, aim, melee, swim, parkour, ladder, scenario) from
//! cancelling each other.

use coop_proto::{mflag, pflag};

use crate::walk::MoveGuard;

/// Exclusive primary on-foot task owner for a synced ped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnFootMode {
    /// Walking, jogging, sprinting, crouch-walking, turning in place, or standing idle.
    #[default]
    Locomotion,
    /// Brief 1-2 tick exclusive hold for native `TASK_SET_CROUCH_MOVEMENT(ped, 0|1, true)`
    /// so walking/standing orders never overwrite the stance task before it commits.
    CrouchTransition,
    /// Rising-edge jump and airborne hold.
    Jump,
    /// World or hash-driven scenario playback (smoking, leaning, sitting, NPC ambient).
    Scenario,
    /// Upper-body firearm aim: stationary `TASK_AIM_GUN_AT_COORD` or moving aim-walk.
    Aim,
    /// Native weapon reload hold (`MAKE_PED_RELOAD` / `TASK_RELOAD_WEAPON`), never cancelled mid-reload.
    Reload,
    /// Hand-to-hand melee swing combo and follow-through.
    Melee,
    /// Surface, underwater, or diving 3D swimming.
    Swim,
    /// Fence, wall, or ledge parkour climb / vault (`TASK_CLIMB`).
    Parkour,
    /// Vertical ladder mount and climb up/down/fast (`TASK_CLIMB_LADDER`).
    Ladder,
    /// Hit reaction, ragdoll, or getting up (hands off so physics/recovery finish).
    Ragdoll,
    /// Downed or dead (hands off).
    Downed,
}

impl OnFootMode {
    /// Whether stuck-recovery teleports must pause while this mode owns the ped.
    pub const fn pauses_stuck(self) -> bool {
        matches!(
            self,
            OnFootMode::Downed
                | OnFootMode::Ragdoll
                | OnFootMode::Ladder
                | OnFootMode::Parkour
                | OnFootMode::Swim
                | OnFootMode::Melee
                | OnFootMode::Reload
                | OnFootMode::Aim
                | OnFootMode::Scenario
        )
    }
}

/// Pure per-tick observation fed to [`PedAnimArbiter::step`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OnFootInput {
    pub flags: u16,
    pub move_sub: u8,
    pub downed: bool,
    pub ragdoll_or_getting_up: bool,
    pub impact_held: bool,
    pub on_deck: bool,
    pub want_in_vehicle: bool,
    pub combat_on: bool,
    pub climb_sync_on: bool,
    pub melee_active: bool,
    pub melee_in_range: bool,
    pub aim_posture_hold: bool,
    pub aim_armed_ready: bool,
    pub aim_in_range: bool,
    pub reloading: bool,
    pub scenario_active: bool,
    pub guard: MoveGuard,
    pub climb_holding: bool,
    pub jump_holding: bool,
    pub crouch_transition: bool,
}

/// Output of one [`PedAnimArbiter::step`] tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeDecision {
    pub prev: OnFootMode,
    pub mode: OnFootMode,
    pub changed: bool,
    /// Cleanly exit an active scenario when transitioning out of [`OnFootMode::Scenario`].
    pub exit_scenario: bool,
    /// Gently clear lingering primary tasks when leaving [`OnFootMode::Aim`] back to locomotion.
    pub clear_tasks_on_exit: bool,
    /// Drop cached walk/stand-still orders whenever a non-locomotion mode owns or exits the ped.
    pub forget_walk: bool,
    /// Pause stuck-recovery timers while intentional action choreography runs.
    pub pause_stuck: bool,
}

/// Strict single-owner priority arbiter for one synced ped (player stand-in or NPC).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PedAnimArbiter {
    mode: OnFootMode,
}

impl PedAnimArbiter {
    pub const fn mode(&self) -> OnFootMode {
        self.mode
    }

    pub fn reset(&mut self) {
        self.mode = OnFootMode::Locomotion;
    }

    /// Picks the single highest-priority [`OnFootMode`] for this tick and reports any
    /// cleanup required when transitioning between modes.
    pub fn step(&mut self, i: &OnFootInput) -> ModeDecision {
        let prev = self.mode;
        let ladder_remote = (i.flags & pflag::CLIMBING != 0) && (i.move_sub & mflag::LADDER != 0);
        let next = if i.downed || i.guard.dead || (i.flags & pflag::DEAD != 0) {
            OnFootMode::Downed
        } else if i.impact_held || i.ragdoll_or_getting_up || i.guard.ragdoll || (i.flags & pflag::RAGDOLL != 0) {
            OnFootMode::Ragdoll
        } else if i.climb_sync_on && !i.on_deck && ladder_remote {
            OnFootMode::Ladder
        } else if i.climb_sync_on
            && !i.on_deck
            && ((i.flags & pflag::CLIMBING != 0) || i.guard.climbing || i.guard.vaulting || i.climb_holding)
        {
            OnFootMode::Parkour
        } else if !i.on_deck && ((i.flags & pflag::SWIMMING != 0) || i.guard.swimming) {
            OnFootMode::Swim
        } else if i.combat_on && !i.want_in_vehicle && (i.melee_active || ((i.flags & pflag::MELEE != 0) && i.melee_in_range)) {
            OnFootMode::Melee
        } else if i.combat_on && !i.want_in_vehicle && i.reloading {
            OnFootMode::Reload
        } else if i.crouch_transition
            && (i.flags & pflag::JUMPING == 0)
            && !i.jump_holding
            && !i.guard.jumping
        {
            OnFootMode::CrouchTransition
        } else if i.combat_on
            && !i.want_in_vehicle
            && (((i.flags & pflag::AIM != 0) || i.aim_posture_hold) && i.aim_armed_ready && i.aim_in_range)
        {
            OnFootMode::Aim
        } else if !i.want_in_vehicle && !i.on_deck && (i.scenario_active || (i.flags & pflag::SCENARIO != 0)) {
            OnFootMode::Scenario
        } else if (i.flags & pflag::JUMPING != 0) || i.jump_holding || i.guard.jumping {
            OnFootMode::Jump
        } else {
            OnFootMode::Locomotion
        };

        self.mode = next;
        let changed = prev != next;
        let exit_scenario = changed && prev == OnFootMode::Scenario && next != OnFootMode::Scenario;
        let clear_tasks_on_exit = changed && prev == OnFootMode::Aim && next == OnFootMode::Locomotion;
        let forget_walk = changed || next != OnFootMode::Locomotion;
        ModeDecision {
            prev,
            mode: next,
            changed,
            exit_scenario,
            clear_tasks_on_exit,
            forget_walk,
            pause_stuck: next.pauses_stuck(),
        }
    }
}

/// Movement clipset command emitted by [`ClipsetSync::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipsetAction {
    None,
    /// Call `SET_PED_MOVEMENT_CLIPSET(ped, hash)`.
    Apply(u32),
    /// Call `RESET_PED_MOVEMENT_CLIPSET(ped)`.
    Reset,
}

/// Entity-agnostic movement clipset synchronizer (`CPedMotionData` -> `SET/RESET_PED_MOVEMENT_CLIPSET`).
///
/// Tracks the last applied movement clipset so natives fire strictly on transitions, and
/// falls back to the session's observed local crouch clipset when `pflag::CROUCH` arrives
/// without an explicit `mflag::CLIPSET` payload (for example, older recordings).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClipsetSync {
    applied: u32,
}

impl ClipsetSync {
    pub const fn applied(&self) -> u32 {
        self.applied
    }

    pub const fn has_active(&self) -> bool {
        self.applied != 0
    }

    pub fn reset(&mut self) {
        self.applied = 0;
    }

    /// Computes the clipset transition for one tick on an on-foot ped.
    pub fn step(
        &mut self,
        flags: u16,
        move_sub: u8,
        carried_hash: u32,
        cached_crouch_clipset: u32,
        on_foot: bool,
    ) -> ClipsetAction {
        let blocked = !on_foot || (flags & (pflag::DEAD | pflag::SWIMMING | pflag::CLIMBING | pflag::SCENARIO | pflag::IN_VEHICLE) != 0);
        let desired = if blocked {
            0
        } else if move_sub & mflag::CLIPSET != 0 && flags & pflag::HASH_CARRIERS == 0 && carried_hash != 0 {
            carried_hash
        } else if flags & pflag::CROUCH != 0 && cached_crouch_clipset != 0 {
            cached_crouch_clipset
        } else {
            0
        };

        if desired == self.applied {
            ClipsetAction::None
        } else if desired != 0 {
            self.applied = desired;
            ClipsetAction::Apply(desired)
        } else {
            self.applied = 0;
            ClipsetAction::Reset
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> OnFootInput {
        OnFootInput { combat_on: true, climb_sync_on: true, aim_armed_ready: true, aim_in_range: true, melee_in_range: true, ..OnFootInput::default() }
    }

    #[test]
    fn priority_order_is_strict_and_single_owner() {
        let mut arb = PedAnimArbiter::default();
        assert_eq!(arb.mode(), OnFootMode::Locomotion);

        // Aim wins over Scenario and Jump.
        let d = arb.step(&OnFootInput { flags: pflag::AIM | pflag::SCENARIO | pflag::JUMPING, ..base_input() });
        assert_eq!(d.mode, OnFootMode::Aim);
        assert!(d.changed && d.forget_walk && d.pause_stuck && !d.clear_tasks_on_exit);

        // Melee wins over Aim.
        let d = arb.step(&OnFootInput { flags: pflag::AIM | pflag::MELEE, ..base_input() });
        assert_eq!(d.mode, OnFootMode::Melee);

        // Swim wins over Melee and Aim.
        let d = arb.step(&OnFootInput { flags: pflag::SWIMMING | pflag::MELEE | pflag::AIM, ..base_input() });
        assert_eq!(d.mode, OnFootMode::Swim);

        // Ladder wins over Parkour, Swim, Melee, Aim.
        let d = arb.step(&OnFootInput {
            flags: pflag::CLIMBING | pflag::SWIMMING | pflag::AIM,
            move_sub: mflag::LADDER,
            ..base_input()
        });
        assert_eq!(d.mode, OnFootMode::Ladder);

        // Ragdoll wins over Ladder.
        let d = arb.step(&OnFootInput {
            flags: pflag::CLIMBING | pflag::RAGDOLL,
            move_sub: mflag::LADDER,
            ..base_input()
        });
        assert_eq!(d.mode, OnFootMode::Ragdoll);

        // Downed wins over everything.
        let d = arb.step(&OnFootInput {
            flags: pflag::CLIMBING | pflag::RAGDOLL | pflag::DEAD,
            move_sub: mflag::LADDER,
            downed: true,
            ..base_input()
        });
        assert_eq!(d.mode, OnFootMode::Downed);
    }

    #[test]
    fn exiting_aim_and_scenario_signals_clean_release() {
        let mut arb = PedAnimArbiter::default();
        // Enter Aim -> release to Locomotion clears stationary aim cleanly once.
        assert_eq!(arb.step(&OnFootInput { flags: pflag::AIM, ..base_input() }).mode, OnFootMode::Aim);
        let exit_aim = arb.step(&base_input());
        assert_eq!(exit_aim.mode, OnFootMode::Locomotion);
        assert!(exit_aim.changed && exit_aim.clear_tasks_on_exit && exit_aim.forget_walk);
        let steady = arb.step(&base_input());
        assert!(!steady.changed && !steady.clear_tasks_on_exit && !steady.forget_walk);

        // Enter Scenario -> interrupted by Aim signals exit_scenario.
        assert_eq!(arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() }).mode, OnFootMode::Scenario);
        let leave_sc = arb.step(&OnFootInput { flags: pflag::AIM, ..base_input() });
        assert_eq!(leave_sc.mode, OnFootMode::Aim);
        assert!(leave_sc.exit_scenario);
    }

    #[test]
    fn on_deck_suppresses_ladder_parkour_swim_and_scenario() {
        let mut arb = PedAnimArbiter::default();
        let d = arb.step(&OnFootInput {
            flags: pflag::CLIMBING | pflag::SWIMMING | pflag::SCENARIO,
            move_sub: mflag::LADDER,
            on_deck: true,
            ..base_input()
        });
        assert_eq!(d.mode, OnFootMode::Locomotion);
    }

    #[test]
    fn clipset_sync_applies_on_transition_falls_back_to_crouch_cache_and_resets() {
        let mut cs = ClipsetSync::default();
        let crouch_hash = 0x1122_3344;
        let injured_hash = 0x5566_7788;

        // Explicit wire clipset applies once, then idles.
        assert_eq!(cs.step(pflag::CROUCH, mflag::CLIPSET, crouch_hash, 0, true), ClipsetAction::Apply(crouch_hash));
        assert_eq!(cs.step(pflag::CROUCH, mflag::CLIPSET, crouch_hash, 0, true), ClipsetAction::None);
        assert!(cs.has_active());

        // Switching to another clipset applies the new hash.
        assert_eq!(cs.step(0, mflag::CLIPSET, injured_hash, crouch_hash, true), ClipsetAction::Apply(injured_hash));

        // Clearing resets once, then stays idle.
        assert_eq!(cs.step(0, 0, 0, crouch_hash, true), ClipsetAction::Reset);
        assert_eq!(cs.step(0, 0, 0, crouch_hash, true), ClipsetAction::None);
        assert!(!cs.has_active());

        // Legacy Replay frame with pflag::CROUCH and no mflag::CLIPSET uses cached local crouch clipset.
        assert_eq!(cs.step(pflag::CROUCH, 0, 0, crouch_hash, true), ClipsetAction::Apply(crouch_hash));

        // Boarding a vehicle or swimming resets cleanly.
        assert_eq!(cs.step(pflag::CROUCH | pflag::SWIMMING, 0, 0, crouch_hash, true), ClipsetAction::Reset);
        assert_eq!(cs.step(pflag::CROUCH, mflag::CLIPSET, crouch_hash, crouch_hash, false), ClipsetAction::None);
    }

    #[test]
    fn crouch_transition_owns_primary_task_above_locomotion_and_below_jump() {
        let mut arb = PedAnimArbiter::default();
        let enter = arb.step(&OnFootInput { crouch_transition: true, ..base_input() });
        assert_eq!(enter.mode, OnFootMode::CrouchTransition);
        assert!(enter.changed && enter.forget_walk);

        // Jump preempts CrouchTransition cleanly.
        let jump = arb.step(&OnFootInput { crouch_transition: true, flags: pflag::JUMPING, ..base_input() });
        assert_eq!(jump.mode, OnFootMode::Jump);

        // Once committed, yields back to Locomotion.
        let back = arb.step(&base_input());
        assert_eq!(back.mode, OnFootMode::Locomotion);
    }

    #[test]
    fn reload_and_crouch_transition_preempt_aim_cleanly() {
        let mut arb = PedAnimArbiter::default();
        // Aiming -> Reloading must hold Reload instead of being cancelled by Aim.
        assert_eq!(arb.step(&OnFootInput { flags: pflag::AIM, ..base_input() }).mode, OnFootMode::Aim);
        let rel = arb.step(&OnFootInput { flags: pflag::AIM, reloading: true, ..base_input() });
        assert_eq!(rel.mode, OnFootMode::Reload);
        assert!(rel.pause_stuck);

        // Aiming -> Crouch transition pulses CrouchTransition before returning to Aim.
        let cr = arb.step(&OnFootInput { flags: pflag::AIM, crouch_transition: true, ..base_input() });
        assert_eq!(cr.mode, OnFootMode::CrouchTransition);
        let back = arb.step(&OnFootInput { flags: pflag::AIM, ..base_input() });
        assert_eq!(back.mode, OnFootMode::Aim);
    }
}
