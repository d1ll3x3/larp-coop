//! Temporal coverage diagnostics by action family, transitions, cancellations,
//! and simultaneous multi-layer overlaps.
//!
//! Strictly telemetry-only and completely separated from live visual
//! observation: this module only judges whether the stand-in's read-only native
//! task trees and locomotion/stance flags echoed the remote player's families,
//! transitions, re-entries, cancellations, and concurrent overlaps in time. It
//! never commands a ped and never claims visual/rendering validation.

use std::collections::BTreeMap;

use coop_proto::{mflag, pflag};

use crate::task_mirror::{MAX_STEP_MS, MIN_REPORT_MS, REPORT_EVERY_MS, TASK_MELEE_ACTION, TASK_MELEE_COMBAT, TASK_RELOAD};

/// Bounded window (ms) within which a stand-in echo counts as matching a sender
/// transition, re-entry, or cancellation.
pub const TRANSITION_MATCH_WINDOW_MS: f64 = 800.0;

/// Verified build `1.0.2.1` semantic action families observed across ped task trees.
///
/// AI wrapper tasks (e.g., `0x157` `TASK_SHOOT_WITH_WEAPON` and `0x0e7`
/// `TASK_GO_TO_COORD_WHILE_AIMING_AT_COORD`) map to the same family as player
/// `0x152`, while `MeleeStrike` (`0x08b`) stays distinct from `MeleeCombat`
/// (`0x089`/`0x08a`/`0x18e`/`0x192`) so bare guard stance never masks a missing strike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActionFamily {
    AimFire,
    Reload,
    MeleeCombat,
    MeleeStrike,
    ScenarioActivity,
    Swim,
    ClimbJump,
    VehicleTransit,
    DuckCrouch,
    UpperItem,
}

impl ActionFamily {
    pub const ALL: [ActionFamily; 10] = [
        ActionFamily::AimFire,
        ActionFamily::Reload,
        ActionFamily::MeleeCombat,
        ActionFamily::MeleeStrike,
        ActionFamily::ScenarioActivity,
        ActionFamily::Swim,
        ActionFamily::ClimbJump,
        ActionFamily::VehicleTransit,
        ActionFamily::DuckCrouch,
        ActionFamily::UpperItem,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            ActionFamily::AimFire => "aim-fire",
            ActionFamily::Reload => "reload",
            ActionFamily::MeleeCombat => "melee-combat",
            ActionFamily::MeleeStrike => "melee-strike",
            ActionFamily::ScenarioActivity => "scenario-activity",
            ActionFamily::Swim => "swim",
            ActionFamily::ClimbJump => "climb-jump",
            ActionFamily::VehicleTransit => "vehicle-transit",
            ActionFamily::DuckCrouch => "duck-crouch",
            ActionFamily::UpperItem => "upper-item(t658)",
        }
    }

    /// Maps one verified build `1.0.2.1` task type ID into its semantic action family.
    /// Passive roots (`0x00e`, `0x00f`, `0x010`, `0x012`, `0x013`, `0x021`, `0x02e`,
    /// `0x0c7`, `0x0ee`, `0x0ff`, `0x108`) and motion tasks return `None`.
    pub const fn from_task_id(ty: u16) -> Option<ActionFamily> {
        match ty {
            // Player aim/fire + verified AI wrappers (`TaskShootWithWeapon`, `TaskGoToCoordWhileAimingAtCoord`, drive-by aim).
            0x152 | 0x157 | 0x0e7 | 0x19b | 0x0bf => Some(ActionFamily::AimFire),
            // Native weapon reload.
            TASK_RELOAD => Some(ActionFamily::Reload),
            // Melee action strike (kept distinct from bare guard so 0x08b losses stay visible).
            TASK_MELEE_ACTION => Some(ActionFamily::MeleeStrike),
            // Melee combat guard, melee movement, and verified ped-target TaskMelee wrappers (`0x18e`/`0x192`).
            TASK_MELEE_COMBAT | 0x08a | 0x18e | 0x192 => Some(ActionFamily::MeleeCombat),
            // Scenarios, scenario movement, anim scenes, and scripted anims.
            0x001 | 0x071 | 0x072 | 0x073 | 0x074 | 0x07b | 0x0a4 | 0x0e9 | 0x0ea | 0x1bf => Some(ActionFamily::ScenarioActivity),
            // Swimming & water entry.
            0x017 | 0x043 | 0x1b5 => Some(ActionFamily::Swim),
            // Climbing / vaulting.
            0x1b7 => Some(ActionFamily::ClimbJump),
            // Vehicle boarding / disembark / shuffle / vehicle movement.
            0x002 | 0x09d | 0x0a1 | 0x0b9 | 0x0ba => Some(ActionFamily::VehicleTransit),
            // Ducking / crouch action task.
            0x083 => Some(ActionFamily::DuckCrouch),
            // Secondary-tree upper-body item interaction (`t658`).
            0x162 | 0x163 => Some(ActionFamily::UpperItem),
            _ => None,
        }
    }

    /// Compact bitmask bit for fast set comparisons.
    pub const fn bit(self) -> u16 {
        1u16 << (self as u8)
    }
}

/// Simultaneous multi-layer overlap categories tracked over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverlapKind {
    /// Walking/running while crouched or carrying an active movement clipset.
    MoveAndCrouch,
    /// Walking/crouching while aiming or firing a weapon.
    LocomotionAndAim,
    /// Walking/crouching/aiming while reloading (`0x154`).
    LocomotionAndReload,
    /// Crouch stance active concurrently with weapon combat (`Aim`, `Reload`, or `Melee`).
    CrouchAndCombat,
    /// Melee combat/strike concurrent with movement (`0x08a` or active locomotion).
    MeleeAndMove,
    /// Base locomotion or duck concurrent with secondary-tree (`t658`) item interaction (`0x162`/`0x163`).
    LocomotionAndSecondaryItem,
    /// Scenario (`0x072`) / scripted anim (`0x001`) handing over to or running with an anim scene (`0x0e9`).
    ScenarioAndAnimScene,
    /// Any tick with `>= 2` simultaneous logical layers active.
    AnyMultiLayer,
}

impl OverlapKind {
    pub const ALL: [OverlapKind; 8] = [
        OverlapKind::MoveAndCrouch,
        OverlapKind::LocomotionAndAim,
        OverlapKind::LocomotionAndReload,
        OverlapKind::CrouchAndCombat,
        OverlapKind::MeleeAndMove,
        OverlapKind::LocomotionAndSecondaryItem,
        OverlapKind::ScenarioAndAnimScene,
        OverlapKind::AnyMultiLayer,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            OverlapKind::MoveAndCrouch => "move+crouch/clipset",
            OverlapKind::LocomotionAndAim => "loco+aim",
            OverlapKind::LocomotionAndReload => "loco+reload",
            OverlapKind::CrouchAndCombat => "crouch+combat",
            OverlapKind::MeleeAndMove => "melee+move",
            OverlapKind::LocomotionAndSecondaryItem => "loco+upper-item(t658)",
            OverlapKind::ScenarioAndAnimScene => "scenario+anim-scene",
            OverlapKind::AnyMultiLayer => "any-multi-layer(>=2)",
        }
    }
}

/// Read-only observation of one ped (sender or stand-in) on a single probe tick.
#[derive(Debug, Clone, Copy, Default)]
pub struct AnimSample<'a> {
    pub flags: u16,
    pub move_sub: u8,
    pub moving: bool,
    pub tasks: &'a [u16],
    /// Whether the secondary task tree (`+0x658`) is actively running a task.
    pub secondary_active: bool,
    /// Whether the ped is currently running a native reload (`IsPedReloading` or task `0x154`).
    pub reloading_native: bool,
}

impl<'a> AnimSample<'a> {
    /// Extracts the bitmask of active [`ActionFamily`] entries on this ped.
    pub fn family_mask(&self) -> u16 {
        let mut mask = 0u16;
        for &ty in self.tasks {
            if let Some(fam) = ActionFamily::from_task_id(ty) {
                mask |= fam.bit();
            }
        }
        if self.reloading_native {
            mask |= ActionFamily::Reload.bit();
        }
        if self.flags & pflag::CROUCH != 0 {
            mask |= ActionFamily::DuckCrouch.bit();
        }
        if self.flags & (pflag::JUMPING | pflag::CLIMBING) != 0 {
            mask |= ActionFamily::ClimbJump.bit();
        }
        if self.flags & pflag::SWIMMING != 0 {
            mask |= ActionFamily::Swim.bit();
        }
        if self.flags & pflag::SCENARIO != 0 {
            mask |= ActionFamily::ScenarioActivity.bit();
        }
        if self.flags & pflag::AIM != 0 {
            mask |= ActionFamily::AimFire.bit();
        }
        if self.secondary_active {
            mask |= ActionFamily::UpperItem.bit();
        }
        mask
    }

    /// Counts how many orthogonal logical layers (`base`, `stance`, `upper`, `full`) are active.
    pub fn active_layer_count(&self, fam_mask: u16) -> u8 {
        let base = self.moving || (fam_mask & ActionFamily::Swim.bit() != 0) || (self.flags & pflag::IN_VEHICLE != 0);
        let stance = (fam_mask & ActionFamily::DuckCrouch.bit() != 0) || (self.move_sub & mflag::CLIPSET != 0);
        let upper = fam_mask & (ActionFamily::AimFire.bit() | ActionFamily::Reload.bit() | ActionFamily::UpperItem.bit()) != 0;
        let full = fam_mask
            & (ActionFamily::MeleeCombat.bit()
                | ActionFamily::MeleeStrike.bit()
                | ActionFamily::ScenarioActivity.bit()
                | ActionFamily::ClimbJump.bit()
                | ActionFamily::VehicleTransit.bit())
            != 0;
        u8::from(base) + u8::from(stance) + u8::from(upper) + u8::from(full)
    }

    /// Computes active simultaneous [`OverlapKind`] bitmask.
    pub fn overlap_mask(&self, fam_mask: u16) -> u8 {
        let mut mask = 0u8;
        let stance = (fam_mask & ActionFamily::DuckCrouch.bit() != 0) || (self.move_sub & mflag::CLIPSET != 0);
        let aim = fam_mask & ActionFamily::AimFire.bit() != 0;
        let reload = fam_mask & ActionFamily::Reload.bit() != 0;
        let melee = fam_mask & (ActionFamily::MeleeCombat.bit() | ActionFamily::MeleeStrike.bit()) != 0;
        let upper_item = fam_mask & ActionFamily::UpperItem.bit() != 0;
        let has_08a = self.tasks.contains(&0x08a);
        let has_scene = self.tasks.contains(&0x0e9) || self.tasks.contains(&0x0ea) || self.tasks.contains(&0x1bf);
        let has_scen = (self.flags & pflag::SCENARIO != 0) || self.tasks.contains(&0x072) || self.tasks.contains(&0x001);

        if self.moving && stance {
            mask |= 1 << (OverlapKind::MoveAndCrouch as u8);
        }
        if (self.moving || stance) && aim {
            mask |= 1 << (OverlapKind::LocomotionAndAim as u8);
        }
        if (self.moving || stance || aim) && reload {
            mask |= 1 << (OverlapKind::LocomotionAndReload as u8);
        }
        if stance && (aim || reload || melee) {
            mask |= 1 << (OverlapKind::CrouchAndCombat as u8);
        }
        if melee && (self.moving || has_08a) {
            mask |= 1 << (OverlapKind::MeleeAndMove as u8);
        }
        if (self.moving || stance) && upper_item {
            mask |= 1 << (OverlapKind::LocomotionAndSecondaryItem as u8);
        }
        if has_scene && (has_scen || self.tasks.contains(&0x0a4)) {
            mask |= 1 << (OverlapKind::ScenarioAndAnimScene as u8);
        }
        if self.active_layer_count(fam_mask) >= 2 {
            mask |= 1 << (OverlapKind::AnyMultiLayer as u8);
        }
        mask
    }

    /// Selects the single highest-salience primary action family for ordered transition tracking.
    pub fn primary_family(fam_mask: u16) -> Option<ActionFamily> {
        const ORDER: [ActionFamily; 10] = [
            ActionFamily::MeleeStrike,
            ActionFamily::MeleeCombat,
            ActionFamily::Reload,
            ActionFamily::AimFire,
            ActionFamily::ScenarioActivity,
            ActionFamily::VehicleTransit,
            ActionFamily::ClimbJump,
            ActionFamily::Swim,
            ActionFamily::UpperItem,
            ActionFamily::DuckCrouch,
        ];
        ORDER.into_iter().find(|f| fam_mask & f.bit() != 0)
    }
}

/// Cumulative per-family temporal telemetry statistics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FamilyCoverageStats {
    pub sender_ms: f64,
    pub matched_ms: f64,
    pub extra_ms: f64,
    pub episodes_sent: u32,
    pub episodes_matched: u32,
    pub onset_latencies_ms: Vec<f64>,
    open: Option<(f64, bool)>,
    seen_before: bool,
}

impl FamilyCoverageStats {
    pub fn avg_latency_ms(&self) -> f64 {
        if self.onset_latencies_ms.is_empty() {
            0.0
        } else {
            self.onset_latencies_ms.iter().sum::<f64>() / (self.onset_latencies_ms.len() as f64)
        }
    }

    pub fn p95_latency_ms(&self) -> f64 {
        percentile_f64(&self.onset_latencies_ms, 0.95)
    }
}

/// Cumulative per-overlap temporal telemetry statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OverlapCoverageStats {
    pub sender_ms: f64,
    pub matched_ms: f64,
    pub episodes_sent: u32,
    pub episodes_matched: u32,
    open: Option<bool>,
}

/// Pending transition or cancellation awaiting stand-in echo within [`TRANSITION_MATCH_WINDOW_MS`].
#[derive(Debug, Clone, Copy)]
struct PendingTransition {
    started_ms: f64,
    target: Option<ActionFamily>,
    kind: TransitionEventKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransitionEventKind {
    Switch,
    Reentry,
    Cancel,
}

/// Aggregate transition, re-entry, and cancellation counters.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransitionCoverageStats {
    pub transitions_sent: u32,
    pub transitions_matched: u32,
    pub reentries_sent: u32,
    pub reentries_matched: u32,
    pub cancels_sent: u32,
    pub cancels_matched: u32,
    pub match_latencies_ms: Vec<f64>,
}

impl TransitionCoverageStats {
    pub fn avg_latency_ms(&self) -> f64 {
        if self.match_latencies_ms.is_empty() {
            0.0
        } else {
            self.match_latencies_ms.iter().sum::<f64>() / (self.match_latencies_ms.len() as f64)
        }
    }
}

/// Read-only temporal coverage diagnostics for one stand-in.
///
/// Explicitly separated from visual observation: measures task-tree and stance
/// telemetry across action families, transitions/re-entries/cancellations, and
/// simultaneous multi-layer overlaps.
#[derive(Debug, Clone, Default)]
pub struct AnimCoverageTracker {
    families: BTreeMap<ActionFamily, FamilyCoverageStats>,
    overlaps: BTreeMap<OverlapKind, OverlapCoverageStats>,
    transitions: TransitionCoverageStats,
    pending: Vec<PendingTransition>,
    prev_sender_primary: Option<ActionFamily>,
    prev_sender_mask: u16,
    last_ms: Option<f64>,
    last_report_ms: Option<f64>,
    ticks_with_sig: u32,
    ticks_without_sig: u32,
    dirty: bool,
}

impl AnimCoverageTracker {
    pub fn reset(&mut self) {
        *self = AnimCoverageTracker::default();
    }

    pub fn has_news(&self) -> bool {
        self.dirty
    }

    pub fn family_stats(&self, family: ActionFamily) -> Option<&FamilyCoverageStats> {
        self.families.get(&family)
    }

    pub fn overlap_stats(&self, overlap: OverlapKind) -> Option<&OverlapCoverageStats> {
        self.overlaps.get(&overlap)
    }

    pub fn transition_stats(&self) -> &TransitionCoverageStats {
        &self.transitions
    }

    /// Processes one read-only telemetry probe tick comparing sender vs. stand-in.
    pub fn step(&mut self, now_ms: f64, sender: &AnimSample<'_>, standin: &AnimSample<'_>) {
        let dt = self.last_ms.map_or(0.0, |l| now_ms - l);
        let dt = if (0.0..=MAX_STEP_MS).contains(&dt) { dt } else { 0.0 };
        self.last_ms = Some(now_ms);
        self.last_report_ms.get_or_insert(now_ms);

        if sender.tasks.is_empty() && sender.flags == 0 && !sender.moving {
            self.ticks_without_sig = self.ticks_without_sig.saturating_add(1);
            for s in self.families.values_mut() {
                s.open = None;
            }
            for o in self.overlaps.values_mut() {
                o.open = None;
            }
            self.prev_sender_primary = None;
            self.prev_sender_mask = 0;
            self.pending.clear();
            return;
        }
        self.ticks_with_sig = self.ticks_with_sig.saturating_add(1);
        self.dirty = true;

        let sender_mask = sender.family_mask();
        let standin_mask = standin.family_mask();

        // 1. Per-family temporal coverage + re-entry detection.
        for fam in ActionFamily::ALL {
            let s_on = sender_mask & fam.bit() != 0;
            let r_on = standin_mask & fam.bit() != 0;
            if s_on {
                let st = self.families.entry(fam).or_default();
                st.sender_ms += dt;
                if r_on {
                    st.matched_ms += dt;
                }
                match st.open {
                    None => {
                        st.episodes_sent = st.episodes_sent.saturating_add(1);
                        if st.seen_before {
                            self.transitions.reentries_sent = self.transitions.reentries_sent.saturating_add(1);
                            self.pending.push(PendingTransition {
                                started_ms: now_ms,
                                target: Some(fam),
                                kind: TransitionEventKind::Reentry,
                            });
                        }
                        st.seen_before = true;
                        if r_on {
                            st.episodes_matched = st.episodes_matched.saturating_add(1);
                            st.onset_latencies_ms.push(0.0);
                        }
                        st.open = Some((now_ms, r_on));
                    }
                    Some((start, false)) if r_on => {
                        st.episodes_matched = st.episodes_matched.saturating_add(1);
                        st.onset_latencies_ms.push((now_ms - start).max(0.0));
                        st.open = Some((start, true));
                    }
                    Some(_) => {}
                }
            } else {
                if let Some(st) = self.families.get_mut(&fam) {
                    st.open = None;
                }
                if r_on {
                    self.families.entry(fam).or_default().extra_ms += dt;
                }
            }
        }

        // 2. Primary family transitions and cancellations.
        let sender_primary = AnimSample::primary_family(sender_mask);
        if sender_primary != self.prev_sender_primary {
            match (self.prev_sender_primary, sender_primary) {
                (Some(_), Some(next)) => {
                    self.transitions.transitions_sent = self.transitions.transitions_sent.saturating_add(1);
                    self.pending.push(PendingTransition {
                        started_ms: now_ms,
                        target: Some(next),
                        kind: TransitionEventKind::Switch,
                    });
                }
                (Some(_), None) => {
                    self.transitions.cancels_sent = self.transitions.cancels_sent.saturating_add(1);
                    self.pending.push(PendingTransition {
                        started_ms: now_ms,
                        target: None,
                        kind: TransitionEventKind::Cancel,
                    });
                }
                (None, Some(next)) if self.prev_sender_mask != 0 => {
                    self.transitions.transitions_sent = self.transitions.transitions_sent.saturating_add(1);
                    self.pending.push(PendingTransition {
                        started_ms: now_ms,
                        target: Some(next),
                        kind: TransitionEventKind::Switch,
                    });
                }
                _ => {}
            }
            self.prev_sender_primary = sender_primary;
        }
        self.prev_sender_mask = sender_mask;

        // Resolve any pending transitions/re-entries/cancellations matched by stand-in within window.
        let standin_primary = AnimSample::primary_family(standin_mask);
        let mut keep = Vec::with_capacity(self.pending.len());
        for p in self.pending.drain(..) {
            let age = now_ms - p.started_ms;
            if age > TRANSITION_MATCH_WINDOW_MS {
                continue;
            }
            let matched = match p.target {
                Some(fam) => standin_mask & fam.bit() != 0,
                None => standin_primary.is_none(),
            };
            if matched {
                match p.kind {
                    TransitionEventKind::Switch => {
                        self.transitions.transitions_matched = self.transitions.transitions_matched.saturating_add(1);
                    }
                    TransitionEventKind::Reentry => {
                        self.transitions.reentries_matched = self.transitions.reentries_matched.saturating_add(1);
                    }
                    TransitionEventKind::Cancel => {
                        self.transitions.cancels_matched = self.transitions.cancels_matched.saturating_add(1);
                    }
                }
                self.transitions.match_latencies_ms.push(age.max(0.0));
            } else {
                keep.push(p);
            }
        }
        self.pending = keep;

        // 3. Simultaneous multi-layer overlap temporal coverage.
        let s_ov = sender.overlap_mask(sender_mask);
        let r_ov = standin.overlap_mask(standin_mask);
        for ov in OverlapKind::ALL {
            let bit = 1u8 << (ov as u8);
            let s_on = s_ov & bit != 0;
            let r_on = r_ov & bit != 0;
            if s_on {
                let st = self.overlaps.entry(ov).or_default();
                st.sender_ms += dt;
                if r_on {
                    st.matched_ms += dt;
                }
                match st.open {
                    None => {
                        st.episodes_sent = st.episodes_sent.saturating_add(1);
                        if r_on {
                            st.episodes_matched = st.episodes_matched.saturating_add(1);
                        }
                        st.open = Some(r_on);
                    }
                    Some(false) if r_on => {
                        st.episodes_matched = st.episodes_matched.saturating_add(1);
                        st.open = Some(true);
                    }
                    Some(_) => {}
                }
            } else if let Some(st) = self.overlaps.get_mut(&ov) {
                st.open = None;
            }
        }
    }

    pub fn report_due(&self, now_ms: f64) -> bool {
        self.dirty && self.last_report_ms.is_some_and(|l| now_ms - l >= REPORT_EVERY_MS)
    }

    /// Formats a cumulative diagnostic summary explicitly tagged as telemetry-only
    /// (separated from live visual observation).
    pub fn report(&mut self, who: &str, now_ms: f64) -> Vec<String> {
        self.dirty = false;
        self.last_report_ms = Some(now_ms);
        let mut lines = Vec::new();
        if self.ticks_with_sig == 0 {
            lines.push(format!(
                "{who}: anim coverage [telemetry-only; NOT visual validation]: no samples observed ({} empty ticks)",
                self.ticks_without_sig
            ));
            return lines;
        }
        let total_sent_ms: f64 = self.families.values().map(|f| f.sender_ms).sum();
        let total_matched_ms: f64 = self.families.values().map(|f| f.matched_ms).sum();
        lines.push(format!(
            "{who}: anim coverage [telemetry-only; NOT visual validation]: family time {:.0}% ({:.1}/{:.1} s) | transitions {}/{} re-entries {}/{} cancels {}/{} (avg {:.0} ms)",
            pct(total_matched_ms, total_sent_ms),
            total_matched_ms / 1000.0,
            total_sent_ms / 1000.0,
            self.transitions.transitions_matched,
            self.transitions.transitions_sent,
            self.transitions.reentries_matched,
            self.transitions.reentries_sent,
            self.transitions.cancels_matched,
            self.transitions.cancels_sent,
            self.transitions.avg_latency_ms(),
        ));

        let mut fam_rows: Vec<(ActionFamily, &FamilyCoverageStats)> = self
            .families
            .iter()
            .filter(|(_, s)| s.sender_ms >= MIN_REPORT_MS || s.extra_ms >= MIN_REPORT_MS || s.episodes_sent > 0)
            .map(|(f, s)| (*f, s))
            .collect();
        fam_rows.sort_by(|a, b| (b.1.sender_ms + b.1.extra_ms).total_cmp(&(a.1.sender_ms + a.1.extra_ms)));
        for (fam, s) in fam_rows {
            let lat = if !s.onset_latencies_ms.is_empty() {
                format!(", onset avg {:.0} ms p95 {:.0} ms", s.avg_latency_ms(), s.p95_latency_ms())
            } else {
                String::new()
            };
            let extra = if s.extra_ms >= MIN_REPORT_MS {
                format!("; extra {:.1} s", s.extra_ms / 1000.0)
            } else {
                String::new()
            };
            lines.push(format!(
                "{who}:   family {:<17} sent {:.1} s ({} ep) | matched {:.0}% ({}/{} ep{lat}){extra}",
                fam.name(),
                s.sender_ms / 1000.0,
                s.episodes_sent,
                pct(s.matched_ms, s.sender_ms),
                s.episodes_matched,
                s.episodes_sent,
            ));
        }

        let mut ov_rows: Vec<(OverlapKind, &OverlapCoverageStats)> = self
            .overlaps
            .iter()
            .filter(|(_, s)| s.sender_ms >= MIN_REPORT_MS || s.episodes_sent > 0)
            .map(|(k, s)| (*k, s))
            .collect();
        ov_rows.sort_by(|a, b| b.1.sender_ms.total_cmp(&a.1.sender_ms));
        for (ov, s) in ov_rows {
            lines.push(format!(
                "{who}:   overlap {:<22} sent {:.1} s ({} ep) | simultaneous {:.0}% ({}/{} ep)",
                ov.name(),
                s.sender_ms / 1000.0,
                s.episodes_sent,
                pct(s.matched_ms, s.sender_ms),
                s.episodes_matched,
                s.episodes_sent,
            ));
        }
        lines
    }
}

fn pct(part: f64, whole: f64) -> f64 {
    if whole <= 0.0 { 0.0 } else { (part / whole * 100.0).clamp(0.0, 100.0) }
}

fn percentile_f64(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_wrappers_map_to_semantic_families_without_masking_melee_strikes() {
        // Aim wrappers map cleanly to AimFire alongside player 0x152.
        assert_eq!(ActionFamily::from_task_id(0x152), Some(ActionFamily::AimFire));
        assert_eq!(ActionFamily::from_task_id(0x157), Some(ActionFamily::AimFire));
        assert_eq!(ActionFamily::from_task_id(0x0e7), Some(ActionFamily::AimFire));
        // Player passive movement helper 0x00f is excluded from action families.
        assert_eq!(ActionFamily::from_task_id(0x00f), None);
        assert_eq!(ActionFamily::from_task_id(0x010), None);
        // Melee guard/wrappers stay distinct from actual 0x08b melee strike.
        assert_eq!(ActionFamily::from_task_id(0x089), Some(ActionFamily::MeleeCombat));
        assert_eq!(ActionFamily::from_task_id(0x18e), Some(ActionFamily::MeleeCombat));
        assert_eq!(ActionFamily::from_task_id(0x192), Some(ActionFamily::MeleeCombat));
        assert_eq!(ActionFamily::from_task_id(0x08b), Some(ActionFamily::MeleeStrike));
        // Secondary-tree upper-body item interaction maps to UpperItem.
        assert_eq!(ActionFamily::from_task_id(0x162), Some(ActionFamily::UpperItem));
        assert_eq!(ActionFamily::from_task_id(0x163), Some(ActionFamily::UpperItem));
    }

    #[test]
    fn tracks_temporal_coverage_transitions_reentries_cancellations_and_overlaps() {
        let mut cov = AnimCoverageTracker::default();

        // t=0..200 ms: sender walks + crouches + aims (stand-in catches aim via AI wrapper 0x157 at t=100 ms).
        let s_aim = AnimSample { flags: pflag::CROUCH | pflag::AIM, move_sub: 0, moving: true, tasks: &[0x010, 0x152], secondary_active: false, reloading_native: false };
        let r_crouch_only = AnimSample { flags: pflag::CROUCH, move_sub: 0, moving: true, tasks: &[0x021], secondary_active: false, reloading_native: false };
        let r_aim_wrap = AnimSample { flags: pflag::CROUCH | pflag::AIM, move_sub: 0, moving: true, tasks: &[0x0e7, 0x157], secondary_active: false, reloading_native: false };

        cov.step(0.0, &s_aim, &r_crouch_only);
        cov.step(50.0, &s_aim, &r_crouch_only);
        cov.step(100.0, &s_aim, &r_aim_wrap);
        cov.step(150.0, &s_aim, &r_aim_wrap);

        // t=200..300 ms: sender transitions Aim -> Reload while still crouched & moving; stand-in echoes reload at t=250 ms.
        let s_reload = AnimSample { flags: pflag::CROUCH, move_sub: 0, moving: true, tasks: &[0x010, 0x152, 0x154], secondary_active: false, reloading_native: true };
        let r_reload = AnimSample { flags: pflag::CROUCH, move_sub: 0, moving: true, tasks: &[0x157, 0x154], secondary_active: false, reloading_native: true };
        cov.step(200.0, &s_reload, &r_aim_wrap);
        cov.step(250.0, &s_reload, &r_reload);
        cov.step(300.0, &s_reload, &r_reload);

        // t=350 ms: sender cancels combat back to plain walking idle; stand-in echoes cancellation at t=400 ms.
        let s_walk = AnimSample { flags: 0, move_sub: 0, moving: true, tasks: &[0x010], secondary_active: false, reloading_native: false };
        let r_walk = AnimSample { flags: 0, move_sub: 0, moving: true, tasks: &[0x108], secondary_active: false, reloading_native: false };
        cov.step(350.0, &s_walk, &r_reload);
        cov.step(400.0, &s_walk, &r_walk);

        // t=450..500 ms: sender re-enters Reload (second episode) and stand-in reaches it at t=500 ms.
        cov.step(450.0, &s_reload, &r_walk);
        cov.step(500.0, &s_reload, &r_reload);

        // Verify per-family coverage & AI wrapper matching.
        let aim = cov.family_stats(ActionFamily::AimFire).expect("aim stats");
        assert_eq!(aim.episodes_sent, 2);
        assert_eq!(aim.episodes_matched, 2);
        assert_eq!(aim.onset_latencies_ms[0], 100.0);

        let rel = cov.family_stats(ActionFamily::Reload).expect("reload stats");
        assert_eq!(rel.episodes_sent, 2);
        assert_eq!(rel.episodes_matched, 2);
        assert_eq!(rel.onset_latencies_ms, vec![50.0, 50.0]);

        // Verify transitions (Aim -> Reload), cancellations (Reload -> Walk), and re-entries (Walk -> Reload/Aim/Crouch).
        let tr = cov.transition_stats();
        assert_eq!(tr.transitions_sent, 1, "{tr:?}");
        assert_eq!(tr.transitions_matched, 1, "{tr:?}");
        assert!(tr.reentries_sent >= 2 && tr.reentries_matched == tr.reentries_sent, "{tr:?}");
        assert_eq!(tr.cancels_sent, 1);
        assert_eq!(tr.cancels_matched, 1);

        // Verify simultaneous multi-layer overlaps.
        let mc = cov.overlap_stats(OverlapKind::MoveAndCrouch).expect("move+crouch");
        assert!(mc.sender_ms > 0.0 && mc.matched_ms > 0.0);
        let lr = cov.overlap_stats(OverlapKind::LocomotionAndReload).expect("loco+reload");
        assert_eq!(lr.episodes_sent, 2);
        assert_eq!(lr.episodes_matched, 2);

        // Report explicitly separates telemetry from visual validation.
        let lines = cov.report("Bot", 600.0);
        assert!(lines[0].contains("[telemetry-only; NOT visual validation]"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("family reload")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("overlap loco+reload")), "{lines:?}");
    }

    #[test]
    fn secondary_tree_item_overlap_and_melee_strike_gap_stay_honest() {
        let mut cov = AnimCoverageTracker::default();
        // Sender walks with secondary-tree item interaction (0x162) while stand-in only walks.
        let s_phone = AnimSample { flags: 0, move_sub: 0, moving: true, tasks: &[0x010, 0x162], secondary_active: true, reloading_native: false };
        let r_walk = AnimSample { flags: 0, move_sub: 0, moving: true, tasks: &[0x108], secondary_active: false, reloading_native: false };
        cov.step(0.0, &s_phone, &r_walk);
        cov.step(100.0, &s_phone, &r_walk);
        cov.step(200.0, &s_phone, &r_walk);

        let ov = cov.overlap_stats(OverlapKind::LocomotionAndSecondaryItem).expect("t658 overlap");
        assert_eq!(ov.sender_ms, 200.0);
        assert_eq!(ov.matched_ms, 0.0);

        // Sender throws melee strike (0x089 + 0x08b); stand-in only enters 0x089 guard.
        let s_melee = AnimSample { flags: pflag::MELEE, move_sub: 0, moving: false, tasks: &[0x089, 0x08b], secondary_active: false, reloading_native: false };
        let r_guard = AnimSample { flags: pflag::MELEE, move_sub: 0, moving: false, tasks: &[0x089], secondary_active: false, reloading_native: false };
        cov.step(250.0, &s_melee, &r_guard);
        cov.step(350.0, &s_melee, &r_guard);
        assert_eq!(cov.family_stats(ActionFamily::MeleeCombat).expect("combat").matched_ms, 150.0);
        assert_eq!(cov.family_stats(ActionFamily::MeleeStrike).expect("strike").matched_ms, 0.0);
    }
}
