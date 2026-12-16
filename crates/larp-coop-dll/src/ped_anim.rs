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

    /// Whether steady ticks in this mode may keep cached locomotion or swim orders
    /// (fallback approaches in `Scenario`, `Ladder`, `Parkour`, `Aim`, or steady `Swim`)
    /// instead of wiping order memory every tick. Mode transitions always invalidate cached
    /// orders, and each mode invalidates them explicitly when its own native task takes over.
    pub const fn preserves_order_memory(self) -> bool {
        matches!(
            self,
            OnFootMode::Locomotion
                | OnFootMode::Swim
                | OnFootMode::Scenario
                | OnFootMode::Ladder
                | OnFootMode::Parkour
                | OnFootMode::Aim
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
    /// Drop cached walk/swim orders on mode transitions and on non-fallback exclusive modes.
    /// Steady ticks in modes that can fall back to locomotion or drive swimming preserve
    /// order memory until their own native task takes over or the mode exits.
    pub forget_walk: bool,
    /// Pause stuck-recovery timers while intentional action choreography runs.
    pub pause_stuck: bool,
}

/// Pre-transition snapshot of cached locomotion/swim order state captured BEFORE
/// `decision.forget_walk` clears cached orders, so mode executors can accurately break
/// an infinite `TASK_STAND_STILL(-1)` or active `TASK_GO_STRAIGHT_TO_COORD` when needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderSnapshot {
    pub standing: bool,
    pub walking: bool,
    pub swimming: bool,
}

/// Whether `TASK_SET_CROUCH_MOVEMENT` needs `ClearPedTasks` first to break `TASK_STAND_STILL(-1)`.
pub const fn should_clear_before_crouch(prev: OrderSnapshot) -> bool {
    prev.standing
}

/// Whether `TASK_JUMP` needs `ClearPedTasks` first (only breaks `TASK_STAND_STILL(-1)`,
/// never clears an active run so running jump momentum stays intact).
pub const fn should_clear_before_jump(prev: OrderSnapshot) -> bool {
    prev.standing
}

/// Whether `TASK_CLIMB` or `TASK_CLIMB_LADDER` needs `ClearPedTasks` before issuing the climb.
/// Avoids repeatedly clearing tasks on `instant = true` ladder retries in water when no new walk/swim
/// order was issued since the first mount attempt.
pub const fn should_clear_before_climb(
    prev: OrderSnapshot,
    is_ladder: bool,
    is_instant_retry: bool,
    guard_swimming: bool,
    is_ducking: bool,
) -> bool {
    if is_ladder {
        prev.standing
            || prev.walking
            || prev.swimming
            || (guard_swimming && !is_instant_retry)
            || is_ducking
    } else {
        prev.standing || is_ducking
    }
}

/// Whether entering idle water treading needs `ClearPedTasks` to release `TASK_STAND_STILL(-1)`.
pub const fn should_clear_before_swim_idle(prev: OrderSnapshot) -> bool {
    prev.standing
}

/// Whether `decision.exit_scenario` actually has an active scenario or held native activity to exit
/// (prevents double exits after `ScenarioStep::Exit` and prevents cancelling a walk on cancelled Approach).
pub const fn should_clear_scenario_on_exit(scenario_active: bool, activity_held: bool) -> bool {
    scenario_active || activity_held
}

/// Whether `decision.clear_tasks_on_exit` (`Aim -> Locomotion`) actually has a gun aim/fire task to clear
/// (prevents cancelling active fallback locomotion when no gun task was running).
pub const fn should_clear_aim_on_exit(aim_active: bool, fire_holding: bool) -> bool {
    aim_active || fire_holding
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
        let forget_walk = changed || !next.preserves_order_memory();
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
        self.step_layered(flags, move_sub, carried_hash, cached_crouch_clipset, 0, on_foot)
    }

    /// Layered clipset step: keeps an orthogonal `layered_clipset_override` active even while
    /// transient `pflag::MELEE` borrows `scenario_hash` under Option A, while still clearing on
    /// blocking full-body modes (`DEAD`, `SWIMMING`, `CLIMBING`, `SCENARIO`, `IN_VEHICLE`).
    pub fn step_layered(
        &mut self,
        flags: u16,
        move_sub: u8,
        carried_hash: u32,
        cached_crouch_clipset: u32,
        layered_clipset_override: u32,
        on_foot: bool,
    ) -> ClipsetAction {
        let blocked = !on_foot || (flags & (pflag::DEAD | pflag::SWIMMING | pflag::CLIMBING | pflag::SCENARIO | pflag::IN_VEHICLE) != 0);
        let desired = if blocked {
            0
        } else if layered_clipset_override != 0 {
            layered_clipset_override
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

    #[test]
    fn scenario_approach_60hz_static_3m_preserves_walker_like_normal_locomotion() {
        use crate::loco::{FootObs, FootOrder, FootWalker};
        use crate::scenario::{ScenarioObs, ScenarioPlayback, ScenarioStep};
        use crate::walk::Tune;

        let tune = Tune::DEFAULT;
        let here = [0.0, 0.0, 1.0];
        let spot = [0.0, 3.0, 1.0];
        let dt_ms = 1_000.0 / 60.0;

        // Baseline: normal Locomotion path for 1 second at 60 Hz with a static 3 m target.
        let mut normal_arb = PedAnimArbiter::default();
        let mut normal_walker = FootWalker::default();
        let mut normal_go_count = 0usize;
        for tick in 0..60 {
            let now_ms = tick as f64 * dt_ms;
            let d = normal_arb.step(&base_input());
            assert_eq!(d.mode, OnFootMode::Locomotion);
            if d.forget_walk {
                normal_walker.forget();
            }
            let plan = normal_walker.step(
                &FootObs { here, target_pos: spot, now_ms, ..FootObs::default() },
                &tune,
            );
            if matches!(plan.order, FootOrder::GoStraight(_)) {
                normal_go_count += 1;
            }
        }
        assert_eq!(normal_go_count, 1, "normal static 3 m locomotion emits 1 GoStraight in 1 s");

        // Regression repro: 1 second at 60 Hz static 3 m Scenario Approach.
        let mut sc_arb = PedAnimArbiter::default();
        let mut sc_walker = FootWalker::default();
        let mut scenario = ScenarioPlayback::default();
        let mut sc_go_count = 0usize;
        for tick in 0..60 {
            let now_ms = tick as f64 * dt_ms;
            let d = sc_arb.step(&OnFootInput {
                flags: pflag::SCENARIO,
                scenario_active: scenario.active().is_some(),
                ..base_input()
            });
            assert_eq!(d.mode, OnFootMode::Scenario);
            assert_eq!(d.forget_walk, tick == 0, "only initial transition to Scenario forgets walker");
            if d.forget_walk {
                sc_walker.forget();
            }
            let sc_step = scenario.step(
                ScenarioObs { using: true, hash: 0x1234_5678, able: true, here, spot },
                now_ms,
                || false,
            );
            assert_eq!(sc_step, ScenarioStep::Approach);
            let plan = sc_walker.step(
                &FootObs { here, target_pos: spot, now_ms, ..FootObs::default() },
                &tune,
            );
            if matches!(plan.order, FootOrder::GoStraight(_)) {
                sc_go_count += 1;
            }
        }
        assert_eq!(
            sc_go_count, normal_go_count,
            "60 Hz static 3 m Scenario Approach must match normal path (1 GoStraight, not 60)"
        );
        assert!(sc_walker.is_walking());
        assert!(sc_walker.wants_go_status(), "steady approach must advance age_ticks to arm task-status probe");
    }

    #[test]
    fn steady_fallback_approaches_and_swim_preserve_order_memory() {
        use crate::loco::{FootObs, FootOrder, FootWalker, SwimWalker};
        use crate::walk::{ClimbObs, MoveGuard, StanceController, Tune, swim_plan};
        use coop_ipc::RemotePlayerSlot;

        let tune = Tune::DEFAULT;
        let dt_ms = 1_000.0 / 60.0;

        // 1. Far Ladder approach on land (6 m >= CLIMB_ALIGN_MAX_M): 1 GoStraight over 60 ticks.
        let mut arb = PedAnimArbiter::default();
        let mut walker = FootWalker::default();
        let mut stance = StanceController::default();
        let mut go_count = 0usize;
        for tick in 0..60 {
            let now_ms = tick as f64 * dt_ms;
            let d = arb.step(&OnFootInput {
                flags: pflag::CLIMBING,
                move_sub: mflag::LADDER,
                climb_holding: stance.climb_holding(now_ms),
                ..base_input()
            });
            assert_eq!(d.mode, OnFootMode::Ladder);
            assert_eq!(d.forget_walk, tick == 0);
            if d.forget_walk {
                walker.forget();
            }
            let climb = stance.step_climb(
                ClimbObs {
                    flags: pflag::CLIMBING,
                    move_sub: mflag::LADDER,
                    guard: MoveGuard::default(),
                    here: [0.0, 0.0, 1.0],
                    target: [0.0, 6.0, 1.0],
                    vel: [0.0; 3],
                    heading: 0.0,
                    walking: walker.is_walking(),
                    actual_speed: 2.0,
                },
                now_ms,
            );
            assert!(!climb.hold_walk, "far ladder (> 4.5 m) falls through to approach locomotion");
            let plan = walker.step(
                &FootObs { here: [0.0, 0.0, 1.0], target_pos: [0.0, 6.0, 1.0], now_ms, ..FootObs::default() },
                &tune,
            );
            if matches!(plan.order, FootOrder::GoStraight(_)) {
                go_count += 1;
            }
        }
        assert_eq!(go_count, 1, "far Ladder land approach emits 1 GoStraight in 1 s");

        // 2. Far Parkour approach on land (6 m >= CLIMB_ALIGN_MAX_M): 1 GoStraight over 60 ticks.
        let mut arb = PedAnimArbiter::default();
        let mut walker = FootWalker::default();
        let mut stance = StanceController::default();
        let mut go_count = 0usize;
        for tick in 0..60 {
            let now_ms = tick as f64 * dt_ms;
            let d = arb.step(&OnFootInput {
                flags: pflag::CLIMBING,
                climb_holding: stance.climb_holding(now_ms),
                ..base_input()
            });
            assert_eq!(d.mode, OnFootMode::Parkour);
            assert_eq!(d.forget_walk, tick == 0);
            if d.forget_walk {
                walker.forget();
            }
            let climb = stance.step_climb(
                ClimbObs {
                    flags: pflag::CLIMBING,
                    move_sub: 0,
                    guard: MoveGuard::default(),
                    here: [0.0, 0.0, 1.0],
                    target: [0.0, 6.0, 1.0],
                    vel: [0.0; 3],
                    heading: 0.0,
                    walking: walker.is_walking(),
                    actual_speed: 2.0,
                },
                now_ms,
            );
            assert!(!climb.hold_walk);
            let plan = walker.step(
                &FootObs { here: [0.0, 0.0, 1.0], target_pos: [0.0, 6.0, 1.0], now_ms, ..FootObs::default() },
                &tune,
            );
            if matches!(plan.order, FootOrder::GoStraight(_)) {
                go_count += 1;
            }
        }
        assert_eq!(go_count, 1, "far Parkour approach emits 1 GoStraight in 1 s");

        // 3. Steady Aim fallback (aiming() returns false): 1 GoStraight over 60 ticks.
        let mut arb = PedAnimArbiter::default();
        let mut walker = FootWalker::default();
        let mut go_count = 0usize;
        for tick in 0..60 {
            let now_ms = tick as f64 * dt_ms;
            let d = arb.step(&OnFootInput { flags: pflag::AIM, ..base_input() });
            assert_eq!(d.mode, OnFootMode::Aim);
            assert_eq!(d.forget_walk, tick == 0);
            if d.forget_walk {
                walker.forget();
            }
            let plan = walker.step(
                &FootObs { here: [0.0, 0.0, 1.0], target_pos: [0.0, 3.0, 1.0], now_ms, ..FootObs::default() },
                &tune,
            );
            if matches!(plan.order, FootOrder::GoStraight(_)) {
                go_count += 1;
            }
        }
        assert_eq!(go_count, 1, "steady Aim fallback emits 1 GoStraight in 1 s");

        // 4. Steady Swim (and far water Ladder approach): 1 swim GoStraight + 60 continuous blend updates.
        let mut arb = PedAnimArbiter::default();
        let mut swim_walker = SwimWalker::default();
        let slot = RemotePlayerSlot { pos: [0.0, 3.0, 0.0], flags: pflag::SWIMMING, ..RemotePlayerSlot::default() };
        let mut swim_orders = 0usize;
        let mut blend_ticks = 0usize;
        for tick in 0..60 {
            let now_ms = tick as f64 * dt_ms;
            let d = arb.step(&OnFootInput {
                flags: pflag::SWIMMING,
                guard: MoveGuard { swimming: true, ..MoveGuard::default() },
                ..base_input()
            });
            assert_eq!(d.mode, OnFootMode::Swim);
            assert_eq!(d.forget_walk, tick == 0);
            if d.forget_walk {
                swim_walker.forget();
            }
            let swim = swim_plan(&slot, [0.0, 0.0, 0.0], 0.0, &tune);
            let step = swim_walker.step(swim.walk, swim.blend, false, now_ms, &tune);
            if step.order.is_some() {
                swim_orders += 1;
            }
            if step.desired_blend.is_some() {
                blend_ticks += 1;
            }
        }
        assert_eq!(swim_orders, 1, "steady static 3 m swim emits 1 GoStraight (not ~9 Hz spam)");
        assert_eq!(blend_ticks, 60, "continuous swim move-blend runs every tick");
        assert!(swim_walker.wants_go_status());
    }

    #[test]
    fn handoffs_exits_teleports_and_interrupted_tasks_invalidate_cached_orders() {
        use crate::loco::{FootObs, FootOrder, FootWalker, SwimWalker};
        use crate::scenario::{ScenarioObs, ScenarioPlayback, ScenarioStep};
        use crate::walk::{MoveGuard, Tune, swim_plan};
        use coop_ipc::RemotePlayerSlot;

        let tune = Tune::DEFAULT;
        let here = [0.0, 0.0, 1.0];
        let spot = [0.0, 3.0, 1.0];

        // 1. Steady Scenario Approach -> interrupted native task -> immediate recovery after 2 confirmations.
        let mut arb = PedAnimArbiter::default();
        let mut walker = FootWalker::default();
        let mut scenario = ScenarioPlayback::default();
        for tick in 0..4 {
            let now_ms = tick as f64 * 16.0;
            let d = arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
            if d.forget_walk {
                walker.forget();
            }
            let p = walker.step(&FootObs { here, target_pos: spot, now_ms, ..FootObs::default() }, &tune);
            assert_eq!(matches!(p.order, FootOrder::GoStraight(_)), tick == 0);
        }
        assert!(walker.wants_go_status());
        let d_i1 = arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
        assert!(!d_i1.forget_walk);
        let p_i1 = walker.step(
            &FootObs { here, target_pos: spot, go_task_ended: true, now_ms: 64.0, ..FootObs::default() },
            &tune,
        );
        assert_eq!(p_i1.order, FootOrder::None, "1st task-ended tick waits for confirmation");
        let p_i2 = walker.step(
            &FootObs { here, target_pos: spot, go_task_ended: true, now_ms: 80.0, ..FootObs::default() },
            &tune,
        );
        assert!(matches!(p_i2.order, FootOrder::GoStraight(_)), "2nd task-ended tick reissues immediately");

        // 2. Teleport within steady Scenario Approach invalidates cached walker so next tick replans cleanly.
        walker.forget();
        assert!(!walker.is_walking());
        let d_tp = arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
        assert!(!d_tp.forget_walk);
        let p_tp = walker.step(
            &FootObs { here: spot, target_pos: spot, now_ms: 96.0, ..FootObs::default() },
            &tune,
        );
        assert_eq!(p_tp.order, FootOrder::StandStill, "post-teleport at target settles immediately");

        // 3. Genuine exit (Scenario -> Locomotion) invalidates cached order and replans fresh locomotion.
        let p_walk = walker.step(
            &FootObs { here, target_pos: spot, now_ms: 112.0, ..FootObs::default() },
            &tune,
        );
        assert!(matches!(p_walk.order, FootOrder::GoStraight(_)));
        let exit_sc = arb.step(&base_input());
        assert_eq!(exit_sc.mode, OnFootMode::Locomotion);
        assert!(exit_sc.changed && exit_sc.exit_scenario && exit_sc.forget_walk);
        walker.forget();
        let after_exit = walker.step(
            &FootObs { here, target_pos: spot, now_ms: 128.0, ..FootObs::default() },
            &tune,
        );
        assert!(matches!(after_exit.order, FootOrder::GoStraight(_)), "fresh order after Scenario exit");

        // 4. Genuine handoffs (Locomotion -> Scenario -> Aim -> Melee -> Locomotion) invalidate orders;
        //    non-fallback exclusive modes keep forget_walk=true even on steady ticks.
        let to_sc = arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
        assert!(to_sc.changed && to_sc.forget_walk);
        walker.forget();
        let _ = walker.step(&FootObs { here, target_pos: spot, now_ms: 144.0, ..FootObs::default() }, &tune);
        assert!(walker.is_walking());

        // Intra-mode Scenario Approach -> Scenario Start invalidates walk order.
        let sc_start = scenario.step(
            ScenarioObs { using: true, hash: 0xABCD, able: true, here: [0.0, 2.5, 1.0], spot },
            160.0,
            || true,
        );
        assert_eq!(sc_start, ScenarioStep::Start(0xABCD));
        walker.forget();
        assert!(!walker.is_walking());

        // Scenario -> Aim handoff.
        let to_aim = arb.step(&OnFootInput { flags: pflag::AIM | pflag::SCENARIO, ..base_input() });
        assert_eq!(to_aim.mode, OnFootMode::Aim);
        assert!(to_aim.changed && to_aim.exit_scenario && to_aim.forget_walk);

        // Aim -> Melee handoff, and steady Melee keeps forget_walk=true.
        let to_melee = arb.step(&OnFootInput { flags: pflag::MELEE | pflag::AIM, ..base_input() });
        assert_eq!(to_melee.mode, OnFootMode::Melee);
        assert!(to_melee.changed && to_melee.forget_walk);
        let steady_melee = arb.step(&OnFootInput { flags: pflag::MELEE, ..base_input() });
        assert_eq!(steady_melee.mode, OnFootMode::Melee);
        assert!(!steady_melee.changed && steady_melee.forget_walk, "non-fallback modes stay forgotten");

        // Reload, Jump, CrouchTransition, Ragdoll, Downed also keep forget_walk=true on steady ticks.
        for (input, expected) in [
            (OnFootInput { reloading: true, ..base_input() }, OnFootMode::Reload),
            (OnFootInput { flags: pflag::JUMPING, ..base_input() }, OnFootMode::Jump),
            (OnFootInput { crouch_transition: true, ..base_input() }, OnFootMode::CrouchTransition),
            (OnFootInput { flags: pflag::RAGDOLL, ..base_input() }, OnFootMode::Ragdoll),
            (OnFootInput { downed: true, ..base_input() }, OnFootMode::Downed),
        ] {
            let enter = arb.step(&input);
            assert_eq!(enter.mode, expected);
            assert!(enter.forget_walk);
            let steady = arb.step(&input);
            assert_eq!(steady.mode, expected);
            assert!(!steady.changed && steady.forget_walk);
        }

        // 5. Swim interrupted native task + Swim -> Ladder handoff + Swim -> Locomotion exit.
        let mut swim_arb = PedAnimArbiter::default();
        let mut swim_walker = SwimWalker::default();
        let slot = RemotePlayerSlot { pos: [0.0, 3.0, 0.0], flags: pflag::SWIMMING, ..RemotePlayerSlot::default() };
        for tick in 0..4 {
            let now_ms = 500.0 + tick as f64 * 16.0;
            let d = swim_arb.step(&OnFootInput {
                flags: pflag::SWIMMING,
                guard: MoveGuard { swimming: true, ..MoveGuard::default() },
                ..base_input()
            });
            if d.forget_walk {
                swim_walker.forget();
            }
            let swim = swim_plan(&slot, [0.0, 0.0, 0.0], 0.0, &tune);
            let step = swim_walker.step(swim.walk, swim.blend, false, now_ms, &tune);
            assert_eq!(step.order.is_some(), tick == 0);
        }
        assert!(swim_walker.wants_go_status());
        let swim = swim_plan(&slot, [0.0, 0.0, 0.0], 0.0, &tune);
        assert!(swim_walker.step(swim.walk, swim.blend, true, 564.0, &tune).order.is_none());
        assert!(
            swim_walker.step(swim.walk, swim.blend, true, 580.0, &tune).order.is_some(),
            "interrupted native swim task reissues immediately on 2nd confirmation tick"
        );
        // Swim -> Ladder handoff invalidates cached swim order.
        let to_ladder = swim_arb.step(&OnFootInput {
            flags: pflag::CLIMBING | pflag::SWIMMING,
            move_sub: mflag::LADDER,
            guard: MoveGuard { swimming: true, ..MoveGuard::default() },
            ..base_input()
        });
        assert_eq!(to_ladder.mode, OnFootMode::Ladder);
        assert!(to_ladder.changed && to_ladder.forget_walk);
        swim_walker.forget();
        assert!(!swim_walker.is_active());
    }

    #[test]
    fn transition_clear_guards_preserve_pre_forget_state_and_avoid_spurious_clears() {
        use crate::loco::{FootObs, FootOrder, FootWalker};
        use crate::scenario::{ScenarioObs, ScenarioPlayback, ScenarioStep};
        use crate::walk::Tune;

        let tune = Tune::DEFAULT;
        let spot = [0.0, 0.0, 1.0];

        // 1. Standing -> Crouch / Jump / Ladder / Parkour / Swim idle:
        //    OrderSnapshot captured BEFORE forget_walk preserves standing/walking/swimming flags.
        let mut arb = PedAnimArbiter::default();
        let mut walker = FootWalker::default();
        let p0 = walker.step(&FootObs { here: spot, target_pos: spot, now_ms: 100.0, ..FootObs::default() }, &tune);
        assert_eq!(p0.order, FootOrder::StandStill);
        assert!(walker.is_standing());

        let snap_stand = OrderSnapshot { standing: walker.is_standing(), walking: walker.is_walking(), swimming: false };
        let d_crouch = arb.step(&OnFootInput { crouch_transition: true, ..base_input() });
        assert!(d_crouch.forget_walk);
        walker.forget();
        assert!(!walker.is_standing(), "walker itself was wiped by forget_walk");
        assert!(should_clear_before_crouch(snap_stand), "Standing -> Crouch breaks TaskStandStill(-1)");
        assert!(should_clear_before_jump(snap_stand), "Standing -> Jump breaks TaskStandStill(-1)");
        assert!(should_clear_before_climb(snap_stand, true, false, false, false), "Standing -> Ladder breaks TaskStandStill(-1)");
        assert!(should_clear_before_climb(snap_stand, false, false, false, false), "Standing -> Parkour breaks TaskStandStill(-1)");
        assert!(should_clear_before_swim_idle(snap_stand), "Standing -> Swim idle breaks TaskStandStill(-1)");

        // Running -> Crouch / Jump / Parkour keeps running momentum; Running/Swimming -> Ladder clears for latch.
        let snap_run = OrderSnapshot { standing: false, walking: true, swimming: false };
        assert!(!should_clear_before_crouch(snap_run));
        assert!(!should_clear_before_jump(snap_run), "Running -> Jump must keep running momentum");
        assert!(!should_clear_before_climb(snap_run, false, false, false, false), "Running -> Parkour keeps momentum");
        assert!(should_clear_before_climb(snap_run, true, false, false, false), "Running -> Ladder clears GoStraight");
        let snap_swim = OrderSnapshot { standing: false, walking: false, swimming: true };
        assert!(should_clear_before_climb(snap_swim, true, false, true, false), "Swim -> Ladder first mount clears swim task");
        assert!(
            !should_clear_before_climb(OrderSnapshot::default(), true, true, true, false),
            "Water-to-ladder instant retry must not repeatedly ClearPedTasks while swimming"
        );

        // 2. Normal Scenario Exit: ScenarioStep::Exit runs once on Tick N; Tick N+1 Scenario -> Locomotion
        //    must NOT issue a duplicate ClearPedTasks or cancel the new walk.
        let mut sc_arb = PedAnimArbiter::default();
        let mut sc = ScenarioPlayback::default();
        let _ = sc_arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
        let start = sc.step(ScenarioObs { using: true, hash: 0x1111, able: true, here: spot, spot }, 1_000.0, || true);
        assert_eq!(start, ScenarioStep::Start(0x1111));

        // Tick N: pflag::SCENARIO drops while scenario.active() is still Some -> stays in Scenario to run Exit once.
        let d_n = sc_arb.step(&OnFootInput { scenario_active: sc.active().is_some(), ..base_input() });
        assert_eq!(d_n.mode, OnFootMode::Scenario);
        assert!(!d_n.exit_scenario);
        let step_n = sc.step(ScenarioObs { using: false, hash: 0, able: true, here: spot, spot }, 1_016.0, || true);
        assert_eq!(step_n, ScenarioStep::Exit);
        assert!(sc.active().is_none());

        // Tick N+1: scenario_active is now false -> Scenario -> Locomotion fires decision.exit_scenario,
        //           but native exit guard returns false so no duplicate exit/ClearPedTasks occurs.
        let d_n1 = sc_arb.step(&OnFootInput { scenario_active: sc.active().is_some(), ..base_input() });
        assert_eq!(d_n1.mode, OnFootMode::Locomotion);
        assert!(d_n1.exit_scenario);
        assert!(
            !should_clear_scenario_on_exit(sc.active().is_some(), false),
            "already-exited scenario must not fire a second ClearPedTasks on tick N+1"
        );

        // 3. Cancelled Scenario Approach (scenario never started) -> zero native scenario exit/clear.
        let mut app_arb = PedAnimArbiter::default();
        let mut app_sc = ScenarioPlayback::default();
        let _ = app_arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
        let app = app_sc.step(
            ScenarioObs { using: true, hash: 0x2222, able: true, here: [0.0, 0.0, 1.0], spot: [0.0, 3.0, 1.0] },
            2_000.0,
            || false,
        );
        assert_eq!(app, ScenarioStep::Approach);
        let cancel = app_arb.step(&base_input());
        assert!(cancel.exit_scenario);
        assert!(!should_clear_scenario_on_exit(app_sc.active().is_some(), false));

        // Preempted active scenario or held native activity DOES clear cleanly once.
        assert!(should_clear_scenario_on_exit(true, false));
        assert!(should_clear_scenario_on_exit(false, true));

        // Aim -> Locomotion clears only when a gun aim/fire task was actually active.
        assert!(!should_clear_aim_on_exit(false, false));
        assert!(should_clear_aim_on_exit(true, false));
        assert!(should_clear_aim_on_exit(false, true));
    }

    fn frame_schedule(kind: &str, duration_ms: f64) -> Vec<f64> {
        let mut times = Vec::new();
        let mut t = 0.0_f64;
        let irregular = [8.0, 33.0, 12.0, 55.0, 16.0, 120.0, 10.0, 45.0];
        let mut idx = 0usize;
        while t <= duration_ms + 1e-6 {
            times.push(t);
            let dt = match kind {
                "30hz" => 1_000.0 / 30.0,
                "60hz" => 1_000.0 / 60.0,
                "100hz" => 10.0,
                "irregular" => {
                    let step = irregular[idx % irregular.len()];
                    idx += 1;
                    step
                }
                other => panic!("unknown schedule {other}"),
            };
            t += dt;
        }
        times
    }

    #[test]
    fn multi_rate_and_irregular_frames_keep_transitions_bounded_without_per_tick_spam() {
        use crate::loco::{CrouchController, CrouchStep, FootObs, FootOrder, FootWalker, JumpController, SwimWalker, TaskGate};
        use crate::scenario::{ScenarioObs, ScenarioPlayback, ScenarioStep};
        use crate::walk::{ClimbObs, MoveGuard, StanceController, Tune, swim_plan};
        use coop_ipc::RemotePlayerSlot;

        let tune = Tune::DEFAULT;
        let gate = TaskGate { present: true, ..TaskGate::default() };

        for schedule in ["30hz", "60hz", "100hz", "irregular"] {
            let mut arb = PedAnimArbiter::default();
            let mut walker = FootWalker::default();
            let mut swim_walker = SwimWalker::default();
            let mut crouch = CrouchController::default();
            let mut jump = JumpController::default();
            let mut stance = StanceController::default();
            let mut scenario = ScenarioPlayback::default();

            // Phase A (1.0 s): steady sprint North at 5.0 m/s -> bounded renewals, never per-tick spam.
            let mut sprint_orders = 0usize;
            let mut t_end_a = 0.0;
            for t in frame_schedule(schedule, 1_000.0) {
                t_end_a = t;
                let s = (t / 1_000.0) as f32;
                let d = arb.step(&base_input());
                assert_eq!(d.mode, OnFootMode::Locomotion);
                if d.forget_walk {
                    walker.forget();
                }
                let plan = walker.step(
                    &FootObs {
                        here: [0.0, (5.0 * s - 0.8).max(0.0), 1.0],
                        facing: 0.0,
                        target_pos: [0.0, 5.0 * s + 1.2, 1.0],
                        target_vel: [0.0, 5.0, 0.0],
                        target_heading: 0.0,
                        target_move_speed: 5.0,
                        sprinting: true,
                        now_ms: t,
                        ..FootObs::default()
                    },
                    &tune,
                );
                if matches!(plan.order, FootOrder::GoStraight(_)) {
                    sprint_orders += 1;
                }
            }
            assert!(
                (1..=6).contains(&sprint_orders),
                "{schedule}: 1 s sprint should stay bounded (1..=6 GoStraight), got {sprint_orders}"
            );

            // Phase B (1.0 s): pause & stop -> single StandStill, move_rate restored to 1.0, zero idle spam.
            let mut stand_orders = 0usize;
            let mut extra_orders = 0usize;
            let mut rate_restored = false;
            let mut t_end_b = t_end_a;
            let stop_spot = [0.0, 6.2, 1.0];
            for dt in frame_schedule(schedule, 1_000.0) {
                let t = t_end_a + 16.0 + dt;
                t_end_b = t;
                let paused = dt < 600.0;
                let d = arb.step(&OnFootInput { flags: if paused { pflag::PAUSED } else { 0 }, ..base_input() });
                assert_eq!(d.mode, OnFootMode::Locomotion);
                let plan = walker.step(
                    &FootObs {
                        here: stop_spot,
                        facing: 0.0,
                        target_pos: stop_spot,
                        target_vel: [0.0; 3],
                        target_heading: 0.0,
                        target_move_speed: 0.0,
                        sprinting: true, // simulates preserved SPRINT flag after coast/pause
                        paused,
                        now_ms: t,
                        ..FootObs::default()
                    },
                    &tune,
                );
                if plan.move_rate == Some(1.0) {
                    rate_restored = true;
                }
                match plan.order {
                    FootOrder::StandStill => stand_orders += 1,
                    FootOrder::None => {}
                    _ => extra_orders += 1,
                }
            }
            assert!(rate_restored, "{schedule}: move_rate must restore to 1.0 on pause/stop");
            assert_eq!(stand_orders, 1, "{schedule}: StandStill must fire exactly once across pause/resume");
            assert_eq!(extra_orders, 0, "{schedule}: zero spurious GoStraight/Turn while settled");

            // Phase C: Standing -> Crouch ON -> confirmed -> fast Crouch OFF -> Jump -> Parkour -> Land.
            let t_c = t_end_b + 50.0;
            let prev_stand = OrderSnapshot { standing: walker.is_standing(), walking: walker.is_walking(), swimming: false };
            assert!(crouch.wants_exclusive(true, Some(0), true, t_c));
            let d_cr_on = arb.step(&OnFootInput { crouch_transition: true, ..base_input() });
            assert_eq!(d_cr_on.mode, OnFootMode::CrouchTransition);
            walker.forget();
            assert!(should_clear_before_crouch(prev_stand), "{schedule}: Standing -> Crouch clears StandStill");
            assert_eq!(crouch.step(true, Some(0), true, t_c), CrouchStep::Apply { stance: 1 });
            assert!(!crouch.wants_exclusive(true, Some(1), true, t_c + 20.0));
            let _ = arb.step(&base_input());
            // Fast toggle OFF (120 ms < CROUCH_RETRY_MS) immediately emits Apply(0).
            assert!(crouch.wants_exclusive(false, Some(1), true, t_c + 120.0));
            let d_cr_off = arb.step(&OnFootInput { crouch_transition: true, ..base_input() });
            assert_eq!(d_cr_off.mode, OnFootMode::CrouchTransition);
            assert_eq!(crouch.step(false, Some(1), true, t_c + 120.0), CrouchStep::Apply { stance: 0 });
            let _ = arb.step(&base_input());
            // Jump once, then climb mid-air -> no second jump after climb.
            let d_jmp = arb.step(&OnFootInput { flags: pflag::JUMPING, ..base_input() });
            assert_eq!(d_jmp.mode, OnFootMode::Jump);
            let ja = jump.step(true, true, gate, t_c + 300.0);
            assert!(ja.trigger);
            let d_pk = arb.step(&OnFootInput { flags: pflag::CLIMBING | pflag::JUMPING, ..base_input() });
            assert_eq!(d_pk.mode, OnFootMode::Parkour);
            jump.note_climb_activity(t_c + 360.0);
            jump.observe_remote(true);
            let ca = stance.step_climb(
                ClimbObs {
                    flags: pflag::CLIMBING,
                    guard: MoveGuard { jumping: true, ..MoveGuard::default() },
                    here: [0.0, 6.2, 1.5],
                    target: [0.0, 7.0, 2.2],
                    ..ClimbObs::default()
                },
                t_c + 360.0,
            );
            assert!(ca.climb);
            // Exit Parkour cleanly after climb finishes (> CLIMB_HOLD_MS) and clear overlap jump bit.
            let t_after_pk = t_c + 1_600.0;
            stance.observe_approach(0, [0.0, 7.2, 2.2], t_after_pk);
            assert!(!jump.step(true, true, gate, t_after_pk).trigger, "{schedule}: overlap jump bit never fires");
            jump.observe_remote(false);

            // Phase D (1.0 s): Static 3 m Scenario Approach -> Start -> Normal Exit (1 GoStraight, 1 native exit).
            let t_d0 = t_after_pk + 100.0;
            let mut approach_orders = 0usize;
            for dt in frame_schedule(schedule, 1_000.0) {
                let t = t_d0 + dt;
                let d = arb.step(&OnFootInput {
                    flags: pflag::SCENARIO,
                    scenario_active: scenario.active().is_some(),
                    ..base_input()
                });
                assert_eq!(d.mode, OnFootMode::Scenario);
                if d.forget_walk {
                    walker.forget();
                }
                let st = scenario.step(
                    ScenarioObs { using: true, hash: 0x5555, able: true, here: [0.0, 0.0, 1.0], spot: [0.0, 3.0, 1.0] },
                    t,
                    || false,
                );
                assert_eq!(st, ScenarioStep::Approach);
                let plan = walker.step(
                    &FootObs { here: [0.0, 0.0, 1.0], target_pos: [0.0, 3.0, 1.0], now_ms: t, ..FootObs::default() },
                    &tune,
                );
                if matches!(plan.order, FootOrder::GoStraight(_)) {
                    approach_orders += 1;
                }
            }
            assert_eq!(approach_orders, 1, "{schedule}: 1 s static Scenario Approach must emit 1 GoStraight");
            let t_sc_start = t_d0 + 1_100.0;
            assert_eq!(
                scenario.step(
                    ScenarioObs { using: true, hash: 0x5555, able: true, here: [0.0, 2.8, 1.0], spot: [0.0, 3.0, 1.0] },
                    t_sc_start,
                    || true,
                ),
                ScenarioStep::Start(0x5555)
            );
            walker.forget();
            // Normal exit: Tick N exits via ScenarioStep::Exit, Tick N+1 Scenario -> Locomotion does NOT double-clear.
            let mut native_exits = 0usize;
            let d_ex1 = arb.step(&OnFootInput { scenario_active: scenario.active().is_some(), ..base_input() });
            assert_eq!(d_ex1.mode, OnFootMode::Scenario);
            if scenario.step(
                ScenarioObs { using: false, hash: 0, able: true, here: [0.0, 2.8, 1.0], spot: [0.0, 3.0, 1.0] },
                t_sc_start + 50.0,
                || true,
            ) == ScenarioStep::Exit
            {
                native_exits += 1;
            }
            let d_ex2 = arb.step(&OnFootInput { scenario_active: scenario.active().is_some(), ..base_input() });
            assert_eq!(d_ex2.mode, OnFootMode::Locomotion);
            if d_ex2.exit_scenario && should_clear_scenario_on_exit(scenario.active().is_some(), false) {
                native_exits += 1;
            }
            assert_eq!(native_exits, 1, "{schedule}: normal Scenario exit must clear tasks exactly once");

            // Phase E (1.0 s): Steady Swim (1 GoStraight) -> Ladder #1 (> 1.1 s) -> Swim -> Ladder #2 native mount.
            let t_e0 = t_sc_start + 200.0;
            let swim_slot = RemotePlayerSlot { pos: [0.0, 3.0, 0.0], flags: pflag::SWIMMING, ..RemotePlayerSlot::default() };
            let mut swim_orders = 0usize;
            for dt in frame_schedule(schedule, 1_000.0) {
                let t = t_e0 + dt;
                let d = arb.step(&OnFootInput {
                    flags: pflag::SWIMMING,
                    guard: MoveGuard { swimming: true, ..MoveGuard::default() },
                    ..base_input()
                });
                assert_eq!(d.mode, OnFootMode::Swim);
                if d.forget_walk {
                    swim_walker.forget();
                }
                let swim = swim_plan(&swim_slot, [0.0, 0.0, 0.0], 0.0, &tune);
                if swim_walker.step(swim.walk, swim.blend, false, t, &tune).order.is_some() {
                    swim_orders += 1;
                }
            }
            assert_eq!(swim_orders, 1, "{schedule}: 1 s steady Swim must emit 1 GoStraight");

            let t_lad1 = t_e0 + 1_100.0;
            let lad1 = stance.step_climb(
                ClimbObs {
                    flags: pflag::CLIMBING,
                    move_sub: mflag::LADDER,
                    here: [0.0, 0.0, 1.0],
                    target: [0.0, 0.4, 1.6],
                    vel: [0.0, 0.0, 1.2],
                    ..ClimbObs::default()
                },
                t_lad1,
            );
            assert!(lad1.climb && lad1.ladder_cmd.is_some());
            stance.observe_approach(pflag::SWIMMING, [0.0, 1.0, 0.0], t_lad1 + 3_000.0);
            let lad2 = stance.step_climb(
                ClimbObs {
                    flags: pflag::CLIMBING,
                    move_sub: mflag::LADDER,
                    here: [5.0, 0.0, 1.0],
                    target: [5.0, 0.4, 1.6],
                    vel: [0.0, 0.0, 1.2],
                    ..ClimbObs::default()
                },
                t_lad1 + 10_000.0,
            );
            assert!(
                lad2.climb && lad2.ladder_cmd.is_some() && lad2.ladder_track.is_none(),
                "{schedule}: Ladder #2 must mount natively after > 1.1 s Ladder #1"
            );
        }
    }

    #[test]
    fn multi_rate_and_irregular_frames_recover_genuine_interrupted_tasks_only() {
        use crate::loco::{FootObs, FootOrder, FootWalker, SwimWalker, TURN_RETRY_MS};
        use crate::walk::{MoveGuard, Tune, swim_plan};
        use coop_ipc::RemotePlayerSlot;

        let tune = Tune::DEFAULT;
        let here = [0.0, 0.0, 1.0];
        let spot = [0.0, 3.0, 1.0];
        let swim_slot = RemotePlayerSlot { pos: [0.0, 3.0, 0.0], flags: pflag::SWIMMING, ..RemotePlayerSlot::default() };

        for schedule in ["30hz", "60hz", "100hz", "irregular"] {
            let times = frame_schedule(schedule, 600.0);
            assert!(times.len() >= 12);

            // 1. FootWalker in steady Scenario Approach: ignores 1-tick glitch, recovers immediately on 2-tick interruption.
            let mut arb = PedAnimArbiter::default();
            let mut walker = FootWalker::default();
            let mut go_ticks = Vec::new();
            for (idx, &t) in times.iter().enumerate() {
                let d = arb.step(&OnFootInput { flags: pflag::SCENARIO, ..base_input() });
                if d.forget_walk {
                    walker.forget();
                }
                // Tick 4: isolated 1-tick glitch. Ticks 7 & 8: genuine 2-tick native interruption.
                let go_ended = walker.wants_go_status() && (idx == 4 || idx == 7 || idx == 8);
                let plan = walker.step(
                    &FootObs { here, target_pos: spot, go_task_ended: go_ended, now_ms: t, ..FootObs::default() },
                    &tune,
                );
                if matches!(plan.order, FootOrder::GoStraight(_)) {
                    go_ticks.push(idx);
                }
            }
            assert_eq!(
                go_ticks,
                vec![0, 8],
                "{schedule}: FootWalker must issue on tick 0, ignore 1-tick glitch (4), and recover on 2nd ended tick (8)"
            );

            // 2. SwimWalker in steady Swim: ignores 1-tick glitch, recovers immediately on 2-tick interruption.
            let mut s_arb = PedAnimArbiter::default();
            let mut sw = SwimWalker::default();
            let mut swim_ticks = Vec::new();
            for (idx, &t) in times.iter().enumerate() {
                let d = s_arb.step(&OnFootInput {
                    flags: pflag::SWIMMING,
                    guard: MoveGuard { swimming: true, ..MoveGuard::default() },
                    ..base_input()
                });
                if d.forget_walk {
                    sw.forget();
                }
                let swim = swim_plan(&swim_slot, [0.0, 0.0, 0.0], 0.0, &tune);
                let go_ended = sw.wants_go_status() && (idx == 4 || idx == 7 || idx == 8);
                if sw.step(swim.walk, swim.blend, go_ended, t, &tune).order.is_some() {
                    swim_ticks.push(idx);
                }
            }
            assert_eq!(
                swim_ticks,
                vec![0, 8],
                "{schedule}: SwimWalker must issue on tick 0, ignore 1-tick glitch (4), and recover on 2nd ended tick (8)"
            );

            // 3. Standing turn (TASK_ACHIEVE_HEADING): recovers on genuine 2-tick interruption once TURN_RETRY_MS passes.
            let mut w_turn = FootWalker::default();
            let mut turn_reissues = 0usize;
            for &t in &frame_schedule(schedule, 600.0) {
                let ended = w_turn.wants_turn_status() && t >= TURN_RETRY_MS;
                let plan = w_turn.step(
                    &FootObs {
                        here: spot,
                        facing: 0.0,
                        target_pos: spot,
                        target_heading: 1.5,
                        turn_task_ended: ended,
                        now_ms: t,
                        ..FootObs::default()
                    },
                    &tune,
                );
                if matches!(plan.order, FootOrder::AchieveHeading { .. }) {
                    turn_reissues += 1;
                }
            }
            assert_eq!(
                turn_reissues, 2,
                "{schedule}: standing turn issues once initially and retries once after genuine interruption >= TURN_RETRY_MS"
            );
        }
    }

    #[test]
    fn multi_rate_and_irregular_frames_honor_vehicle_exit_grace_and_pause_resume() {
        use crate::loco::{FootObs, FootWalker};
        use crate::walk::{POST_VEH_EXIT_GRACE_MS, STUCK_MS, STUCK_RELOCATE_COOLDOWN_MS, StuckWatch, Tune};

        let tune = Tune::DEFAULT;
        let blocked_here = [0.0, 0.0, 1.0];
        let target = [0.0, 2.5, 1.0];

        for schedule in ["30hz", "60hz", "100hz", "irregular"] {
            // Combat OFF: vehicle exit grace must still suppress stuck recovery across all rates.
            let mut arb = PedAnimArbiter::default();
            let mut walker = FootWalker::default();
            let mut stuck = StuckWatch::default();
            let t_exit = 1_000.0;
            stuck.pause_for_vehicle_exit(t_exit);

            let mut relocations = Vec::new();
            for dt in frame_schedule(schedule, 5_500.0) {
                let now = t_exit + dt;
                let d = arb.step(&OnFootInput { combat_on: false, ..base_input() });
                assert_eq!(d.mode, OnFootMode::Locomotion);
                assert!(!stuck.paused(now), "{schedule}: combat pause must stay false when combat_on is false");

                if stuck.step(blocked_here, target, walker.is_walking(), now) {
                    relocations.push(now);
                    walker.forget();
                    continue;
                }
                let _ = walker.step(
                    &FootObs { here: blocked_here, target_pos: target, now_ms: now, ..FootObs::default() },
                    &tune,
                );
            }

            assert_eq!(
                relocations.len(),
                1,
                "{schedule}: expected exactly 1 post-grace relocation in 5.5 s window, got {relocations:?}"
            );
            let first_reloc = relocations[0];
            assert!(
                first_reloc >= t_exit + POST_VEH_EXIT_GRACE_MS + STUCK_MS,
                "{schedule}: relocation at {first_reloc} violated vehicle grace ({POST_VEH_EXIT_GRACE_MS}) + STUCK_MS ({STUCK_MS})"
            );
            // Verify cooldown suppresses any immediate back-to-back warp after the first relocation.
            assert!(
                !stuck.step(blocked_here, target, true, first_reloc + STUCK_RELOCATE_COOLDOWN_MS - 1.0),
                "{schedule}: relocate cooldown must hold after first relocation"
            );

            // Pause/resume after vehicle exit when settled: zero warps across a 2 s pause + immediate resume.
            let mut sw_pause = StuckWatch::default();
            let mut w_pause = FootWalker::default();
            sw_pause.pause_for_vehicle_exit(0.0);
            for dt in frame_schedule(schedule, 2_000.0) {
                let paused = (200.0..1_900.0).contains(&dt);
                let here = if dt < 200.0 { blocked_here } else { target };
                let _ = w_pause.step(
                    &FootObs { here, target_pos: target, paused, now_ms: dt, ..FootObs::default() },
                    &tune,
                );
                assert!(
                    !sw_pause.step(here, target, w_pause.is_walking(), dt),
                    "{schedule}: settled pause/resume after vehicle exit must never warp (t={dt})"
                );
            }
            // Sudden resume walking 2.5 m away on first frame after pause must arm a fresh anchor, never instant-warp.
            assert!(
                !sw_pause.step(blocked_here, target, true, 2_050.0),
                "{schedule}: first frame after pause/resume must arm a fresh anchor, not instant-warp"
            );
        }
    }

    #[test]
    fn full_vehicle_exit_transition_respects_settle_hold_jump_suppress_grace_and_resumes_cleanly() {
        use crate::loco::{FootObs, FootOrder, FootWalker, JumpController, POST_VEH_EXIT_JUMP_SUPPRESS_MS, TaskGate};
        use crate::walk::{
            BoardingObs, BoardingStep, EXIT_GRACE_WARP_M, EXIT_SETTLE_HOLD_MS, LEAVE_FLAGS_NORMAL, POST_VEH_EXIT_GRACE_MS,
            STUCK_MS, StuckObs, StuckWatch, Tune, VehicleBoarding, allow_curb_assist, effective_warp_limit,
            suppress_large_gap_during_veh_grace,
        };

        let tune = Tune::DEFAULT;
        let dt = 1_000.0 / 60.0;
        let gate = TaskGate::from_guard(true, MoveGuard::default());
        let mut boarding = VehicleBoarding::default();
        let mut stuck = StuckWatch::default();
        let mut jump = JumpController::default();
        let mut arb = PedAnimArbiter::default();
        let mut walker = FootWalker::default();

        // 1. Seated in shared car (#7).
        let seated_obs = BoardingObs {
            want_in_vehicle: true,
            vehicle_net_id: 7,
            seat: -1,
            vehicle_present: true,
            in_target_seat: true,
            getting_in: false,
            in_any_vehicle: true,
            dist_to_vehicle: Some(0.0),
            vehicle_speed: 2.0,
            gap_to_slot: 0.2,
            is_boat: false,
            swimming: false,
        };
        assert_eq!(boarding.step(seated_obs, 1_000.0), BoardingStep::Seated { net_id: 7, seat: -1, newly_seated: true });
        stuck.pause_for_vehicle_exit(1_000.0);

        // 2. Remote drops IN_VEHICLE while pflag::JUMPING flickers high on vehicle exit.
        let t_start_exit = 1_100.0;
        assert_eq!(
            boarding.step(
                BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, ..seated_obs },
                t_start_exit,
            ),
            BoardingStep::StartExit { leave_flags: LEAVE_FLAGS_NORMAL }
        );
        stuck.pause_for_vehicle_exit(t_start_exit);
        jump.note_vehicle_exit(t_start_exit, true);

        // 3. Exiting animation plays for 500 ms while in_any_vehicle stays true.
        for i in 1..=30 {
            let t = t_start_exit + f64::from(i) * dt;
            assert_eq!(
                boarding.step(
                    BoardingObs { want_in_vehicle: false, vehicle_net_id: 0, in_target_seat: false, gap_to_slot: 3.0, ..seated_obs },
                    t,
                ),
                BoardingStep::Exiting
            );
            stuck.pause_for_vehicle_exit(t);
            jump.observe_remote(true);
        }

        // 4. Detach tick (in_any_vehicle flips false) with pflag::JUMPING still set:
        //    FinishExit returns early (0 walk/jump tasks), arms 350 ms settle hold + 1800 ms grace + 600 ms jump suppress.
        let t_detach = t_start_exit + 31.0 * dt;
        assert_eq!(
            boarding.step(
                BoardingObs {
                    want_in_vehicle: false,
                    vehicle_net_id: 0,
                    in_target_seat: false,
                    in_any_vehicle: false,
                    gap_to_slot: 3.0,
                    ..seated_obs
                },
                t_detach,
            ),
            BoardingStep::FinishExit { warp_out: false, cancel_entry: false }
        );
        stuck.pause_for_vehicle_exit(t_detach);
        walker.forget();
        jump.note_vehicle_exit(t_detach, true);
        assert!(boarding.exit_settle_holding(t_detach));

        // 5. Simulate 5.5 s at 60 Hz after detach:
        //    - 0..350 ms: exit_settle_holding keeps hands off primary tasks (0 walks, 0 jumps).
        //    - 350..1800 ms: Locomotion resumes smoothly; jump still suppressed until 600 ms;
        //      warp limit expanded to 28 m; LargeGapRecovery suppressed at 26 m; curb assist off; 0 stuck warps.
        //    - > 1800 ms: blocked stand-in recovers genuinely once after STUCK_MS, and genuine new jump fires cleanly!
        let mut tasks_during_settle = 0usize;
        let mut jumps_during_grace_window = 0usize;
        let mut walks_during_grace = 0usize;
        let mut warps_during_grace = 0usize;
        let mut post_grace_warps = 0usize;
        let mut genuine_post_exit_jumps = 0usize;
        let mut here = [0.0, 0.0, 1.0];
        let target = [0.0, 3.0, 1.0];

        for i in 1..=330 {
            let t = t_detach + f64::from(i) * dt;
            let elapsed = t - t_detach;
            let veh_grace = stuck.vehicle_grace_active(t);

            if elapsed < POST_VEH_EXIT_GRACE_MS - 1.0 {
                assert!(veh_grace, "veh_grace must remain active at +{elapsed:.1} ms");
                assert_eq!(effective_warp_limit(tune.warp_m, false, veh_grace), EXIT_GRACE_WARP_M);
                assert!(suppress_large_gap_during_veh_grace(26.0, veh_grace));
                assert!(!allow_curb_assist(false, veh_grace), "curb assist must stay off during vehicle grace");
            }

            // Simulate noisy pflag::JUMPING high through 500 ms, dropping at 500..700 ms, then genuine jump at 2200 ms.
            let remote_jumping = elapsed < 500.0 || (2_200.0..2_300.0).contains(&elapsed);
            let flags = if remote_jumping { pflag::JUMPING } else { 0 };

            if boarding.exit_settle_holding(t) {
                assert!(elapsed < EXIT_SETTLE_HOLD_MS);
                jump.observe_remote(remote_jumping);
                continue;
            }

            let d = arb.step(&OnFootInput { flags, jump_holding: jump.is_holding(t), ..base_input() });
            if d.mode != OnFootMode::Jump {
                jump.observe_remote(remote_jumping);
            }
            if d.forget_walk {
                walker.forget();
            }

            match d.mode {
                OnFootMode::Jump => {
                    let ja = jump.step(remote_jumping, true, gate, t);
                    if ja.trigger {
                        if elapsed < POST_VEH_EXIT_JUMP_SUPPRESS_MS {
                            jumps_during_grace_window += 1;
                        } else {
                            genuine_post_exit_jumps += 1;
                        }
                    }
                    if !ja.hold_walk {
                        let plan = walker.step(
                            &FootObs { here, target_pos: target, now_ms: t, ..FootObs::default() },
                            &tune,
                        );
                        if matches!(plan.order, FootOrder::GoStraight(_)) && veh_grace {
                            walks_during_grace += 1;
                        }
                    }
                }
                OnFootMode::Locomotion => {
                    if veh_grace {
                        stuck.reset();
                    } else if stuck.step_observed(
                        StuckObs { here, target, walking: walker.is_walking(), live_speed: Some(0.0), blocker_pos: None },
                        t,
                    ) {
                        post_grace_warps += 1;
                        here = target;
                        walker.forget();
                    }
                    if stuck.step_observed(
                        StuckObs { here, target, walking: walker.is_walking(), live_speed: Some(0.0), blocker_pos: None },
                        t,
                    ) && veh_grace
                    {
                        warps_during_grace += 1;
                    }
                    let plan = walker.step(
                        &FootObs { here, target_pos: target, now_ms: t, ..FootObs::default() },
                        &tune,
                    );
                    if elapsed < EXIT_SETTLE_HOLD_MS && !matches!(plan.order, FootOrder::None) {
                        tasks_during_settle += 1;
                    }
                    if matches!(plan.order, FootOrder::GoStraight(_)) && veh_grace {
                        walks_during_grace += 1;
                    }
                }
                _ => {}
            }
        }

        assert_eq!(tasks_during_settle, 0, "0 locomotion tasks allowed during 350 ms CTaskExitVehicle settle hold");
        assert_eq!(jumps_during_grace_window, 0, "0 spurious TASK_JUMP allowed during 600 ms post-exit window");
        assert!(walks_during_grace >= 1, "locomotion must resume smoothly once 350 ms settle hold finishes");
        assert_eq!(warps_during_grace, 0, "0 stuck warps allowed during 1800 ms vehicle grace");
        assert_eq!(post_grace_warps, 1, "genuine block after 1800 ms grace + STUCK_MS must recover once");
        assert_eq!(genuine_post_exit_jumps, 1, "genuine jump after suppression window must fire cleanly");
        assert!(t_detach + POST_VEH_EXIT_GRACE_MS + STUCK_MS < t_detach + 5_500.0);
    }

    #[test]
    fn clipset_step_layered_preserves_orthogonal_clipset_across_melee() {
        let mut cs = ClipsetSync::default();
        assert_eq!(cs.step_layered(0, mflag::CLIPSET, 0x1122_3344, 0, 0x1122_3344, true), ClipsetAction::Apply(0x1122_3344));
        // During transient melee, scenario_hash carries melee action hash, but layered override keeps clipset intact!
        assert_eq!(cs.step_layered(pflag::MELEE, 0, 0x22f2_c915, 0, 0x1122_3344, true), ClipsetAction::None);
        assert_eq!(cs.applied(), 0x1122_3344);
        // Entering water still clears clipset cleanly.
        assert_eq!(cs.step_layered(pflag::SWIMMING, 0, 0, 0, 0x1122_3344, true), ClipsetAction::Reset);
        assert_eq!(cs.applied(), 0);
    }
}
