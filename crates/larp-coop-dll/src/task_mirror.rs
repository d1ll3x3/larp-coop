//! Diagnostic task mirror: compares the native tasks a remote player's ped runs
//! (their task signature, sent over the network) with the tasks the local
//! stand-in actually ends up running, and reports per task type how often the
//! stand-in reaches the same task and how fast.
//!
//! This is the measuring step of native task replication: it never commands a
//! ped. One play session yields a coverage report for every action at once,
//! instead of testing actions one by one. Pure and FFI-free; the Windows side
//! only feeds it two task signatures per probe tick.

use std::collections::BTreeMap;

use coop_proto::TaskSig;

use crate::task_tree::TaskTreeSnapshot;

/// Task type ids of the engine's motion-task family (locomotion layer under the
/// motion base class; build `1.0.2.1`, read from each class constructor). The
/// on-foot movement sync already drives these: they are reported, never commanded.
pub const MOTION_FAMILY: &[u16] = &[
    0x03d, 0x042, 0x0a2, 0x0a3, 0x10b, 0x10c, 0x10d, 0x10e, 0x10f, 0x110,
    0x111, 0x112, 0x113, 0x114, 0x115, 0x116, 0x117, 0x118, 0x119, 0x11a,
    0x11b, 0x11c, 0x11d, 0x11e, 0x11f, 0x120, 0x121, 0x122, 0x123, 0x124,
    0x125, 0x126, 0x127, 0x12a, 0x12b, 0x12c, 0x12d, 0x12e, 0x12f, 0x130,
    0x131, 0x132, 0x133, 0x134, 0x135, 0x136, 0x137, 0x138, 0x139, 0x13a,
    0x13b, 0x13c, 0x13d, 0x13e, 0x13f, 0x140, 0x141, 0x142, 0x143, 0x144,
    0x145, 0x146, 0x147, 0x149, 0x14a, 0x14b, 0x1b6,
];

/// Native task command that constructs each task type (static walk of every `TASK`
/// script command's handler to the task constructors it calls; build `1.0.2.1`).
/// Sorted by type id. A type several commands build lists its first one; commands
/// that only clear tasks are left out. Each name ends in `()` so names stored back to
/// back in the binary never run together into other words.
pub const NATIVE_FOR_TYPE: &[(u16, &str)] = &[
    (0x002, "_TASK_DISEMBARK_VEHICLE()"),
    (0x005, "TASK_PERSISTENT_CHARACTER()"),
    (0x007, "TASK_CARRIABLE()"),
    (0x00c, "TASK_WANDER_STANDARD()"),
    (0x020, "TASK_PAUSE()"),
    (0x02a, "TASK_CLEAR_LOOK_AT()"),
    (0x02c, "TASK_CLEAR_DEFENSIVE_AREA()"),
    (0x02d, "TASK_PERFORM_SEQUENCE()"),
    (0x037, "TASK_SET_BLOCKING_OF_NON_TEMPORARY_EVENTS()"),
    (0x038, "TASK_FORCE_MOTION_STATE()"),
    (0x045, "PLAY_ENTITY_SCRIPTED_ANIM()"),
    (0x052, "TASK_ARREST_PED()"),
    (0x056, "TASK_RAPPEL_FROM_HELI()"),
    (0x05f, "TASK_REACT()"),
    (0x072, "TASK_START_SCENARIO_AT_POSITION()"),
    (0x073, "TASK_USE_NEAREST_SCENARIO_CHAIN_TO_COORD()"),
    (0x074, "TASK_START_SCENARIO_AT_POSITION()"),
    (0x07b, "TASK_USE_SCENARIO_POINT()"),
    (0x07c, "TASK_ANIMAL_UNALERTED()"),
    (0x082, "TASK_COWER()"),
    (0x083, "TASK_DUCK()"),
    (0x089, "TASK_GRAPPLE()"),
    (0x099, "TASK_BOAT_MISSION()"),
    (0x09b, "TASK_VEHICLE_TEMP_ACTION()"),
    (0x09d, "_TASK_BOARD_VEHICLE()"),
    (0x0a1, "TASK_SHUFFLE_TO_NEXT_VEHICLE_SEAT()"),
    (0x0bc, "TASK_WARP_PED_INTO_VEHICLE()"),
    (0x0bf, "TASK_DRIVE_BY()"),
    (0x0cd, "TASK_ANIMAL_ALERTED()"),
    (0x0cf, "TASK_FLEE_COORD()"),
    (0x0d1, "TASK_FLY_AWAY()"),
    (0x0d2, "TASK_WANDER_IN_AREA()"),
    (0x0d3, "TASK_WANDER_IN_VOLUME()"),
    (0x0d7, "TASK_GO_TO_COORD_ANY_MEANS()"),
    (0x0d8, "TASK_TURN_PED_TO_FACE_COORD()"),
    (0x0dd, "TASK_FOLLOW_POINT_ROUTE()"),
    (0x0e7, "TASK_GO_TO_COORD_AND_AIM_AT_HATED_ENTITIES_NEAR_COORD()"),
    (0x0e9, "TASK_ENTER_ANIM_SCENE()"),
    (0x0ea, "TASK_ENTER_ANIM_SCENE()"),
    (0x0eb, "TASK_SEEK_CLEAR_LOS_TO_ENTITY()"),
    (0x0ed, "TASK_WANDER_SWIM()"),
    (0x0fe, "TASK_TURN_TO_FACE_CLOSEST_PED()"),
    (0x108, "TASK_ACHIEVE_HEADING()"),
    (0x155, "TASK_COMBAT_HATED_TARGETS()"),
    (0x156, "TASK_VEHICLE_DRIVE_TO_DESTINATION()"),
    (0x157, "TASK_SHOOT_WITH_WEAPON()"),
    (0x15c, "TASK_CARRIABLE()"),
    (0x169, "TASK_CONFRONT()"),
    (0x16e, "_TASK_INTIMIDATED_2()"),
    (0x178, "TASK_BARK()"),
    (0x185, "TASK_COMBAT_ANIMAL_CHARGE_PED()"),
    (0x188, "TASK_COMBAT_ANIMAL_WARN()"),
    (0x192, "TASK_ANIMAL_ALERTED()"),
    (0x193, "TASK_ANIMAL_ALERTED()"),
    (0x19a, "TASK_GUARD_CURRENT_POSITION()"),
    (0x19b, "TASK_VEHICLE_AIM_AT_COORD()"),
    (0x19c, "TASK_GUARD_ASSIGNED_DEFENSIVE_AREA()"),
    (0x19d, "TASK_PUT_PED_DIRECTLY_INTO_COVER()"),
    (0x19e, "TASK_VEHICLE_CHASE()"),
    (0x1b7, "TASK_CLIMB()"),
    (0x1ba, "TASK_INVESTIGATE()"),
    (0x1bc, "TASK_SWAP_FISHING_BAIT()"),
    (0x1ce, "TASK_VEHICLE_DRIVE_WANDER()"),
    (0x1cf, "TASK_VEHICLE_ESCORT()"),
    (0x1d1, "TASK_VEHICLE_GOTO_NAVMESH()"),
    (0x1d6, "TASK_VEHICLE_FOLLOW()"),
    (0x1ff, "TASK_VEHICLE_DRIVE_WANDER()"),
    (0x205, "TASK_VEHICLE_DRIVE_WANDER()"),
    (0x206, "TASK_VEHICLE_DRIVE_WANDER()"),
    (0x20d, "TASK_VEHICLE_PARK()"),
    (0x210, "TASK_PLANE_TAXI()"),
    (0x213, "TASK_HELI_CHASE()"),
    (0x215, "TASK_VEHICLE_ESCORT()"),
    (0x22c, "TASK_VEHICLE_TEMP_ACTION()"),
];

/// Root / holder tasks every ped runs whatever it does (live evidence): the player's
/// own control roots (with their armed / unarmed on-foot children `0x012` / `0x013` and
/// passive movement helper `0x00f`), an AI ped's ambient roots, the heading holder, and
/// the holders a script command runs inside. They never mean "doing an action".
pub const ROOT_TASKS: &[u16] = &[0x00e, 0x00f, 0x010, 0x012, 0x013, 0x021, 0x02e, 0x0c7, 0x0ee, 0x0ff, 0x108];

/// Meanings read live from both sides' task trees (they override the static table:
/// the static walk mislabelled `0x010`, `0x012` and `0x043`).
pub const LIVE_LABELS: &[(u16, &str)] = &[
    (0x001, "scripted-anim"),
    (0x017, "water-entry"),
    (0x043, "swimming"),
    (0x072, "scenario"),
    (0x089, "melee-combat"),
    (0x08a, "melee-move"),
    (0x08b, "melee-action"),
    (0x0a4, "anim-move"),
    (0x0ba, "vehicle-move"),
    (0x0e9, "anim-scene"),
    (0x152, "aim-fire"),
    (0x154, "reload"),
    (0x162, "item-interaction"),
    (0x163, "item-interaction-sub"),
    (0x1b5, "jump-into-water"),
];

/// Native melee combat (the stand-in has taken a melee order).
pub const TASK_MELEE_COMBAT: u16 = 0x089;
/// Native melee action (a swing actually playing).
pub const TASK_MELEE_ACTION: u16 = 0x08b;

/// The player's reload (live: a ~1.8 s child of aim-fire while the gun reloads).
pub const TASK_RELOAD: u16 = 0x154;
/// Minimum gap between two mirrored reloads (ms).
pub const RELOAD_COOLDOWN_MS: f64 = 800.0;
/// How long the stand-in's infinite clip stays off so a reload can run (ms).
pub const RELOAD_HOLD_MS: f64 = 3_000.0;

/// One tick of [`ReloadMirror`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadStep {
    None,
    /// Turn the infinite clip off and ask the stand-in to reload.
    Start,
    /// Reload window over: turn the infinite clip back on.
    Restore,
}

/// Minimum time (ms) a confirmed native reload must run before early completion releases the hold.
pub const RELOAD_MIN_CONFIRM_MS: f64 = 450.0;

/// Mirrors the remote player's reloads: a rising edge of their reload task starts one
/// on an armed stand-in (whose clip is otherwise infinite, so it never reloads alone).
#[derive(Debug, Clone, Copy)]
pub struct ReloadMirror {
    was: bool,
    last_ms: f64,
    restore_at: Option<f64>,
    confirmed_native: bool,
}

impl Default for ReloadMirror {
    fn default() -> ReloadMirror {
        ReloadMirror { was: false, last_ms: f64::MIN, restore_at: None, confirmed_native: false }
    }
}

impl ReloadMirror {
    pub fn reset(&mut self) {
        *self = ReloadMirror::default();
    }

    /// Whether a reload window is open (the infinite clip is off).
    pub fn holding(&self) -> bool {
        self.restore_at.is_some()
    }

    /// Whether the current reload window was confirmed playing natively on the stand-in.
    pub fn confirmed_native(&self) -> bool {
        self.confirmed_native
    }

    /// Backwards-compatible reload mirror step (assumes no stand-in native completion probe).
    pub fn step(&mut self, sender: &[u16], armed: bool, now_ms: f64) -> ReloadStep {
        self.step_with_live(sender, armed, false, now_ms)
    }

    /// Reload mirror step aware of whether the stand-in is actively running native reload
    /// (`IsPedReloading` or task `0x154`): confirms native start and releases cleanly once both
    /// sides finish after [`RELOAD_MIN_CONFIRM_MS`] instead of holding unnecessarily for 3 s.
    pub fn step_with_live(
        &mut self,
        sender: &[u16],
        armed: bool,
        standin_reloading: bool,
        now_ms: f64,
    ) -> ReloadStep {
        self.step_layered(sender, armed, standin_reloading, false, false, now_ms)
    }

    /// Option B / layered reload mirror step: supports explicit `force_start` (from
    /// `ReceiverAnimReconciler` `LayerCommand::Start(Reload)` including brief edges recovered from
    /// `recent_edges`) and `force_cancel` (from bounded coast expiry / abrupt cancel) without
    /// breaking Beta.1 rising-edge `TASK_RELOAD` detection.
    pub fn step_layered(
        &mut self,
        sender: &[u16],
        armed: bool,
        standin_reloading: bool,
        force_start: bool,
        force_cancel: bool,
        now_ms: f64,
    ) -> ReloadStep {
        let reloading = sender.contains(&TASK_RELOAD);
        let rose = reloading && !self.was;
        self.was = reloading;
        if (rose || force_start) && armed && now_ms - self.last_ms >= RELOAD_COOLDOWN_MS {
            self.last_ms = now_ms;
            self.restore_at = Some(now_ms + RELOAD_HOLD_MS);
            self.confirmed_native = standin_reloading;
            return ReloadStep::Start;
        }
        if self.restore_at.is_some() && standin_reloading {
            self.confirmed_native = true;
        }
        let early_done = self.confirmed_native
            && !reloading
            && !standin_reloading
            && now_ms - self.last_ms >= RELOAD_MIN_CONFIRM_MS;
        let cancelled = force_cancel && !standin_reloading;
        if self.restore_at.is_some_and(|t| now_ms >= t || !armed || early_done || cancelled) {
            self.restore_at = None;
            self.confirmed_native = false;
            return ReloadStep::Restore;
        }
        ReloadStep::None
    }
}

/// An action task: neither a root/holder nor part of the locomotion (motion) layer.
pub fn is_action(ty: u16) -> bool {
    ROOT_TASKS.binary_search(&ty).is_err() && MOTION_FAMILY.binary_search(&ty).is_err()
}

/// Whether a ped runs any action task at all.
pub fn busy(sig: &[u16]) -> bool {
    sig.iter().any(|t| is_action(*t))
}

/// Keep a stand-in's native activity (scenario, anim scene, workout...) while both
/// sides are still busy with an action and its player has not walked away: a title
/// activity hands over from its scenario to an anim scene, and the remote scenario
/// flag drops at that moment even though the activity goes on.
pub fn hold_native_activity(sender: &[u16], standin: &[u16], remote_speed: f32, gap_m: f32) -> bool {
    busy(sender) && busy(standin) && remote_speed < ACTIVITY_RELEASE_SPEED_MS && gap_m < ACTIVITY_RELEASE_GAP_M
}

/// Remote speed above which an activity hold ends (m/s).
pub const ACTIVITY_RELEASE_SPEED_MS: f32 = 1.5;
/// Stand-in to player distance above which an activity hold ends (m).
pub const ACTIVITY_RELEASE_GAP_M: f32 = 3.0;

/// How often a periodic coverage report is logged while a stand-in lives (ms).
pub const REPORT_EVERY_MS: f64 = 60_000.0;
/// Probe gaps longer than this are not counted as observed time (ms).
pub const MAX_STEP_MS: f64 = 250.0;
/// Rows kept in one report (largest observed time first).
pub const MAX_REPORT_ROWS: usize = 40;
/// Types observed for less than this are left out of a report (ms).
pub const MIN_REPORT_MS: f64 = 100.0;

/// What the replication table knows about a task type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// Locomotion layer: driven by the movement sync, never commanded.
    Motion,
    /// A native task command builds it.
    Native(&'static str),
    /// Root / holder task present whatever the ped does.
    Root,
    /// Meaning confirmed live from task trees.
    Live(&'static str),
    /// No command found yet (needs another route, or is a background task).
    Unmapped,
}

impl TaskKind {
    pub fn of(ty: u16) -> TaskKind {
        if ROOT_TASKS.binary_search(&ty).is_ok() {
            TaskKind::Root
        } else if let Ok(i) = LIVE_LABELS.binary_search_by_key(&ty, |(t, _)| *t) {
            TaskKind::Live(LIVE_LABELS[i].1)
        } else if MOTION_FAMILY.binary_search(&ty).is_ok() {
            TaskKind::Motion
        } else if let Ok(i) = NATIVE_FOR_TYPE.binary_search_by_key(&ty, |(t, _)| *t) {
            TaskKind::Native(NATIVE_FOR_TYPE[i].1)
        } else {
            TaskKind::Unmapped
        }
    }

    fn label(self) -> &'static str {
        match self {
            TaskKind::Motion => "motion",
            TaskKind::Native(name) => name,
            TaskKind::Root => "root",
            TaskKind::Live(name) => name,
            TaskKind::Unmapped => "unmapped",
        }
    }
}

/// The distinct task type ids a ped runs: every observed tree in order (primary
/// trees first, the motion tree last), pre-order inside each, capped.
pub fn signature(snap: &TaskTreeSnapshot) -> TaskSig {
    TaskSig::from_ids(snap.trees.iter().flat_map(|t| t.nodes.iter().map(|n| n.ty)))
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct TypeStats {
    /// Time the remote player's ped ran this task (ms).
    sender_ms: f64,
    /// ... while the stand-in ran it too (ms).
    matched_ms: f64,
    /// Time the stand-in ran it while the remote player's ped did not (ms).
    extra_ms: f64,
    /// Separate runs of the task on the remote player's ped.
    episodes: u32,
    /// Runs the stand-in reached at some point.
    episodes_matched: u32,
    latency_sum_ms: f64,
    /// Open run: when it started and whether the stand-in reached it yet.
    open: Option<(f64, bool)>,
}

/// Per-stand-in comparison of sent vs. reached task types.
#[derive(Debug, Clone, Default)]
pub struct TaskMirrorDiff {
    stats: BTreeMap<u16, TypeStats>,
    last_ms: Option<f64>,
    last_report_ms: Option<f64>,
    /// Probe ticks with / without a task signature from the remote side.
    ticks_with_sig: u32,
    ticks_without_sig: u32,
    dirty: bool,
}

impl TaskMirrorDiff {
    pub fn reset(&mut self) {
        *self = TaskMirrorDiff::default();
    }

    /// Whether anything was observed since the last report.
    pub fn has_news(&self) -> bool {
        self.dirty
    }

    /// One probe tick: `sender` is the remote player's task signature (empty when
    /// none arrived), `standin` what the local stand-in runs right now.
    pub fn step(&mut self, now_ms: f64, sender: &[u16], standin: &[u16]) {
        let dt = self.last_ms.map_or(0.0, |l| now_ms - l);
        let dt = if (0.0..=MAX_STEP_MS).contains(&dt) { dt } else { 0.0 };
        self.last_ms = Some(now_ms);
        self.last_report_ms.get_or_insert(now_ms);
        if sender.is_empty() {
            self.ticks_without_sig = self.ticks_without_sig.saturating_add(1);
            // Nothing to compare against: close open runs without judging them.
            for s in self.stats.values_mut() {
                s.open = None;
            }
            return;
        }
        self.ticks_with_sig = self.ticks_with_sig.saturating_add(1);
        self.dirty = true;
        for &ty in sender {
            let s = self.stats.entry(ty).or_default();
            s.sender_ms += dt;
            let here = standin.contains(&ty);
            if here {
                s.matched_ms += dt;
            }
            match s.open {
                None => {
                    s.episodes += 1;
                    if here {
                        s.episodes_matched += 1;
                    }
                    s.open = Some((now_ms, here));
                }
                Some((start, false)) if here => {
                    s.episodes_matched += 1;
                    s.latency_sum_ms += now_ms - start;
                    s.open = Some((start, true));
                }
                Some(_) => {}
            }
        }
        for (ty, s) in self.stats.iter_mut() {
            if !sender.contains(ty) {
                s.open = None;
            }
        }
        for &ty in standin {
            if !sender.contains(&ty) {
                self.stats.entry(ty).or_default().extra_ms += dt;
            }
        }
    }

    /// Whether a periodic report is due.
    pub fn report_due(&self, now_ms: f64) -> bool {
        self.dirty && self.last_report_ms.is_some_and(|l| now_ms - l >= REPORT_EVERY_MS)
    }

    /// The coverage report so far (cumulative), and marks it as reported.
    pub fn report(&mut self, who: &str, now_ms: f64) -> Vec<String> {
        self.dirty = false;
        self.last_report_ms = Some(now_ms);
        let mut lines = Vec::new();
        if self.ticks_with_sig == 0 {
            lines.push(format!(
                "{who}: task mirror report: no task signature received ({} probe ticks; old recording, older build on the other side, or its probe is off)",
                self.ticks_without_sig
            ));
            return lines;
        }
        let (mut act_sent, mut act_matched) = (0.0, 0.0);
        for (ty, s) in &self.stats {
            if is_action(*ty) {
                act_sent += s.sender_ms;
                act_matched += s.matched_ms;
            }
        }
        lines.push(format!(
            "{who}: task mirror report: action task time reached by the stand-in {:.0}% ({:.1} of {:.1} s); {} probe ticks with a signature, {} without",
            pct(act_matched, act_sent),
            act_matched / 1000.0,
            act_sent / 1000.0,
            self.ticks_with_sig,
            self.ticks_without_sig
        ));
        let mut rows: Vec<(&u16, &TypeStats)> =
            self.stats.iter().filter(|(_, s)| s.sender_ms >= MIN_REPORT_MS || s.extra_ms >= MIN_REPORT_MS).collect();
        rows.sort_by(|a, b| (b.1.sender_ms + b.1.extra_ms).total_cmp(&(a.1.sender_ms + a.1.extra_ms)));
        let hidden = rows.len().saturating_sub(MAX_REPORT_ROWS);
        for (ty, s) in rows.into_iter().take(MAX_REPORT_ROWS) {
            let latency = if s.episodes_matched > 0 {
                format!(", avg {:.0} ms to reach", s.latency_sum_ms / f64::from(s.episodes_matched))
            } else {
                String::new()
            };
            let extra = if s.extra_ms >= MIN_REPORT_MS { format!("; stand-in only {:.1} s", s.extra_ms / 1000.0) } else { String::new() };
            lines.push(format!(
                "{who}:   task {ty:03x} [{}] sent {:.1} s in {} runs | stand-in had it {:.0}% of the time, reached {}/{} runs{latency}{extra}",
                TaskKind::of(*ty).label(),
                s.sender_ms / 1000.0,
                s.episodes,
                pct(s.matched_ms, s.sender_ms),
                s.episodes_matched,
                s.episodes,
            ));
        }
        if hidden > 0 {
            lines.push(format!("{who}:   ... {hidden} more task types below the cut"));
        }
        lines
    }
}

fn pct(part: f64, whole: f64) -> f64 {
    if whole <= 0.0 { 0.0 } else { (part / whole * 100.0).clamp(0.0, 100.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_tree::{TaskNode, TreeSnapshot};

    #[test]
    fn tables_are_sorted_unique_and_valid() {
        assert!(MOTION_FAMILY.windows(2).all(|w| w[0] < w[1]));
        assert!(NATIVE_FOR_TYPE.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(MOTION_FAMILY.iter().chain(NATIVE_FOR_TYPE.iter().map(|(t, _)| t)).all(|t| *t <= coop_proto::MAX_TASK_TYPE));
        assert!(NATIVE_FOR_TYPE.iter().all(|(_, n)| {
            let base = n.strip_suffix("()").unwrap_or("");
            !base.is_empty() && !base.starts_with("CLEAR_") && base.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        }));
        // Spot checks against the binary walk (melee, ladder, scenario, shoot/reload, board vehicle).
        assert_eq!(TaskKind::of(0x089), TaskKind::Live("melee-combat"));
        assert_eq!(TaskKind::of(0x043), TaskKind::Live("swimming"));
        assert_eq!(TaskKind::of(0x010), TaskKind::Root);
        assert_eq!(TaskKind::of(0x00f), TaskKind::Root, "player passive movement helper is not an action");
        assert_eq!(TaskKind::of(0x012), TaskKind::Root, "the player's armed on-foot state, not a reload");
        assert_eq!(TaskKind::of(0x162), TaskKind::Live("item-interaction"));
        assert!(!is_action(0x00f));
        assert!(ROOT_TASKS.windows(2).all(|w| w[0] < w[1]));
        assert!(LIVE_LABELS.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(TaskKind::of(0x10b), TaskKind::Motion);
        assert_eq!(TaskKind::of(0x03d), TaskKind::Motion);
        assert_eq!(TaskKind::of(0x152), TaskKind::Live("aim-fire"));
        assert_eq!(TaskKind::of(0x0c3), TaskKind::Unmapped);
    }

    #[test]
    fn activity_hold_follows_the_live_deadlift_handover() {
        // Live 2026-12-09: the player's scenario handed over to an anim scene (flag dropped),
        // the stand-in had reached scenario -> anim scene, and our exit cancelled it.
        let player_anim_scene = [0x010, 0x0e9, 0x0a4, 0x10b, 0x0a3];
        let standin_chain = [0x074, 0x071, 0x072, 0x0e9, 0x1bf, 0x02e, 0x10b];
        assert!(hold_native_activity(&player_anim_scene, &standin_chain, 0.0, 0.5));
        // Player walks off, or got far: release.
        assert!(!hold_native_activity(&player_anim_scene, &standin_chain, 2.0, 0.5));
        assert!(!hold_native_activity(&player_anim_scene, &standin_chain, 0.0, 5.0));
        // Only roots and locomotion on either side: nothing to hold.
        let idle_player = [0x010, 0x013, 0x00e, 0x10b, 0x10d, 0x113];
        let idle_standin = [0x108, 0x0c7, 0x0ff, 0x10b, 0x10d];
        assert!(!hold_native_activity(&idle_player, &standin_chain, 0.0, 0.5));
        assert!(!hold_native_activity(&player_anim_scene, &idle_standin, 0.0, 0.5));
        assert!(!busy(&[0x021, 0x02e]), "script holders are not actions");
    }

    #[test]
    fn reload_mirror_starts_on_each_reload_and_restores_the_clip() {
        let mut r = ReloadMirror::default();
        let aiming = [0x010, 0x012, 0x152];
        let reloading = [0x010, 0x012, 0x152, 0x154];
        assert_eq!(r.step(&aiming, true, 0.0), ReloadStep::None);
        assert_eq!(r.step(&reloading, true, 100.0), ReloadStep::Start);
        assert!(r.holding());
        assert_eq!(r.step(&reloading, true, 150.0), ReloadStep::None, "one order per reload");
        assert_eq!(r.step(&aiming, true, 2_000.0), ReloadStep::None);
        assert_eq!(r.step(&aiming, true, 100.0 + RELOAD_HOLD_MS), ReloadStep::Restore);
        assert!(!r.holding());
        // Unarmed stand-in: nothing to reload.
        assert_eq!(r.step(&reloading, false, 5_000.0), ReloadStep::None);
        // Holstering mid-window restores at once.
        let mut r = ReloadMirror::default();
        assert_eq!(r.step(&reloading, true, 0.0), ReloadStep::Start);
        assert_eq!(r.step(&aiming, false, 50.0), ReloadStep::Restore);
        // A second reload right after the first is held back by the cooldown.
        let mut r = ReloadMirror::default();
        assert_eq!(r.step(&reloading, true, 0.0), ReloadStep::Start);
        r.step(&aiming, true, 100.0);
        assert_eq!(r.step(&reloading, true, 300.0), ReloadStep::None);
        // Confirmed native reload finishes early once both sides clear after RELOAD_MIN_CONFIRM_MS.
        let mut r = ReloadMirror::default();
        assert_eq!(r.step_with_live(&reloading, true, false, 100.0), ReloadStep::Start);
        assert_eq!(r.step_with_live(&reloading, true, true, 200.0), ReloadStep::None);
        assert!(r.confirmed_native());
        assert_eq!(r.step_with_live(&aiming, true, false, 400.0), ReloadStep::None, "min confirm window still open");
        assert_eq!(r.step_with_live(&aiming, true, false, 600.0), ReloadStep::Restore);
        assert!(!r.holding());
    }

    #[test]
    fn signature_walks_trees_in_order_and_dedups() {
        let node = |ty| TaskNode { ty, ..TaskNode::default() };
        let mut snap = TaskTreeSnapshot::default();
        snap.trees[0] = TreeSnapshot { active: Some(5), nodes: vec![node(0x010), node(0x089), node(0x08b)], truncated: false };
        snap.trees[2] = TreeSnapshot { active: Some(0), nodes: vec![node(0x00e)], truncated: false };
        snap.trees[3] = TreeSnapshot { active: Some(0), nodes: vec![node(0x10b), node(0x010)], truncated: false };
        assert_eq!(signature(&snap).as_slice(), &[0x010, 0x089, 0x08b, 0x00e, 0x10b]);
    }

    #[test]
    fn diff_counts_time_runs_latency_and_extras() {
        let mut d = TaskMirrorDiff::default();
        // The player starts a swing at t=0; the stand-in reaches it 100 ms later and holds it.
        d.step(0.0, &[0x010, 0x089], &[0x010]);
        d.step(50.0, &[0x010, 0x089], &[0x010]);
        d.step(100.0, &[0x010, 0x089], &[0x010, 0x089]);
        d.step(150.0, &[0x010, 0x089], &[0x010, 0x089]);
        // Swing over; the stand-in lingers in it for 100 ms.
        d.step(200.0, &[0x010], &[0x010, 0x089]);
        d.step(250.0, &[0x010], &[0x010, 0x089]);
        // A second swing the stand-in never reaches.
        d.step(300.0, &[0x010, 0x089], &[0x010]);
        d.step(350.0, &[0x010, 0x089], &[0x010]);
        let s = d.stats[&0x089];
        assert_eq!(s.episodes, 2);
        assert_eq!(s.episodes_matched, 1);
        assert_eq!(s.latency_sum_ms, 100.0);
        assert_eq!(s.sender_ms, 250.0);
        assert_eq!(s.matched_ms, 100.0);
        assert_eq!(s.extra_ms, 100.0);
        assert_eq!(d.stats[&0x010].matched_ms, 350.0);
        let report = d.report("Bot", 400.0);
        assert!(report[0].contains("action task time reached"), "{report:?}");
        assert!(report.iter().any(|l| l.contains("task 089 [melee-combat] sent") && l.contains("in 2 runs") && l.contains("reached 1/2 runs, avg 100 ms")), "{report:?}");
        assert!(!d.has_news());
    }

    #[test]
    fn no_signature_is_reported_plainly_and_gaps_are_not_counted() {
        let mut d = TaskMirrorDiff::default();
        d.step(0.0, &[], &[0x010]);
        d.step(50.0, &[], &[0x010]);
        assert!(!d.has_news());
        assert!(d.report("Bot", 60.0)[0].contains("no task signature received (2 probe ticks"));
        d.step(1_000.0, &[0x072], &[]);
        d.step(5_000.0, &[0x072], &[]);
        assert_eq!(d.stats[&0x072].sender_ms, 0.0, "a 4 s probe gap is not observed time");
        // Periodic reports count from the previous report (at 60 ms).
        assert!(!d.report_due(60.0 + REPORT_EVERY_MS - 1.0));
        assert!(d.report_due(60.0 + REPORT_EVERY_MS));
    }
}
