//! Pure in-game HUD & 3D world-indicator layout logic for co-op activities and revive feedback.
//!
//! Because build `1.0.2.1` exposes `DrawRectRt` (normalized screen-space quads on
//! `rt_slot = -1`), `DrawLightWithRange` (3D world point lights), and
//! `GetScreenCoordFromWorldCoord` (world-to-screen projection) without classic
//! text-feed commands, this module rasterizes crisp uppercase UI cards and 3D
//! projected badges using a compact 5x7 bitmap pixel-font with 2D (horizontal
//! scanline + vertical continuation) run-merging and a hard per-frame primitive
//! budget ([`MAX_RECTS_PER_FRAME`]).
//!
//! Zero `unsafe`, zero heap allocations per frame after initial buffer creation,
//! and 100% deterministic for cross-platform unit testing.

use core::fmt::{self, Write};

use crate::mission::GuestStoryPhase;
use coop_ipc::{ActivityState, PartyState, RemotePlayerSlot, StoryOutcome, get_str};
use coop_proto::{activity, pflag};

/// Hard per-frame cap on `DrawRectRt` primitives.
///
/// Build `1.0.2.1`'s script-GFX ring buffer holds at most `400` entries per frame
/// (shared with the title's own 2D draw calls), so capping our HUD strictly at `350`
/// prevents buffer overflow and dropped-quad flicker.
pub const MAX_RECTS_PER_FRAME: usize = 350;
/// Safety reserve (slots) left free in the title's 400-quad `DrawRectRt` ring buffer
/// when computing the live per-frame HUD rect budget.
pub const ENGINE_RECT_RESERVE: u32 = 8;
/// Maximum distinct atomic HUD widgets tracked per frame for clean whole-widget truncation.
pub const MAX_HUD_WIDGETS: usize = 16;
/// Maximum distance (m) at which floating 3D nameplates render above alive teammates.
pub const NAMEPLATE_MAX_DIST_M: f32 = 150.0;
/// Maximum 3D `DrawLightWithRange` point-light beacons emitted per frame.
pub const MAX_WORLD_LIGHTS: usize = 5;

/// Computes the safe per-frame HUD rect budget given how many slots the title has already
/// queued in the active 400-quad `DrawRectRt` write buffer.
pub fn compute_frame_rect_budget(engine_used_slots: u32) -> usize {
    let avail = crate::layout::DRAW_RECT_ENGINE_CAP
        .saturating_sub(engine_used_slots.saturating_add(ENGINE_RECT_RESERVE)) as usize;
    avail.min(MAX_RECTS_PER_FRAME)
}

/// Record of the last HUD quad batch submitted into the engine's double-buffered `DrawRectRt` pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudSubmitRecord {
    pub frame_count: u32,
    pub write_idx: u32,
    pub end_slot: u32,
}

/// Pure render/sim deduplication guard for build `1.0.2.1`'s double-buffered `DrawRectRt` pool
/// (`DAT_14a210d10` write index + `count` at `+0x7d00`).
///
/// Eliminates BOTH double-alpha blending (same frame, same buffer, our quads still present)
/// AND skipped-frame HUD flicker caused by:
/// - `FUN_1406ae930` clearing the active write buffer AFTER an early-frame script hook already drew,
/// - `FUN_140511a80` flipping `DAT_14a210d10` (`0 <-> 1`) before `DAT_14abbef44` advances,
/// - or a temporary `avail == 0` frame where nothing was submitted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HudFrameSubmitGuard {
    last: Option<HudSubmitRecord>,
}

impl HudFrameSubmitGuard {
    pub fn reset(&mut self) {
        self.last = None;
    }

    pub fn last(&self) -> Option<HudSubmitRecord> {
        self.last
    }

    /// Returns `true` when cached HUD drawables must be submitted now.
    pub fn should_submit(&self, frame_count: Option<u32>, buf_state: Option<(u32, u32)>) -> bool {
        let Some(fc) = frame_count else {
            return true;
        };
        let Some(prev) = self.last else {
            return true;
        };
        if fc != prev.frame_count {
            return true;
        }
        if let Some((write_idx, cur_used)) = buf_state
            && (write_idx != prev.write_idx || cur_used < prev.end_slot)
        {
            return true;
        }
        false
    }

    /// Records a completed non-empty submission. If `submitted_rects == 0` (e.g. engine buffer
    /// momentarily full), keeps the frame unlatched so a later pass can still draw.
    pub fn record_submit(
        &mut self,
        frame_count: Option<u32>,
        buf_state_after: Option<(u32, u32)>,
        submitted_rects: usize,
        submitted_lights: usize,
    ) {
        if submitted_rects == 0 && submitted_lights == 0 {
            return;
        }
        let Some(fc) = frame_count else {
            return;
        };
        let (write_idx, end_slot) = match buf_state_after {
            Some((wi, used_after)) => (wi, used_after.max(submitted_rects as u32)),
            None => (0, submitted_rects as u32),
        };
        self.last = Some(HudSubmitRecord {
            frame_count: fc,
            write_idx,
            end_slot,
        });
    }
}

/// Logical 16:9 horizontal pixel unit in normalized `[0.0..=1.0]` screen coordinates.
pub const PX_W: f32 = 1.0 / 1920.0;
/// Logical 16:9 vertical pixel unit in normalized `[0.0..=1.0]` screen coordinates.
pub const PX_H: f32 = 1.0 / 1080.0;

/// Bitmap glyph width in font pixels.
pub const GLYPH_W: usize = 5;
/// Bitmap glyph height in font pixels.
pub const GLYPH_H: usize = 7;
/// Advance between adjacent characters (`5` pixels + `1` pixel gap).
pub const GLYPH_ADVANCE: usize = 6;

/// Duration (ms) to hold the post-activity Victory / Failed banner on screen.
pub const RESULT_BANNER_HOLD_MS: f64 = 5_000.0;
/// Default Holdout zone radius (m) for in-zone vs return-to-zone HUD feedback.
pub const HOLDOUT_ZONE_RADIUS_M: f32 = 35.0;
/// Default Checkpoint Run pause-map highlight radius (m).
pub const CHECKPOINT_RADIUS_M: f32 = 18.0;
/// Distance (m) within which floating 3D revive badge switches to explicit action prompt.
pub const REVIVE_PROMPT_NEAR_M: f32 = 4.0;
/// Distance (m) within which an alive player sees the bottom-center ally revive bar.
pub const REVIVE_ACTION_BAR_M: f32 = 4.5;

/// Server activity phase codes (`coop-server/src/activities.rs`).
pub mod phase_code {
    pub const IDLE: u8 = 0;
    pub const LOBBY: u8 = 1;
    pub const COUNTDOWN: u8 = 2;
    pub const ACTIVE: u8 = 3;
    pub const COMPLETED: u8 = 4;
    pub const FAILED: u8 = 5;
    pub const COOLDOWN: u8 = 6;
}

/// 8-bit RGBA color passed to `DrawRectRt` / `DrawLightWithRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Rgba {
        Rgba { r, g, b, a }
    }

    pub fn lerp(self, other: Rgba, t: f32) -> Rgba {
        let k = t.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| -> u8 {
            (f32::from(a) + (f32::from(b) - f32::from(a)) * k).round().clamp(0.0, 255.0) as u8
        };
        Rgba {
            r: mix(self.r, other.r),
            g: mix(self.g, other.g),
            b: mix(self.b, other.b),
            a: mix(self.a, other.a),
        }
    }
}

const COL_BG_DARK: Rgba = Rgba::new(12, 16, 24, 216);
const COL_BG_BADGE: Rgba = Rgba::new(10, 14, 22, 206);
const COL_TRACK: Rgba = Rgba::new(36, 45, 60, 220);
const COL_TEXT: Rgba = Rgba::new(244, 248, 252, 252);
const COL_TEXT_SUB: Rgba = Rgba::new(212, 224, 238, 246);
const COL_CYAN: Rgba = Rgba::new(56, 189, 248, 246);
const COL_EMERALD: Rgba = Rgba::new(52, 211, 153, 246);
const COL_AMBER: Rgba = Rgba::new(251, 191, 36, 246);
const COL_AMBER_HOT: Rgba = Rgba::new(255, 145, 24, 252);
const COL_CRIMSON: Rgba = Rgba::new(244, 63, 94, 246);
const COL_CRIMSON_HOT: Rgba = Rgba::new(255, 110, 72, 252);

/// One normalized screen-space rectangle (`cx, cy` center, `w, h` dimensions in `[0.0..=1.0]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectCmd {
    pub cx: f32,
    pub cy: f32,
    pub w: f32,
    pub h: f32,
    pub color: Rgba,
}

/// One 3D world point-light beacon (`DrawLightWithRange`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WorldLight {
    pub pos: [f32; 3],
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub range: f32,
    pub intensity: f32,
}

/// Active objective radar blip & pause-map highlight radius.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RadarTarget {
    pub pos: [f32; 3],
    pub radius_m: f32,
}

/// Fixed-capacity stack ASCII string buffer (`Copy`, zero heap allocation).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HudText<const N: usize> {
    buf: [u8; N],
    len: u8,
}

impl<const N: usize> Default for HudText<N> {
    fn default() -> Self {
        HudText { buf: [0; N], len: 0 }
    }
}

impl<const N: usize> fmt::Debug for HudText<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl<const N: usize> HudText<N> {
    pub const fn new() -> Self {
        HudText { buf: [0; N], len: 0 }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len()]
    }

    pub fn as_str(&self) -> &str {
        // SAFETY/INVARIANT: only printable ASCII bytes are pushed into `buf`.
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    pub fn push_ascii_upper(&mut self, s: &str) {
        for ch in s.chars() {
            if self.len() >= N {
                break;
            }
            let b = if ch.is_ascii() {
                let up = (ch as u8).to_ascii_uppercase();
                if glyph_rows(up).is_some() { up } else { b' ' }
            } else {
                b' '
            };
            if b == b' ' && (self.is_empty() || self.buf[self.len() - 1] == b' ') {
                // Allow intentional double-space separators only when pushed via `push_raw_spaces`.
                if self.is_empty() {
                    continue;
                }
            }
            self.buf[self.len()] = b;
            self.len += 1;
        }
    }

    pub fn push_exact_upper(&mut self, s: &str) {
        for ch in s.chars() {
            if self.len() >= N {
                break;
            }
            let b = if ch.is_ascii() {
                let up = (ch as u8).to_ascii_uppercase();
                if glyph_rows(up).is_some() { up } else { b' ' }
            } else {
                b' '
            };
            self.buf[self.len()] = b;
            self.len += 1;
        }
    }

    pub fn trim_end(&mut self) {
        while self.len > 0 && self.buf[usize::from(self.len - 1)] == b' ' {
            self.len -= 1;
        }
    }
}

impl<const N: usize> Write for HudText<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_exact_upper(s);
        Ok(())
    }
}

/// Frame output produced by [`HudEngine::build`].
#[derive(Debug, Clone)]
pub struct HudPlan {
    pub rects: Vec<RectCmd>,
    budget_cap: usize,
    widget_ends: [usize; MAX_HUD_WIDGETS],
    widget_count: usize,
    pub clipped_text: bool,
    lights: [WorldLight; MAX_WORLD_LIGHTS],
    light_count: usize,
    pub radar: Option<RadarTarget>,
    pub top_header: HudText<48>,
    pub top_action: HudText<64>,
    pub bottom_prompt: HudText<64>,
    pub waypoint_badge: HudText<32>,
    pub ally_badges: [HudText<48>; 4],
    pub ally_badge_count: usize,
}

impl Default for HudPlan {
    fn default() -> HudPlan {
        HudPlan {
            rects: Vec::with_capacity(MAX_RECTS_PER_FRAME),
            budget_cap: MAX_RECTS_PER_FRAME,
            widget_ends: [0; MAX_HUD_WIDGETS],
            widget_count: 0,
            clipped_text: false,
            lights: [WorldLight::default(); MAX_WORLD_LIGHTS],
            light_count: 0,
            radar: None,
            top_header: HudText::new(),
            top_action: HudText::new(),
            bottom_prompt: HudText::new(),
            waypoint_badge: HudText::new(),
            ally_badges: [HudText::new(); 4],
            ally_badge_count: 0,
        }
    }
}

impl HudPlan {
    pub fn clear(&mut self) {
        self.rects.clear();
        self.budget_cap = MAX_RECTS_PER_FRAME;
        self.widget_count = 0;
        self.clipped_text = false;
        self.light_count = 0;
        self.radar = None;
        self.top_header.clear();
        self.top_action.clear();
        self.bottom_prompt.clear();
        self.waypoint_badge.clear();
        self.ally_badge_count = 0;
    }

    /// Sets the active per-frame rect ceiling (clamped to [`MAX_RECTS_PER_FRAME`]).
    pub fn set_budget(&mut self, max_rects: usize) {
        self.budget_cap = max_rects.min(MAX_RECTS_PER_FRAME);
    }

    pub fn budget_cap(&self) -> usize {
        self.budget_cap
    }

    /// Records the end of a completely drawn HUD widget so submission-time capping never
    /// slices through the middle of a card or bitmap letter.
    pub fn commit_widget(&mut self) {
        let len = self.rects.len();
        if len == 0 {
            return;
        }
        if self.widget_count > 0 && self.widget_ends[self.widget_count - 1] == len {
            return;
        }
        if self.widget_count < MAX_HUD_WIDGETS {
            self.widget_ends[self.widget_count] = len;
            self.widget_count += 1;
        } else {
            self.widget_ends[MAX_HUD_WIDGETS - 1] = len;
        }
    }

    /// Returns the largest complete-widget rect prefix fitting within `avail_slots`
    /// (guarantees zero mid-glyph or half-card truncation at submit time).
    pub fn complete_rect_count_within(&self, avail_slots: usize) -> usize {
        if self.rects.len() <= avail_slots {
            return self.rects.len();
        }
        let mut best = 0usize;
        for &end in &self.widget_ends[..self.widget_count] {
            if end <= avail_slots {
                best = end;
            } else {
                break;
            }
        }
        best
    }

    /// Minimum contiguous rectangles required to draw at least the first complete widget
    /// (`0` if `rects` is empty).
    pub fn min_widget_rects(&self) -> usize {
        if self.rects.is_empty() {
            0
        } else if self.widget_count > 0 {
            self.widget_ends[0].min(self.rects.len())
        } else {
            self.rects.len()
        }
    }

    /// Rolls back a partially emitted widget cleanly if it overflowed the budget.
    pub fn rollback(&mut self, mark: usize) {
        self.rects.truncate(mark);
    }

    pub fn lights(&self) -> &[WorldLight] {
        &self.lights[..self.light_count]
    }

    pub fn ally_badges(&self) -> &[HudText<48>] {
        &self.ally_badges[..self.ally_badge_count]
    }

    pub fn remaining_rects(&self) -> usize {
        self.budget_cap.saturating_sub(self.rects.len())
    }

    pub fn push_rect(&mut self, cx: f32, cy: f32, w: f32, h: f32, color: Rgba) -> bool {
        if self.rects.len() >= self.budget_cap {
            return false;
        }
        if w <= 0.0 || h <= 0.0 || color.a == 0 || !cx.is_finite() || !cy.is_finite() {
            return false;
        }
        if !(0.0..=1.0).contains(&cx) || !(0.0..=1.0).contains(&cy) {
            return false;
        }
        self.rects.push(RectCmd { cx, cy, w: w.min(1.0), h: h.min(1.0), color });
        true
    }

    pub fn push_light(&mut self, light: WorldLight) -> bool {
        if self.light_count >= MAX_WORLD_LIGHTS {
            return false;
        }
        if !light.pos.iter().all(|c| c.is_finite()) || light.range <= 0.0 || light.intensity <= 0.0 {
            return false;
        }
        self.lights[self.light_count] = light;
        self.light_count += 1;
        true
    }
}

/// Per-tick pure input state for [`HudEngine::build`].
#[derive(Debug, Clone, Copy)]
pub struct HudInput<'a> {
    pub in_cutscene: bool,
    pub local_pos: Option<[f32; 3]>,
    pub party: &'a PartyState,
    pub remotes: &'a [RemotePlayerSlot],
    pub activity: Option<&'a ActivityState>,
    pub now_ms: f64,
}

#[derive(Debug, Clone, Copy)]
struct ResultLatch {
    victory: bool,
    kind: u8,
    score: u32,
    reason: HudText<24>,
    started_ms: f64,
}

/// Stateful pure HUD layout engine (tracks the 5-second Victory / Failed celebration hold).
#[derive(Debug, Clone, Default)]
pub struct HudEngine {
    prev_act_state: u8,
    prev_act_kind: u8,
    result_latch: Option<ResultLatch>,
    episode_latched: bool,
}

impl HudEngine {
    pub fn reset(&mut self) {
        *self = HudEngine::default();
    }

    /// Computes all 2D `DrawRectRt` primitives, 3D `WorldLight` beacons, and
    /// radar/pause-map objective targets for the current tick.
    pub fn build(
        &mut self,
        input: &HudInput<'_>,
        plan: &mut HudPlan,
        project: impl FnMut([f32; 3]) -> Option<[f32; 2]>,
    ) {
        self.build_with_extras(input, false, None, plan, project);
    }

    /// Full HUD build including floating 3D teammate nameplates and the in-game `F1` Co-op Menu.
    pub fn build_with_extras(
        &mut self,
        input: &HudInput<'_>,
        nameplates_enabled: bool,
        menu: Option<&crate::menu::MenuView>,
        plan: &mut HudPlan,
        project: impl FnMut([f32; 3]) -> Option<[f32; 2]>,
    ) {
        self.build_with_story(input, nameplates_enabled, menu, None, plan, project);
    }

    /// Full HUD build including optional advisory guest story/cutscene guidance,
    /// floating 3D teammate nameplates, and the in-game `F1` Co-op Menu.
    pub fn build_with_story(
        &mut self,
        input: &HudInput<'_>,
        nameplates_enabled: bool,
        menu: Option<&crate::menu::MenuView>,
        story_guidance: Option<GuestStoryPhase>,
        plan: &mut HudPlan,
        project: impl FnMut([f32; 3]) -> Option<[f32; 2]>,
    ) {
        self.build_with_story_objective(input, nameplates_enabled, menu, story_guidance, None, plan, project);
    }

    /// Full HUD build including optional authoritative story guidance, an optional
    /// Host-marked Guest story objective coordinate (never invented), floating 3D
    /// teammate nameplates, and the in-game `F1` Co-op Menu.
    #[allow(clippy::too_many_arguments)]
    pub fn build_with_story_objective(
        &mut self,
        input: &HudInput<'_>,
        nameplates_enabled: bool,
        menu: Option<&crate::menu::MenuView>,
        story_guidance: Option<GuestStoryPhase>,
        story_objective: Option<[f32; 3]>,
        plan: &mut HudPlan,
        project: impl FnMut([f32; 3]) -> Option<[f32; 2]>,
    ) {
        self.build_with_budget(
            input,
            nameplates_enabled,
            menu,
            story_guidance,
            story_objective,
            MAX_RECTS_PER_FRAME,
            plan,
            project,
        );
    }

    /// Full HUD build bounded to `max_rects` (computed from the live engine `DrawRectRt`
    /// ring-buffer headroom) with strict whole-widget & whole-glyph atomicity so letters
    /// never clip or corrupt under any combination of menu, toast, revive, activity, and nameplates.
    #[allow(clippy::too_many_arguments)]
    pub fn build_with_budget(
        &mut self,
        input: &HudInput<'_>,
        nameplates_enabled: bool,
        menu: Option<&crate::menu::MenuView>,
        story_guidance: Option<GuestStoryPhase>,
        story_objective: Option<[f32; 3]>,
        max_rects: usize,
        plan: &mut HudPlan,
        mut project: impl FnMut([f32; 3]) -> Option<[f32; 2]>,
    ) {
        plan.clear();
        plan.set_budget(max_rects);

        // 1. Update activity state & 5-second Victory/Failed result latch.
        let active_banner = self.observe_activity(input.activity, input.now_ms);

        // Compute radar/pause-map target whenever an active Phase 4 activity OR an explicit
        // Host-marked story objective has valid world coords (activity retains priority in free roam).
        let activity_has_target = if let Some(act) = input.activity
            && matches!(act.state, phase_code::COUNTDOWN | phase_code::ACTIVE)
            && has_valid_target_pos(act.target_pos)
        {
            let radius_m = if act.kind == activity::KIND_HOLDOUT {
                HOLDOUT_ZONE_RADIUS_M
            } else {
                CHECKPOINT_RADIUS_M
            };
            plan.radar = Some(RadarTarget { pos: act.target_pos, radius_m });
            true
        } else {
            if let Some(obj_pos) = story_objective.filter(|&p| has_valid_target_pos(p)) {
                plan.radar = Some(RadarTarget { pos: obj_pos, radius_m: CHECKPOINT_RADIUS_M });
            }
            false
        };

        // Suppress screen quads and 3D beacons during story cutscenes.
        if input.in_cutscene {
            return;
        }

        let pulse = pulse_wave(input.now_ms, 900.0);
        let fast_pulse = pulse_wave(input.now_ms, 550.0);

        // 2. Gather downed / reviving remote teammates (sorted nearest-first).
        let mut downed_allies: [(usize, Option<f32>); 4] = [(0, None); 4];
        let mut downed_count = 0usize;
        for (idx, r) in input.remotes.iter().enumerate() {
            if downed_count >= downed_allies.len() {
                break;
            }
            if !is_remote_downed(r) {
                continue;
            }
            let d = input.local_pos.map(|lp| dist3(lp, r.pos));
            downed_allies[downed_count] = (idx, d);
            downed_count += 1;
        }
        // Insertion sort by distance (nearest first; `None` last).
        for i in 1..downed_count {
            let mut j = i;
            while j > 0 && dist_less(downed_allies[j].1, downed_allies[j - 1].1) {
                downed_allies.swap(j, j - 1);
                j -= 1;
            }
        }

        // Emit 3D WorldLights first (independent of rect budget).
        if let Some(act) = input.activity
            && matches!(act.state, phase_code::COUNTDOWN | phase_code::ACTIVE)
            && has_valid_target_pos(act.target_pos)
        {
            let outside_holdout = act.kind == activity::KIND_HOLDOUT
                && is_outside_holdout(input.local_pos, act.target_pos, &act.label);
            let col = if act.kind == activity::KIND_HOLDOUT {
                if outside_holdout {
                    COL_AMBER.lerp(COL_AMBER_HOT, fast_pulse)
                } else {
                    COL_EMERALD
                }
            } else {
                COL_CYAN
            };
            let beacon_pos = [act.target_pos[0], act.target_pos[1], act.target_pos[2] + 1.5];
            plan.push_light(WorldLight {
                pos: beacon_pos,
                r: col.r,
                g: col.g,
                b: col.b,
                range: 14.0,
                intensity: 4.8 + 2.4 * pulse,
            });
        }

        for &(idx, _) in &downed_allies[..downed_count] {
            let r = &input.remotes[idx];
            let col = if r.revive == 2 {
                COL_EMERALD
            } else {
                COL_CRIMSON.lerp(COL_AMBER_HOT, fast_pulse)
            };
            plan.push_light(WorldLight {
                pos: [r.pos[0], r.pos[1], r.pos[2] + 1.0],
                r: col.r,
                g: col.g,
                b: col.b,
                range: 8.0,
                intensity: 4.8 + 2.6 * fast_pulse,
            });
        }

        // 3. Priority 1: Bottom-Center Local Rescue / Ally Revive Card (survival-critical).
        let mark = plan.rects.len();
        self.emit_bottom_revive_card(input, &downed_allies[..downed_count], fast_pulse, plan);
        if plan.rects.len() > mark {
            plan.commit_widget();
        }

        // 4. Priority 2 (when open): In-Game `F1` Co-op / Trainer Overlay Menu (top-left glass panel).
        // Placed ahead of activity banners, 3D badges, and nameplates so opening F1 ALWAYS renders
        // complete, crisp, uncorrupted rows + footer toast with zero mid-glyph clipping.
        let menu_open = menu.is_some_and(|m| m.open);
        if let Some(mv) = menu
            && mv.open
        {
            let mark = plan.rects.len();
            if emit_coop_menu(mv, plan) && plan.rects.len() > mark {
                plan.commit_widget();
            } else {
                plan.rollback(mark);
            }
        }

        // 5. Priority 3: Top-Center Co-op Activity Card, or advisory Guest Story/Cutscene Guidance.
        // While the F1 menu is open, Row 0 already surfaces live host regroup status; yield the
        // top-center story card quads and emit an activity card only when it fits completely.
        if let Some(banner) = active_banner {
            let mark = plan.rects.len();
            let prev_clip = plan.clipped_text;
            plan.clipped_text = false;
            self.emit_top_activity_card(input, banner, fast_pulse, plan);
            if plan.clipped_text && menu_open {
                plan.rollback(mark);
                plan.clipped_text = prev_clip;
            } else {
                plan.clipped_text |= prev_clip;
                if plan.rects.len() > mark {
                    plan.commit_widget();
                }
            }
        } else if let Some(phase) = story_guidance
            && !menu_open
        {
            let mark = plan.rects.len();
            emit_guest_story_card(phase, plan);
            if plan.rects.len() > mark {
                plan.commit_widget();
            }
        }

        // 6. Priority 4: Floating 3D Downed Teammate Rescue Badges (atomic whole-badge commit).
        for &(idx, dist_opt) in &downed_allies[..downed_count] {
            if plan.remaining_rects() < 24 {
                break;
            }
            let r = &input.remotes[idx];
            let anchor = [r.pos[0], r.pos[1], r.pos[2] + 1.15];
            if let Some(screen) = project(anchor) {
                let mark = plan.rects.len();
                let prev_clip = plan.clipped_text;
                let prev_badges = plan.ally_badge_count;
                plan.clipped_text = false;
                emit_floating_ally_badge(r, dist_opt, screen, fast_pulse, plan);
                if plan.clipped_text {
                    plan.rollback(mark);
                    plan.ally_badge_count = prev_badges;
                    plan.clipped_text = prev_clip;
                    break;
                }
                plan.clipped_text = prev_clip;
                if plan.rects.len() > mark {
                    plan.commit_widget();
                }
            }
        }

        // 7. Priority 5: 3D Projected World Waypoint Reticle & Badge (`GOAL 185M` / `ZONE 32M` / `OBJ 140M`).
        if activity_has_target
            && let Some(act) = input.activity
            && plan.remaining_rects() >= 24
        {
            let world_anchor = [act.target_pos[0], act.target_pos[1], act.target_pos[2] + 1.5];
            if let Some(screen) = project(world_anchor) {
                let dist_opt = input.local_pos.map(|lp| dist_xy(lp, act.target_pos));
                let outside_holdout = act.kind == activity::KIND_HOLDOUT
                    && is_outside_holdout(input.local_pos, act.target_pos, &act.label);
                let mark = plan.rects.len();
                let prev_clip = plan.clipped_text;
                plan.clipped_text = false;
                emit_waypoint_badge(act.kind, dist_opt, outside_holdout, screen, fast_pulse, plan);
                if plan.clipped_text {
                    plan.rollback(mark);
                    plan.clipped_text = prev_clip;
                } else {
                    plan.clipped_text = prev_clip;
                    if plan.rects.len() > mark {
                        plan.commit_widget();
                    }
                }
            }
        } else if !activity_has_target
            && !menu_open
            && let Some(obj_pos) = story_objective.filter(|&p| has_valid_target_pos(p))
            && plan.remaining_rects() >= 24
        {
            let world_anchor = [obj_pos[0], obj_pos[1], obj_pos[2] + 1.5];
            if let Some(screen) = project(world_anchor) {
                let dist_opt = input.local_pos.map(|lp| dist_xy(lp, obj_pos));
                let mark = plan.rects.len();
                let prev_clip = plan.clipped_text;
                plan.clipped_text = false;
                emit_story_objective_badge(dist_opt, screen, plan);
                if plan.clipped_text {
                    plan.rollback(mark);
                    plan.clipped_text = prev_clip;
                } else {
                    plan.clipped_text = prev_clip;
                    if plan.rects.len() > mark {
                        plan.commit_widget();
                    }
                }
            }
        }

        // 8. Priority 6: Floating 3D Teammate Nameplates (atomic whole-nameplate commit).
        // Each nameplate rolls back cleanly if it cannot render every character intact.
        if nameplates_enabled {
            for r in input.remotes.iter() {
                if plan.remaining_rects() < 24 {
                    break;
                }
                if r.active == 0
                    || r.player_id == 0
                    || r.age_ms == u32::MAX
                    || !r.pos.iter().all(|c| c.is_finite())
                    || is_remote_downed(r)
                {
                    continue;
                }
                let dist_opt = input.local_pos.map(|lp| dist3(lp, r.pos));
                if dist_opt.is_some_and(|d| d > NAMEPLATE_MAX_DIST_M) {
                    continue;
                }
                let z_off = if r.flags & pflag::IN_VEHICLE != 0 {
                    1.45
                } else if r.flags & pflag::CROUCH != 0 {
                    0.72
                } else {
                    1.12
                };
                let anchor = [r.pos[0], r.pos[1], r.pos[2] + z_off];
                if let Some(screen) = project(anchor) {
                    let mark = plan.rects.len();
                    let prev_clip = plan.clipped_text;
                    plan.clipped_text = false;
                    emit_teammate_nameplate(r, dist_opt, screen, plan);
                    if plan.clipped_text {
                        plan.rollback(mark);
                        plan.clipped_text = prev_clip;
                        break;
                    }
                    plan.clipped_text = prev_clip;
                    if plan.rects.len() > mark {
                        plan.commit_widget();
                    }
                }
            }
        }
    }

    fn observe_activity(&mut self, activity: Option<&ActivityState>, now_ms: f64) -> Option<ActivityCardMode> {
        let Some(act) = activity else {
            self.prev_act_state = phase_code::IDLE;
            self.episode_latched = false;
            return self.active_result_latch(now_ms);
        };

        let state = act.state;
        let kind = act.kind;

        match state {
            phase_code::LOBBY | phase_code::COUNTDOWN | phase_code::ACTIVE => {
                self.result_latch = None;
                self.episode_latched = false;
                self.prev_act_state = state;
                self.prev_act_kind = kind;
                Some(ActivityCardMode::Live)
            }
            phase_code::COMPLETED => {
                if !self.episode_latched || self.prev_act_state != phase_code::COMPLETED {
                    self.result_latch = Some(ResultLatch {
                        victory: true,
                        kind: if kind != 0 { kind } else { self.prev_act_kind },
                        score: act.score,
                        reason: HudText::new(),
                        started_ms: now_ms,
                    });
                    self.episode_latched = true;
                } else if let Some(latch) = self.result_latch.as_mut() {
                    latch.score = act.score;
                }
                self.prev_act_state = state;
                if kind != 0 {
                    self.prev_act_kind = kind;
                }
                self.active_result_latch(now_ms)
            }
            phase_code::FAILED => {
                let reason = extract_fail_reason(&act.label);
                if !self.episode_latched || self.prev_act_state != phase_code::FAILED {
                    self.result_latch = Some(ResultLatch {
                        victory: false,
                        kind: if kind != 0 { kind } else { self.prev_act_kind },
                        score: 0,
                        reason,
                        started_ms: now_ms,
                    });
                    self.episode_latched = true;
                }
                self.prev_act_state = state;
                if kind != 0 {
                    self.prev_act_kind = kind;
                }
                self.active_result_latch(now_ms)
            }
            phase_code::COOLDOWN => {
                // If we jumped directly from an active phase into Cooldown, inspect label to latch result.
                if !self.episode_latched
                    && matches!(self.prev_act_state, phase_code::COUNTDOWN | phase_code::ACTIVE)
                {
                    let raw = get_str(&act.label);
                    let upper = raw.to_ascii_uppercase();
                    if upper.contains("VICTORY") {
                        self.result_latch = Some(ResultLatch {
                            victory: true,
                            kind: if kind != 0 { kind } else { self.prev_act_kind },
                            score: act.score,
                            reason: HudText::new(),
                            started_ms: now_ms,
                        });
                        self.episode_latched = true;
                    } else if upper.contains("FAILED") {
                        self.result_latch = Some(ResultLatch {
                            victory: false,
                            kind: if kind != 0 { kind } else { self.prev_act_kind },
                            score: 0,
                            reason: extract_fail_reason(&act.label),
                            started_ms: now_ms,
                        });
                        self.episode_latched = true;
                    }
                }
                self.prev_act_state = state;
                self.active_result_latch(now_ms)
            }
            _ => {
                self.prev_act_state = phase_code::IDLE;
                self.episode_latched = false;
                self.active_result_latch(now_ms)
            }
        }
    }

    fn active_result_latch(&mut self, now_ms: f64) -> Option<ActivityCardMode> {
        let latch = self.result_latch?;
        if now_ms >= latch.started_ms && now_ms - latch.started_ms < RESULT_BANNER_HOLD_MS {
            Some(ActivityCardMode::Result(latch))
        } else {
            self.result_latch = None;
            None
        }
    }

    fn emit_bottom_revive_card(
        &self,
        input: &HudInput<'_>,
        downed_allies: &[(usize, Option<f32>)],
        fast_pulse: f32,
        plan: &mut HudPlan,
    ) {
        let (accent, progress_pct): (Rgba, Option<u8>) = match input.party.local_revive {
            1 => {
                let _ = write!(plan.bottom_prompt, "YOU ARE DOWN - TEAMMATE STAND OR CROUCH NEAR");
                (COL_CRIMSON.lerp(COL_CRIMSON_HOT, fast_pulse), None)
            }
            2 => {
                let pct = input.party.local_revive_pct.min(100);
                let _ = write!(plan.bottom_prompt, "BEING REVIVED  {pct}%");
                (COL_EMERALD, Some(pct))
            }
            0 => {
                let Some(&(ally_idx, Some(dist_m))) = downed_allies.first() else {
                    return;
                };
                if dist_m > REVIVE_ACTION_BAR_M {
                    return;
                }
                let ally = &input.remotes[ally_idx];
                if ally.revive == 2 {
                    let pct = ally.revive_pct.min(100);
                    let _ = write!(plan.bottom_prompt, "REVIVING ALLY  {pct}%");
                    (COL_EMERALD, Some(pct))
                } else {
                    let _ = write!(plan.bottom_prompt, "STAND STILL OR CROUCH TO REVIVE ALLY");
                    (COL_AMBER.lerp(COL_AMBER_HOT, fast_pulse), None)
                }
            }
            _ => return,
        };

        let scale = 2.0;
        let text_w = measure_text_w(plan.bottom_prompt.len(), scale);
        let card_w = (text_w + 44.0 * PX_W).max(340.0 * PX_W);
        let has_bar = progress_pct.is_some();
        let card_h = if has_bar { 58.0 * PX_H } else { 46.0 * PX_H };
        let cx = 0.50;
        let cy = 0.855;

        // Dark card body + top accent bar.
        plan.push_rect(cx, cy, card_w, card_h, COL_BG_DARK);
        plan.push_rect(cx, cy - 0.5 * card_h + 1.5 * PX_H, card_w, 3.0 * PX_H, accent);

        let text_top = if has_bar {
            cy - 0.5 * card_h + 12.0 * PX_H
        } else {
            cy - 0.5 * (GLYPH_H as f32 * scale * PX_H) + 1.0 * PX_H
        };
        let prompt_copy = plan.bottom_prompt;
        draw_text_centered(plan, prompt_copy.as_bytes(), cx, text_top, scale, COL_TEXT);

        if let Some(pct) = progress_pct {
            let bar_w = card_w - 32.0 * PX_W;
            let bar_h = 7.0 * PX_H;
            let bar_cy = cy + 0.5 * card_h - 11.0 * PX_H;
            draw_progress_bar(plan, cx, bar_cy, bar_w, bar_h, pct, accent);
        }
    }

    fn emit_top_activity_card(
        &self,
        input: &HudInput<'_>,
        mode: ActivityCardMode,
        fast_pulse: f32,
        plan: &mut HudPlan,
    ) {
        let (accent, progress_pct): (Rgba, u8) = match mode {
            ActivityCardMode::Result(latch) => {
                let kind_title = activity_kind_title(latch.kind);
                if latch.victory {
                    let _ = write!(plan.top_header, "{kind_title}  COMPLETE");
                    let _ = write!(plan.top_action, "VICTORY! SCORE {}", latch.score);
                    (COL_EMERALD, 100)
                } else {
                    if latch.reason.is_empty() {
                        let _ = write!(plan.top_header, "{kind_title}  FAILED");
                    } else {
                        let _ = write!(plan.top_header, "FAILED - {}", latch.reason.as_str());
                    }
                    let _ = write!(plan.top_action, "ACTIVITY FAILED");
                    (COL_CRIMSON, 100)
                }
            }
            ActivityCardMode::Live => {
                let Some(act) = input.activity else { return };
                let kind_title = activity_kind_title(act.kind);
                let mm = act.timer_sec / 60;
                let ss = act.timer_sec % 60;
                if act.state == phase_code::LOBBY {
                    let _ = write!(plan.top_header, "{kind_title}  LOBBY");
                } else {
                    let _ = write!(plan.top_header, "{kind_title}  {mm:02}:{ss:02}");
                }

                let cleaned_label = extract_objective_label(&act.label);
                let accent = match act.state {
                    phase_code::LOBBY => {
                        if cleaned_label.is_empty() {
                            let _ = write!(plan.top_action, "WAITING FOR PLAYERS");
                        } else {
                            let _ = write!(plan.top_action, "{}", cleaned_label.as_str());
                        }
                        COL_CYAN
                    }
                    phase_code::COUNTDOWN => {
                        let secs = act.timer_sec.max(1);
                        let _ = write!(plan.top_action, "GET READY - STARTING IN {secs}S");
                        COL_AMBER
                    }
                    _ => match act.kind {
                        activity::KIND_WANTED_ESCAPE => {
                            let is_clear = input.party.party_wanted == 0
                                || cleaned_label.as_str().contains("CLEAR");
                            if is_clear {
                                let _ = write!(plan.top_action, "CLEAR! HOLD 0 STARS");
                                COL_EMERALD
                            } else {
                                let _ = write!(plan.top_action, "EVADE POLICE - LOSE ALL STARS");
                                COL_AMBER
                            }
                        }
                        activity::KIND_CHECKPOINT_RUN => {
                            let dist_m = if has_valid_target_pos(act.target_pos) {
                                input.local_pos.map(|lp| dist_xy(lp, act.target_pos).round() as u32)
                            } else {
                                None
                            };
                            if cleaned_label.is_empty() {
                                if let Some(d) = dist_m {
                                    let _ = write!(plan.top_action, "DRIVE TO CHECKPOINT  {d}M");
                                } else {
                                    let _ = write!(plan.top_action, "DRIVE TO CHECKPOINT");
                                }
                            } else if let Some(d) = dist_m {
                                let _ = write!(plan.top_action, "{}  {d}M", cleaned_label.as_str());
                            } else {
                                let _ = write!(plan.top_action, "{}", cleaned_label.as_str());
                            }
                            COL_CYAN
                        }
                        activity::KIND_HOLDOUT => {
                            let outside = has_valid_target_pos(act.target_pos)
                                && is_outside_holdout(input.local_pos, act.target_pos, &act.label);
                            if outside {
                                if let Some(lp) = input.local_pos {
                                    let d = dist_xy(lp, act.target_pos).round() as u32;
                                    let _ = write!(plan.top_action, "RETURN TO ZONE - {d}M");
                                } else {
                                    let _ = write!(plan.top_action, "RETURN TO ZONE");
                                }
                                COL_AMBER.lerp(COL_AMBER_HOT, fast_pulse)
                            } else {
                                let _ = write!(plan.top_action, "STAY IN ZONE AND SURVIVE");
                                COL_EMERALD
                            }
                        }
                        _ => {
                            if cleaned_label.is_empty() {
                                let _ = write!(plan.top_action, "COMPLETE CO-OP OBJECTIVE");
                            } else {
                                let _ = write!(plan.top_action, "{}", cleaned_label.as_str());
                            }
                            COL_CYAN
                        }
                    },
                };
                (accent, act.progress_pct.min(100))
            }
        };

        let header_scale = 2.0;
        let action_scale = 1.8;
        let w_hdr = measure_text_w(plan.top_header.len(), header_scale);
        let w_act = measure_text_w(plan.top_action.len(), action_scale);
        let card_w = (w_hdr.max(w_act) + 46.0 * PX_W).max(380.0 * PX_W);
        let card_h = 74.0 * PX_H;
        let cx = 0.50;
        let cy = 0.068;

        plan.push_rect(cx, cy, card_w, card_h, COL_BG_DARK);
        plan.push_rect(cx, cy - 0.5 * card_h + 1.5 * PX_H, card_w, 3.0 * PX_H, accent);

        let top_y = cy - 0.5 * card_h;
        let hdr_copy = plan.top_header;
        let act_copy = plan.top_action;
        draw_text_centered(plan, hdr_copy.as_bytes(), cx, top_y + 11.0 * PX_H, header_scale, accent);
        draw_text_centered(plan, act_copy.as_bytes(), cx, top_y + 33.0 * PX_H, action_scale, COL_TEXT);

        let bar_w = card_w - 32.0 * PX_W;
        let bar_h = 6.5 * PX_H;
        draw_progress_bar(plan, cx, top_y + card_h - 11.0 * PX_H, bar_w, bar_h, progress_pct, accent);
    }
}

fn emit_guest_story_card(phase: GuestStoryPhase, plan: &mut HudPlan) {
    let accent = match phase {
        GuestStoryPhase::HostInCutscene { .. } => {
            let _ = write!(plan.top_header, "HOST IN CUTSCENE");
            let _ = write!(plan.top_action, "FREE ROAM - WAIT");
            COL_AMBER
        }
        GuestStoryPhase::CutsceneEndedRegroup { dist_m, .. } => {
            let _ = write!(plan.top_header, "CUTSCENE ENDED");
            if let Some(d) = dist_m {
                let _ = write!(plan.top_action, "F1 REGROUP  {d}M");
            } else {
                let _ = write!(plan.top_action, "F1 TO REGROUP");
            }
            COL_EMERALD
        }
        GuestStoryPhase::CheckpointRetryRegroup { attempt_seq, dist_m, .. } => {
            let _ = write!(plan.top_header, "RETRY ATTEMPT {attempt_seq}");
            if let Some(d) = dist_m {
                let _ = write!(plan.top_action, "F1 REGROUP  {d}M");
            } else {
                let _ = write!(plan.top_action, "F1 TO REGROUP");
            }
            COL_AMBER
        }
        GuestStoryPhase::HostMissionObjective { obj_dist_m, host_dist_m, far, .. } => {
            if let Some(d) = obj_dist_m {
                let _ = write!(plan.top_header, "MISSION OBJ {d}M");
            } else {
                let _ = write!(plan.top_header, "MISSION OBJ");
            }
            if far {
                if let Some(d) = host_dist_m {
                    let _ = write!(plan.top_action, "F1 REGROUP  {d}M");
                } else {
                    let _ = write!(plan.top_action, "F1 TO REGROUP");
                }
            } else {
                let _ = write!(plan.top_action, "HOST MARKED OBJ");
            }
            COL_CYAN
        }
        GuestStoryPhase::HostInMission { dist_m, far, .. } => {
            let _ = write!(plan.top_header, "HOST IN MISSION");
            if far {
                if let Some(d) = dist_m {
                    let _ = write!(plan.top_action, "F1 REGROUP  {d}M");
                } else {
                    let _ = write!(plan.top_action, "F1 TO REGROUP");
                }
            } else {
                let _ = write!(plan.top_action, "STAY WITH HOST");
            }
            COL_CYAN
        }
        GuestStoryPhase::HostMissionPaused { .. } => {
            let _ = write!(plan.top_header, "HOST IN MISSION");
            let _ = write!(plan.top_action, "HOST PAUSED");
            COL_AMBER
        }
        GuestStoryPhase::PendingHostOutcome { retry_armed } => {
            if retry_armed {
                let _ = write!(plan.top_header, "MISSION RETRY");
            } else {
                let _ = write!(plan.top_header, "MISSION ENDED");
            }
            let _ = write!(plan.top_action, "WAITING FOR HOST");
            COL_AMBER
        }
        GuestStoryPhase::HostPendingConfirm { retry_armed } => {
            if retry_armed {
                let _ = write!(plan.top_header, "RETRY ARMED");
            } else {
                let _ = write!(plan.top_header, "MISSION ENDED");
            }
            let _ = write!(plan.top_action, "F1 TO CONFIRM");
            COL_AMBER
        }
        GuestStoryPhase::OutcomeBanner { outcome, .. } => match outcome {
            StoryOutcome::Completed => {
                let _ = write!(plan.top_header, "MISSION COMPLETE");
                let _ = write!(plan.top_action, "CONFIRMED BY HOST");
                COL_EMERALD
            }
            StoryOutcome::Abandoned => {
                let _ = write!(plan.top_header, "MISSION ABANDONED");
                let _ = write!(plan.top_action, "CONFIRMED BY HOST");
                COL_AMBER
            }
            StoryOutcome::HostLeft => {
                let _ = write!(plan.top_header, "MISSION CLOSED");
                let _ = write!(plan.top_action, "HOST LEFT SESSION");
                COL_CRIMSON
            }
            StoryOutcome::None => {
                let _ = write!(plan.top_header, "MISSION ENDED");
                let _ = write!(plan.top_action, "WAITING FOR HOST");
                COL_AMBER
            }
        },
    };

    let header_scale = 1.9;
    let action_scale = 1.7;
    let w_hdr = measure_text_w(plan.top_header.len(), header_scale);
    let w_act = measure_text_w(plan.top_action.len(), action_scale);
    let card_w = (w_hdr.max(w_act) + 42.0 * PX_W).max(320.0 * PX_W);
    let card_h = 58.0 * PX_H;
    let cx = 0.50;
    let cy = 0.060;

    plan.push_rect(cx, cy, card_w, card_h, COL_BG_DARK);
    plan.push_rect(cx, cy - 0.5 * card_h + 1.5 * PX_H, card_w, 3.0 * PX_H, accent);

    let top_y = cy - 0.5 * card_h;
    let hdr_copy = plan.top_header;
    let act_copy = plan.top_action;
    draw_text_centered(plan, hdr_copy.as_bytes(), cx, top_y + 11.0 * PX_H, header_scale, accent);
    draw_text_centered(plan, act_copy.as_bytes(), cx, top_y + 32.0 * PX_H, action_scale, COL_TEXT);
}

#[derive(Debug, Clone, Copy)]
enum ActivityCardMode {
    Live,
    Result(ResultLatch),
}

fn emit_floating_ally_badge(
    ally: &RemotePlayerSlot,
    dist_opt: Option<f32>,
    screen: [f32; 2],
    fast_pulse: f32,
    plan: &mut HudPlan,
) {
    let mut text = HudText::<48>::new();
    let (accent, progress_pct) = if ally.revive == 2 {
        let pct = ally.revive_pct.min(100);
        let _ = write!(text, "REVIVING {pct}%");
        (COL_EMERALD, Some(pct))
    } else if dist_opt.is_some_and(|d| d <= REVIVE_PROMPT_NEAR_M) {
        let _ = write!(text, "CROUCH OR STAND STILL TO REVIVE");
        (COL_AMBER.lerp(COL_AMBER_HOT, fast_pulse), None)
    } else {
        if let Some(d) = dist_opt {
            let m = d.round() as u32;
            let _ = write!(text, "ALLY DOWN {m}M");
        } else {
            let _ = write!(text, "ALLY DOWN");
        }
        (COL_CRIMSON.lerp(COL_CRIMSON_HOT, fast_pulse), None)
    };

    if plan.ally_badge_count < plan.ally_badges.len() {
        plan.ally_badges[plan.ally_badge_count] = text;
        plan.ally_badge_count += 1;
    }

    let scale = 1.6;
    let text_w = measure_text_w(text.len(), scale);
    let pill_w = text_w + 22.0 * PX_W;
    let has_bar = progress_pct.is_some();
    let pill_h = if has_bar { 34.0 * PX_H } else { 24.0 * PX_H };

    let half_w = 0.5 * pill_w;
    let cx = screen[0].clamp(0.06 + half_w, 0.94 - half_w);
    let cy = (screen[1] - 18.0 * PX_H).clamp(0.13, 0.78);

    plan.push_rect(cx, cy, pill_w, pill_h, COL_BG_BADGE);
    plan.push_rect(cx, cy - 0.5 * pill_h + 1.0 * PX_H, pill_w, 2.0 * PX_H, accent);

    let text_top = if has_bar {
        cy - 0.5 * pill_h + 6.0 * PX_H
    } else {
        cy - 0.5 * (GLYPH_H as f32 * scale * PX_H) + 0.5 * PX_H
    };
    draw_text_centered(plan, text.as_bytes(), cx, text_top, scale, COL_TEXT);

    if let Some(pct) = progress_pct {
        let bar_w = pill_w - 16.0 * PX_W;
        draw_progress_bar(plan, cx, cy + 0.5 * pill_h - 6.5 * PX_H, bar_w, 5.0 * PX_H, pct, COL_EMERALD);
    }
}

fn emit_waypoint_badge(
    kind: u8,
    dist_opt: Option<f32>,
    outside_holdout: bool,
    screen: [f32; 2],
    fast_pulse: f32,
    plan: &mut HudPlan,
) {
    let prefix = if kind == activity::KIND_HOLDOUT { "ZONE" } else { "GOAL" };
    if let Some(d) = dist_opt {
        let m = d.round() as u32;
        let _ = write!(plan.waypoint_badge, "{prefix} {m}M");
    } else {
        let _ = write!(plan.waypoint_badge, "{prefix}");
    }

    let accent = if kind == activity::KIND_HOLDOUT {
        if outside_holdout {
            COL_AMBER.lerp(COL_AMBER_HOT, fast_pulse)
        } else {
            COL_EMERALD
        }
    } else {
        COL_CYAN
    };

    let rx = screen[0].clamp(0.08, 0.92);
    let ry = screen[1].clamp(0.16, 0.80);

    // 4-rect diamond/bracket reticle around projected 3D waypoint.
    let arm_w = 10.0 * PX_W;
    let arm_h = 2.5 * PX_H;
    let vert_w = 2.5 * PX_W;
    let vert_h = 10.0 * PX_H;
    let gap_x = 9.0 * PX_W;
    let gap_y = 9.0 * PX_H;
    plan.push_rect(rx - gap_x, ry, vert_w, vert_h, accent);
    plan.push_rect(rx + gap_x, ry, vert_w, vert_h, accent);
    plan.push_rect(rx, ry - gap_y, arm_w, arm_h, accent);
    plan.push_rect(rx, ry + gap_y, arm_w, arm_h, accent);

    // Compact label pill right above the reticle.
    let scale = 1.6;
    let badge_copy = plan.waypoint_badge;
    let text_w = measure_text_w(badge_copy.len(), scale);
    let pill_w = text_w + 20.0 * PX_W;
    let pill_h = 22.0 * PX_H;
    let pill_cx = rx.clamp(0.06 + 0.5 * pill_w, 0.94 - 0.5 * pill_w);
    let pill_cy = (ry - 24.0 * PX_H).clamp(0.12, 0.77);

    plan.push_rect(pill_cx, pill_cy, pill_w, pill_h, COL_BG_BADGE);
    plan.push_rect(pill_cx, pill_cy - 0.5 * pill_h + 1.0 * PX_H, pill_w, 2.0 * PX_H, accent);
    let text_top = pill_cy - 0.5 * (GLYPH_H as f32 * scale * PX_H) + 0.5 * PX_H;
    draw_text_centered(plan, badge_copy.as_bytes(), pill_cx, text_top, scale, COL_TEXT_SUB);
}

fn emit_story_objective_badge(dist_opt: Option<f32>, screen: [f32; 2], plan: &mut HudPlan) {
    if let Some(d) = dist_opt {
        let m = d.round() as u32;
        let _ = write!(plan.waypoint_badge, "OBJ {m}M");
    } else {
        let _ = write!(plan.waypoint_badge, "OBJ");
    }

    let accent = COL_AMBER;
    let rx = screen[0].clamp(0.08, 0.92);
    let ry = screen[1].clamp(0.16, 0.80);

    let arm_w = 10.0 * PX_W;
    let arm_h = 2.5 * PX_H;
    let vert_w = 2.5 * PX_W;
    let vert_h = 10.0 * PX_H;
    let gap_x = 9.0 * PX_W;
    let gap_y = 9.0 * PX_H;
    plan.push_rect(rx - gap_x, ry, vert_w, vert_h, accent);
    plan.push_rect(rx + gap_x, ry, vert_w, vert_h, accent);
    plan.push_rect(rx, ry - gap_y, arm_w, arm_h, accent);
    plan.push_rect(rx, ry + gap_y, arm_w, arm_h, accent);

    let scale = 1.6;
    let badge_copy = plan.waypoint_badge;
    let text_w = measure_text_w(badge_copy.len(), scale);
    let pill_w = text_w + 20.0 * PX_W;
    let pill_h = 22.0 * PX_H;
    let pill_cx = rx.clamp(0.06 + 0.5 * pill_w, 0.94 - 0.5 * pill_w);
    let pill_cy = (ry - 24.0 * PX_H).clamp(0.12, 0.77);

    plan.push_rect(pill_cx, pill_cy, pill_w, pill_h, COL_BG_BADGE);
    plan.push_rect(pill_cx, pill_cy - 0.5 * pill_h + 1.0 * PX_H, pill_w, 2.0 * PX_H, accent);
    let text_top = pill_cy - 0.5 * (GLYPH_H as f32 * scale * PX_H) + 0.5 * PX_H;
    draw_text_centered(plan, badge_copy.as_bytes(), pill_cx, text_top, scale, COL_TEXT_SUB);
}

fn emit_teammate_nameplate(r: &RemotePlayerSlot, dist_opt: Option<f32>, screen: [f32; 2], plan: &mut HudPlan) {
    let raw_name = get_str(&r.name);
    let mut label = HudText::<28>::new();
    if raw_name.trim().is_empty() {
        let _ = write!(label, "P{}", r.player_id);
    } else {
        label.push_ascii_upper(raw_name.trim());
        label.trim_end();
    }
    if r.flags & pflag::PAUSED != 0 {
        let _ = write!(label, " PAUSED");
    } else if r.flags & pflag::IN_CUTSCENE != 0 {
        let _ = write!(label, " CUTSCENE");
    } else if let Some(d) = dist_opt
        && d >= 15.0
    {
        let _ = write!(label, " {}M", d.round() as u32);
    }

    let hp_pct = r.health_pct().min(100);
    let hp_col = if hp_pct > 60 {
        COL_EMERALD
    } else if hp_pct > 30 {
        COL_AMBER
    } else {
        COL_CRIMSON
    };
    let accent = if r.flags & (pflag::PAUSED | pflag::IN_CUTSCENE) != 0 { COL_AMBER } else { COL_CYAN };

    let scale = 1.4;
    let text_w = measure_text_w(label.len(), scale);
    let pill_w = (text_w + 18.0 * PX_W).max(76.0 * PX_W);
    let pill_h = 27.0 * PX_H;
    let cx = screen[0].clamp(0.05 + 0.5 * pill_w, 0.95 - 0.5 * pill_w);
    let cy = (screen[1] - 18.0 * PX_H).clamp(0.06, 0.84);

    plan.push_rect(cx, cy, pill_w, pill_h, COL_BG_BADGE);
    plan.push_rect(cx, cy - 0.5 * pill_h + 1.0 * PX_H, pill_w, 2.0 * PX_H, accent);
    let text_top = cy - 0.5 * pill_h + 5.0 * PX_H;
    draw_text_centered(plan, label.as_bytes(), cx, text_top, scale, COL_TEXT);
    draw_progress_bar(plan, cx, cy + 0.5 * pill_h - 5.0 * PX_H, pill_w - 14.0 * PX_W, 3.5 * PX_H, hp_pct, hp_col);
}

/// Exact compile-time rectangle count required to rasterize `text` with zero clipping.
pub fn text_rect_count(text: &[u8]) -> usize {
    text.iter()
        .map(|&raw| {
            let ch = raw.to_ascii_uppercase();
            if ch == b' ' { 0 } else { usize::from(glyph_compiled(ch).len) }
        })
        .sum()
}

/// Returns the longest prefix of `text` fitting inside `max_chars` and `max_rects` on a clean
/// whole-character boundary (never emitting half of a glyph).
fn fit_text_prefix(text: &[u8], max_chars: usize, max_rects: usize) -> &[u8] {
    let cap = text.len().min(max_chars);
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, &raw) in text[..cap].iter().enumerate() {
        let ch = raw.to_ascii_uppercase();
        let cost = if ch == b' ' { 0 } else { usize::from(glyph_compiled(ch).len) };
        if used + cost > max_rects {
            break;
        }
        used += cost;
        end = idx + 1;
    }
    while end > 0 && text[end - 1] == b' ' {
        end -= 1;
    }
    &text[..end]
}

fn emit_coop_menu(mv: &crate::menu::MenuView, plan: &mut HudPlan) -> bool {
    // Adaptive 3-row (falling back to 2 or 1 under tight dynamic engine quad headroom)
    // integer-2x bitmap window so EVERY single row + toast always fits cleanly inside
    // `plan.remaining_rects()` with zero sub-pixel stroke corruption and zero mid-glyph clipping.
    const DEFAULT_VISIBLE_ROWS: usize = 3;
    const MENU_CHROME_RECTS: usize = 9;
    const PANEL_W_PX: f32 = 420.0;
    const MENU_FONT_SCALE: f32 = 2.0;
    // Max whole characters fitting cleanly inside `PANEL_W_PX` at integer 2x scale (`12 px/char`).
    const MAX_ROW_CHARS: usize = 31;
    const MAX_FOOTER_CHARS: usize = 32;

    let total = crate::menu::MENU_ROWS;
    let sel = mv.selected.min(total.saturating_sub(1));
    let mut title = HudText::<24>::new();
    let _ = write!(title, "F1 MENU {}/{}", sel + 1, total);
    let footer_raw: &[u8] = if !mv.toast.is_empty() {
        mv.toast.as_bytes()
    } else {
        b"UP/DN L/R ENT F1"
    };

    let avail = plan.remaining_rects();
    let title_cost = text_rect_count(title.as_bytes());
    let footer_full_cost = text_rect_count(&footer_raw[..footer_raw.len().min(MAX_FOOTER_CHARS)]);

    let window_for = |visible: usize| -> (usize, usize) {
        let v = visible.min(total).max(1);
        let start = if sel + 1 >= v {
            (sel + 1 - v).min(total.saturating_sub(v))
        } else {
            0
        };
        (start, (start + v).min(total))
    };

    // Select the largest visible window (3 -> 2 -> 1) whose complete chrome + title + rows + footer
    // fits strictly within `avail` with ZERO character truncation.
    let mut chosen: Option<(usize, usize, bool)> = None;
    for vis in [DEFAULT_VISIBLE_ROWS, 2, 1] {
        let (ws, we) = window_for(vis);
        let rows_cost: usize = (ws..we)
            .map(|i| {
                let bytes = mv.rows[i].as_bytes();
                text_rect_count(&bytes[..bytes.len().min(MAX_ROW_CHARS)])
            })
            .sum();
        if MENU_CHROME_RECTS + title_cost + rows_cost + footer_full_cost <= avail {
            chosen = Some((ws, we, true));
            break;
        }
    }
    // Under extreme budget pressure (e.g. local downed card + heavy engine rect load),
    // keep the selected row + title intact and fit as much of the footer as fits cleanly on whole chars.
    let (win_start, win_end, full_footer) = match chosen {
        Some(c) => c,
        None => {
            let sel_bytes = mv.rows[sel].as_bytes();
            let sel_cost = text_rect_count(&sel_bytes[..sel_bytes.len().min(MAX_ROW_CHARS)]);
            if MENU_CHROME_RECTS + title_cost + sel_cost > avail {
                return false;
            }
            (sel, sel + 1, false)
        }
    };
    let shown = win_end - win_start;

    let left_x = 0.022;
    let top_y = 0.055;
    let panel_w = PANEL_W_PX * PX_W;
    let header_h = 32.0 * PX_H;
    let row_h = 28.0 * PX_H;
    let footer_h = 28.0 * PX_H;
    let pad_y = 6.0 * PX_H;
    let body_h = (shown as f32) * row_h + 2.0 * pad_y;
    let total_h = header_h + body_h + footer_h;
    let cx = left_x + 0.5 * panel_w;
    let cy = top_y + 0.5 * total_h;

    // Translucent dark glass backdrop + top cyan accent strip + header fill.
    plan.push_rect(cx, cy, panel_w, total_h, COL_BG_DARK);
    plan.push_rect(cx, top_y + 0.5 * header_h, panel_w, header_h, Rgba::new(22, 34, 52, 238));
    plan.push_rect(cx, top_y + 1.5 * PX_H, panel_w, 3.0 * PX_H, COL_CYAN);
    let glyph_h_px = (GLYPH_H as f32) * MENU_FONT_SCALE * PX_H;
    let header_text_y = top_y + 0.5 * (header_h - glyph_h_px) + 1.0 * PX_H;
    draw_text_left(plan, title.as_bytes(), left_x + 14.0 * PX_W, header_text_y, MENU_FONT_SCALE, COL_TEXT);

    let rows_top = top_y + header_h + pad_y;
    for (slot, idx) in (win_start..win_end).enumerate() {
        let row = &mv.rows[idx];
        let ry = rows_top + (slot as f32 + 0.5) * row_h;
        let selected = idx == sel;
        if selected {
            plan.push_rect(cx - 4.0 * PX_W, ry, panel_w - 18.0 * PX_W, row_h - 2.0 * PX_H, Rgba::new(56, 189, 248, 72));
            plan.push_rect(left_x + 5.5 * PX_W, ry, 3.5 * PX_W, row_h - 2.0 * PX_H, COL_CYAN);
        }
        let col = if selected { COL_TEXT } else { COL_TEXT_SUB };
        let ty = ry - 0.5 * glyph_h_px;
        let bytes = row.as_bytes();
        let clamped = &bytes[..bytes.len().min(MAX_ROW_CHARS)];
        draw_text_left(plan, clamped, left_x + 16.0 * PX_W, ty, MENU_FONT_SCALE, col);
    }

    // Compact right-edge scrollbar track + thumb showing window position inside all rows.
    if total > shown {
        let track_x = left_x + panel_w - 7.0 * PX_W;
        let track_h = (shown as f32) * row_h;
        let track_cy = rows_top + 0.5 * track_h;
        plan.push_rect(track_x, track_cy, 3.0 * PX_W, track_h, COL_TRACK);
        let thumb_h = (track_h * (shown as f32 / total as f32)).max(12.0 * PX_H);
        let max_off = (total - shown).max(1) as f32;
        let frac = win_start as f32 / max_off;
        let thumb_cy = rows_top + 0.5 * thumb_h + frac * (track_h - thumb_h);
        plan.push_rect(track_x, thumb_cy, 3.0 * PX_W, thumb_h, COL_CYAN);
    }

    // Footer separator + either active toast or concise control hint (always crisp 2x integer scale).
    let footer_top = top_y + header_h + body_h;
    plan.push_rect(cx, footer_top, panel_w - 16.0 * PX_W, 2.0 * PX_H, Rgba::new(56, 189, 248, 100));
    let footer_ty = footer_top + 0.5 * (footer_h - glyph_h_px);
    let footer_color = if !mv.toast.is_empty() { COL_EMERALD } else { COL_AMBER };
    let footer_slice = if full_footer {
        &footer_raw[..footer_raw.len().min(MAX_FOOTER_CHARS)]
    } else {
        fit_text_prefix(footer_raw, MAX_FOOTER_CHARS, plan.remaining_rects())
    };
    draw_text_left(plan, footer_slice, left_x + 14.0 * PX_W, footer_ty, MENU_FONT_SCALE, footer_color);
    true
}

fn draw_progress_bar(
    plan: &mut HudPlan,
    cx: f32,
    cy: f32,
    w: f32,
    h: f32,
    pct: u8,
    fill_color: Rgba,
) {
    plan.push_rect(cx, cy, w, h, COL_TRACK);
    let clamped = pct.min(100);
    if clamped > 0 {
        let frac = f32::from(clamped) / 100.0;
        let fill_w = (w * frac).max(2.0 * PX_W);
        let fill_cx = (cx - 0.5 * w) + 0.5 * fill_w;
        plan.push_rect(fill_cx, cy, fill_w, h, fill_color);
    }
}

/// Width of `char_count` characters in normalized screen coordinates.
pub fn measure_text_w(char_count: usize, scale: f32) -> f32 {
    if char_count == 0 {
        0.0
    } else {
        ((char_count * GLYPH_ADVANCE - 1) as f32) * scale * PX_W
    }
}

/// Rasterizes centered uppercase ASCII bytes at `(center_x, top_y)` using 2D run-merging.
pub fn draw_text_centered(
    plan: &mut HudPlan,
    text: &[u8],
    center_x: f32,
    top_y: f32,
    scale: f32,
    color: Rgba,
) -> usize {
    if text.is_empty() || scale <= 0.0 {
        return 0;
    }
    let total_w = measure_text_w(text.len(), scale);
    let left_x = center_x - 0.5 * total_w;
    draw_text_left(plan, text, left_x, top_y, scale, color)
}

/// Rasterizes left-aligned uppercase ASCII bytes starting at `(left_x, top_y)`
/// using horizontal row-run merging combined with vertical continuation merging.
///
/// Guarantees:
/// - **Whole-glyph atomicity**: if a glyph's `entry.len` rectangles do not all fit in
///   `plan.remaining_rects()`, sets `plan.clipped_text = true` and stops cleanly BEFORE
///   emitting a partial/corrupted letter.
/// - **Pixel-grid edge snapping**: adjacent merged rectangles within one glyph share exact
///   snapped logical pixel edges (`PX_W` / `PX_H`) with `>= 1.0 px` minimum stroke thickness,
///   eliminating sub-pixel gaps and vanished bars on `E`/`F`/`R`/`S`/`8`.
///
/// Returns the number of [`RectCmd`] primitives emitted.
pub fn draw_text_left(
    plan: &mut HudPlan,
    text: &[u8],
    left_x: f32,
    top_y: f32,
    scale: f32,
    color: Rgba,
) -> usize {
    if text.is_empty() || !scale.is_finite() || scale <= 0.0 || !left_x.is_finite() || !top_y.is_finite() {
        return 0;
    }
    let before = plan.rects.len();
    let origin_x_px = (left_x / PX_W).round();
    let origin_y_px = (top_y / PX_H).round();

    for (idx, &raw_ch) in text.iter().enumerate() {
        let ch = raw_ch.to_ascii_uppercase();
        if ch == b' ' {
            continue;
        }
        let entry = glyph_compiled(ch);
        if entry.len == 0 {
            continue;
        }
        let needed = usize::from(entry.len);
        if plan.remaining_rects() < needed {
            plan.clipped_text = true;
            break;
        }
        let gx_px = origin_x_px + ((idx * GLYPH_ADVANCE) as f32 * scale).round();
        let glyph_mark = plan.rects.len();
        let mut ok = true;
        let mut r_idx = 0usize;
        while r_idx < needed {
            let (c0, c1, r0, r1) = entry.rects[r_idx];
            let x0 = (gx_px + f32::from(c0) * scale).round();
            let x1 = (gx_px + f32::from(c1) * scale).round().max(x0 + 1.0);
            let y0 = (origin_y_px + f32::from(r0) * scale).round();
            let y1 = (origin_y_px + f32::from(r1) * scale).round().max(y0 + 1.0);
            let w = (x1 - x0) * PX_W;
            let h = (y1 - y0) * PX_H;
            let cx = (x0 + 0.5 * (x1 - x0)) * PX_W;
            let cy = (y0 + 0.5 * (y1 - y0)) * PX_H;
            if !plan.push_rect(cx, cy, w, h, color) {
                ok = false;
                break;
            }
            r_idx += 1;
        }
        if !ok {
            plan.rollback(glyph_mark);
            plan.clipped_text = true;
            break;
        }
    }
    plan.rects.len() - before
}

/// Precompiled rectangle list for a single 5x7 glyph.
#[derive(Debug, Clone, Copy)]
pub struct CompiledGlyph {
    pub rects: [(u8, u8, u8, u8); 21],
    pub len: u8,
}

const COMPILED_GLYPHS: [CompiledGlyph; 128] = {
    let mut table = [CompiledGlyph { rects: [(0, 0, 0, 0); 21], len: 0 }; 128];
    let mut ch = 0usize;
    while ch < 128 {
        if let Some(rows) = glyph_rows(ch as u8) {
            let (rects, len) = merge_glyph_runs(rows);
            table[ch] = CompiledGlyph { rects, len: len as u8 };
        }
        ch += 1;
    }
    table
};

/// O(1) lookup of the compile-time run-merged rectangles for ASCII `ch`.
#[inline]
pub const fn glyph_compiled(ch: u8) -> &'static CompiledGlyph {
    if ch < 128 {
        &COMPILED_GLYPHS[ch as usize]
    } else {
        &COMPILED_GLYPHS[b' ' as usize]
    }
}

/// Decomposes a 5x7 glyph bitmap into exact non-overlapping `(c0, c1, r0, r1)`
/// rectangles by evaluating horizontal-scanline + vertical-continuation merging,
/// vertical-column + horizontal-continuation merging, and greedy maximal-area
/// rectangle partitioning, selecting the minimal rectangle count at compile time.
pub const fn merge_glyph_runs(rows: [u8; GLYPH_H]) -> ([(u8, u8, u8, u8); 21], usize) {
    let (h_rects, h_len) = merge_horiz_then_vert(rows);
    let (v_rects, v_len) = merge_vert_then_horiz(rows);
    let (g_rects, g_len) = merge_greedy_2d(rows);

    if g_len <= h_len && g_len <= v_len {
        (g_rects, g_len)
    } else if v_len <= h_len {
        (v_rects, v_len)
    } else {
        (h_rects, h_len)
    }
}

const fn merge_horiz_then_vert(rows: [u8; GLYPH_H]) -> ([(u8, u8, u8, u8); 21], usize) {
    let mut out = [(0u8, 0u8, 0u8, 0u8); 21];
    let mut out_len = 0usize;
    let mut active = [(0u8, 0u8, 0u8, 0u8); 3];
    let mut active_len = 0usize;

    let mut r_idx = 0usize;
    while r_idx < GLYPH_H {
        let bits = rows[r_idx];
        let r = r_idx as u8;
        let mut row_runs = [(0u8, 0u8); 3];
        let mut row_len = 0usize;

        let mut col = 0u8;
        while (col as usize) < GLYPH_W {
            let mask = 1u8 << (GLYPH_W - 1 - col as usize);
            if bits & mask != 0 {
                let start = col;
                col += 1;
                while (col as usize) < GLYPH_W && (bits & (1u8 << (GLYPH_W - 1 - col as usize))) != 0 {
                    col += 1;
                }
                row_runs[row_len] = (start, col);
                row_len += 1;
            } else {
                col += 1;
            }
        }

        let mut used = [false; 3];
        let mut next_active = [(0u8, 0u8, 0u8, 0u8); 3];
        let mut next_len = 0usize;

        let mut a = 0usize;
        while a < active_len {
            let (c0, c1, r0, r1) = active[a];
            let mut found = None;
            let mut i = 0usize;
            while i < row_len {
                if !used[i] && row_runs[i].0 == c0 && row_runs[i].1 == c1 {
                    found = Some(i);
                    break;
                }
                i += 1;
            }
            if let Some(pos) = found {
                used[pos] = true;
                next_active[next_len] = (c0, c1, r0, r + 1);
                next_len += 1;
            } else {
                out[out_len] = (c0, c1, r0, r1);
                out_len += 1;
            }
            a += 1;
        }

        let mut i = 0usize;
        while i < row_len {
            if !used[i] {
                let (c0, c1) = row_runs[i];
                next_active[next_len] = (c0, c1, r, r + 1);
                next_len += 1;
            }
            i += 1;
        }

        active = next_active;
        active_len = next_len;
        r_idx += 1;
    }

    let mut a = 0usize;
    while a < active_len {
        out[out_len] = active[a];
        out_len += 1;
        a += 1;
    }

    (out, out_len)
}

const fn merge_vert_then_horiz(rows: [u8; GLYPH_H]) -> ([(u8, u8, u8, u8); 21], usize) {
    let mut out = [(0u8, 0u8, 0u8, 0u8); 21];
    let mut out_len = 0usize;
    let mut active = [(0u8, 0u8, 0u8, 0u8); 4];
    let mut active_len = 0usize;

    let mut c_idx = 0usize;
    while c_idx < GLYPH_W {
        let c = c_idx as u8;
        let mask = 1u8 << (GLYPH_W - 1 - c_idx);
        let mut col_runs = [(0u8, 0u8); 4];
        let mut col_len = 0usize;

        let mut r = 0u8;
        while (r as usize) < GLYPH_H {
            if rows[r as usize] & mask != 0 {
                let start = r;
                r += 1;
                while (r as usize) < GLYPH_H && (rows[r as usize] & mask) != 0 {
                    r += 1;
                }
                col_runs[col_len] = (start, r);
                col_len += 1;
            } else {
                r += 1;
            }
        }

        let mut used = [false; 4];
        let mut next_active = [(0u8, 0u8, 0u8, 0u8); 4];
        let mut next_len = 0usize;

        let mut a = 0usize;
        while a < active_len {
            let (c0, c1, r0, r1) = active[a];
            let mut found = None;
            let mut i = 0usize;
            while i < col_len {
                if !used[i] && col_runs[i].0 == r0 && col_runs[i].1 == r1 {
                    found = Some(i);
                    break;
                }
                i += 1;
            }
            if let Some(pos) = found {
                used[pos] = true;
                next_active[next_len] = (c0, c + 1, r0, r1);
                next_len += 1;
            } else {
                out[out_len] = (c0, c1, r0, r1);
                out_len += 1;
            }
            a += 1;
        }

        let mut i = 0usize;
        while i < col_len {
            if !used[i] {
                let (r0, r1) = col_runs[i];
                next_active[next_len] = (c, c + 1, r0, r1);
                next_len += 1;
            }
            i += 1;
        }

        active = next_active;
        active_len = next_len;
        c_idx += 1;
    }

    let mut a = 0usize;
    while a < active_len {
        out[out_len] = active[a];
        out_len += 1;
        a += 1;
    }

    (out, out_len)
}

const fn merge_greedy_2d(mut rows: [u8; GLYPH_H]) -> ([(u8, u8, u8, u8); 21], usize) {
    let mut out = [(0u8, 0u8, 0u8, 0u8); 21];
    let mut out_len = 0usize;

    loop {
        let mut best = (0u8, 0u8, 0u8, 0u8);
        let mut best_area = 0usize;

        let mut r0 = 0usize;
        while r0 < GLYPH_H {
            let mut c0 = 0usize;
            while c0 < GLYPH_W {
                let mut c1 = c0 + 1;
                while c1 <= GLYPH_W {
                    let width_mask = ((1u8 << (c1 - c0)) - 1) << (GLYPH_W - c1);
                    let mut r1 = r0;
                    while r1 < GLYPH_H && (rows[r1] & width_mask) == width_mask {
                        r1 += 1;
                        let area = (c1 - c0) * (r1 - r0);
                        if area > best_area {
                            best_area = area;
                            best = (c0 as u8, c1 as u8, r0 as u8, r1 as u8);
                        }
                    }
                    c1 += 1;
                }
                c0 += 1;
            }
            r0 += 1;
        }

        if best_area == 0 || out_len >= 21 {
            break;
        }
        let (bc0, bc1, br0, br1) = best;
        let clear_mask = !(((1u8 << (bc1 - bc0)) - 1) << (GLYPH_W - bc1 as usize));
        let mut r = br0 as usize;
        while r < br1 as usize {
            rows[r] &= clear_mask;
            r += 1;
        }
        out[out_len] = best;
        out_len += 1;
    }

    (out, out_len)
}

fn activity_kind_title(kind: u8) -> &'static str {
    match kind {
        activity::KIND_WANTED_ESCAPE => "WANTED ESCAPE",
        activity::KIND_CHECKPOINT_RUN => "CHECKPOINT RUN",
        activity::KIND_HOLDOUT => "CO-OP HOLDOUT",
        _ => "CO-OP ACTIVITY",
    }
}

pub fn has_valid_target_pos(pos: [f32; 3]) -> bool {
    pos.iter().all(|c| c.is_finite()) && (pos[0].abs() > 0.01 || pos[1].abs() > 0.01)
}

pub fn is_remote_downed(r: &RemotePlayerSlot) -> bool {
    r.active != 0
        && r.player_id != 0
        && r.pos.iter().all(|c| c.is_finite())
        && (r.revive == 1 || r.revive == 2 || (r.revive != 3 && r.flags & pflag::DEAD != 0))
}

fn is_outside_holdout(local_pos: Option<[f32; 3]>, target_pos: [f32; 3], raw_label: &[u8; 64]) -> bool {
    if let Some(lp) = local_pos {
        dist_xy(lp, target_pos) > HOLDOUT_ZONE_RADIUS_M
    } else {
        get_str(raw_label).to_ascii_uppercase().contains("RETURN")
    }
}

fn extract_objective_label(raw_label: &[u8; 64]) -> HudText<40> {
    let raw = get_str(raw_label);
    let body = match raw.find(": ") {
        Some(idx) => &raw[idx + 2..],
        None => raw.as_str(),
    };
    let mut out = HudText::<40>::new();
    out.push_ascii_upper(body.trim());
    out.trim_end();
    out
}

fn extract_fail_reason(raw_label: &[u8; 64]) -> HudText<24> {
    let raw = get_str(raw_label).to_ascii_uppercase();
    let reason = if let Some(idx) = raw.find("FAILED - ") {
        &raw[idx + "FAILED - ".len()..]
    } else if let Some(idx) = raw.find("FAILED: ") {
        &raw[idx + "FAILED: ".len()..]
    } else {
        ""
    };
    let trimmed = reason.split('(').next().unwrap_or(reason).trim();
    let mut out = HudText::<24>::new();
    out.push_ascii_upper(trimmed);
    out.trim_end();
    out
}

fn pulse_wave(now_ms: f64, period_ms: f64) -> f32 {
    if !now_ms.is_finite() || period_ms <= 0.0 {
        return 0.5;
    }
    let phase = (now_ms.rem_euclid(period_ms) / period_ms) * core::f64::consts::TAU;
    (0.5 - 0.5 * phase.cos()) as f32
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn dist_xy(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}

fn dist_less(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (Some(da), Some(db)) => da < db,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Returns the 7 scanlines (5 bits per row, bit 4 = leftmost pixel) of an uppercase ASCII glyph.
pub const fn glyph_rows(ch: u8) -> Option<[u8; GLYPH_H]> {
    let rows = match ch {
        b' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0F, 0x10, 0x10, 0x10, 0x10, 0x10, 0x0F],
        b'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0F, 0x10, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x15, 0x13, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x11, 0x15, 0x15, 0x0A],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x1E, 0x01, 0x01, 0x0E, 0x10, 0x10, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x11, 0x11, 0x11, 0x1F, 0x01, 0x01, 0x01],
        b'5' => [0x1F, 0x10, 0x10, 0x1E, 0x01, 0x01, 0x1E],
        b'6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x01, 0x02, 0x04, 0x04, 0x04],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'%' => [0x19, 0x1A, 0x02, 0x04, 0x08, 0x0B, 0x13],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'*' => [0x00, 0x15, 0x0E, 0x1F, 0x0E, 0x15, 0x00],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        b'(' => [0x06, 0x08, 0x08, 0x08, 0x08, 0x08, 0x06],
        b')' => [0x0C, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0C],
        b'?' => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        b'<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        b'>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        b'#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        b'\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => return None,
    };
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use coop_ipc::put_str;

    fn make_activity(state: u8, kind: u8, pct: u8, timer_sec: u16, score: u32, pos: [f32; 3], label: &str) -> ActivityState {
        let mut a = ActivityState {
            state,
            kind,
            progress_pct: pct,
            timer_sec,
            score,
            target_pos: pos,
            ..ActivityState::default()
        };
        put_str(&mut a.label, label);
        a
    }

    fn make_remote(id: u8, pos: [f32; 3], revive: u8, revive_pct: u8, dead_flag: bool) -> RemotePlayerSlot {
        RemotePlayerSlot {
            active: 1,
            player_id: id,
            pos,
            revive,
            revive_pct,
            flags: if dead_flag { pflag::DEAD } else { 0 },
            ..RemotePlayerSlot::default()
        }
    }

    #[test]
    fn glyph_run_merging_is_lossless_and_cuts_rect_count_dramatically() {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:%/-!.+*[]()?,<>#=_' ";
        let mut total_raw_pixels = 0usize;
        let mut total_merged_rects = 0usize;

        for &ch in alphabet {
            let rows = glyph_rows(ch).expect("supported glyph");
            let (runs, count) = merge_glyph_runs(rows);

            let mut grid = [[0u8; GLYPH_W]; GLYPH_H];
            for &(c0, c1, r0, r1) in &runs[..count] {
                assert!(c0 < c1 && (c1 as usize) <= GLYPH_W);
                assert!(r0 < r1 && (r1 as usize) <= GLYPH_H);
                for row in &mut grid[r0 as usize..r1 as usize] {
                    for cell in &mut row[c0 as usize..c1 as usize] {
                        *cell += 1;
                    }
                }
            }

            // Every merged rectangle must partition the lit pixels 1:1 with zero overlap.
            let mut lit = 0usize;
            for (r, (&row_bits, row_cells)) in rows.iter().zip(&grid).enumerate() {
                for (c, &actual) in row_cells.iter().enumerate() {
                    let expected = u8::from((row_bits & (1u8 << (GLYPH_W - 1 - c))) != 0);
                    assert_eq!(actual, expected, "pixel mismatch on glyph {:?} at ({c},{r})", ch as char);
                    lit += usize::from(expected);
                }
            }
            total_raw_pixels += lit;
            total_merged_rects += count;
        }

        // Across the full glyph table, 2D run merging reduces primitive count by > 60%.
        assert!(
            total_merged_rects * 100 < total_raw_pixels * 40,
            "expected >60% reduction: {total_merged_rects} rects vs {total_raw_pixels} raw pixels"
        );

        // Single '-' is 1 horizontal bar; 'T' is 2 rects (top bar + vertical stem); 26-char string <= 65 rects.
        assert_eq!(merge_glyph_runs(glyph_rows(b'-').unwrap()).1, 1);
        assert_eq!(merge_glyph_runs(glyph_rows(b'T').unwrap()).1, 2);
        assert_eq!(merge_glyph_runs(glyph_rows(b'L').unwrap()).1, 2);

        let mut plan = HudPlan::default();
        let sample = b"CHECKPOINT 1/4 - HOLD IT! ";
        assert_eq!(sample.len(), 26);
        let emitted = draw_text_centered(&mut plan, sample, 0.5, 0.1, 2.0, COL_TEXT);
        let raw_lit: usize = sample
            .iter()
            .filter_map(|&b| glyph_rows(b))
            .flat_map(|rows| rows.into_iter().map(|r| r.count_ones() as usize))
            .sum();
        assert!(
            emitted <= 75 && emitted * 100 < raw_lit * 35,
            "26-char string should cut rect count by >65%: got {emitted} rects vs {raw_lit} raw pixels"
        );
    }

    #[test]
    fn rect_budget_hard_cap_never_exceeds_max_rects_per_frame() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState { local_revive: 1, ..PartyState::default() };
        let act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_CHECKPOINT_RUN,
            55,
            98,
            500,
            [250.0, 120.0, 15.0],
            "Checkpoint Run: CHECKPOINT 2/5 - HARBOR BRIDGE",
        );
        let remotes = [
            make_remote(2, [2.0, 0.0, 0.0], 1, 0, true),
            make_remote(3, [3.0, 0.0, 0.0], 1, 0, true),
            make_remote(4, [3.5, 0.0, 0.0], 1, 0, true),
            make_remote(5, [3.8, 0.0, 0.0], 2, 75, true),
        ];
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 0.0]),
                party: &party,
                remotes: &remotes,
                activity: Some(&act),
                now_ms: 1_250.0,
            },
            &mut plan,
            |_| Some([0.5, 0.45]),
        );
        assert!(plan.rects.len() <= MAX_RECTS_PER_FRAME);

        // Hammer `draw_text_left` directly past the cap and verify strict clamping at <= MAX_RECTS_PER_FRAME
        // with whole-glyph atomicity (never half-drawing a letter when fewer rects than glyph.len remain).
        for _ in 0..40 {
            draw_text_left(&mut plan, b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", 0.1, 0.5, 1.5, COL_TEXT);
        }
        assert!(plan.rects.len() <= MAX_RECTS_PER_FRAME);
        assert!(plan.clipped_text);
        for r in &plan.rects {
            assert!((0.0..=1.0).contains(&r.cx) && (0.0..=1.0).contains(&r.cy));
            assert!(r.w > 0.0 && r.h > 0.0);
        }
    }

    #[test]
    fn activity_banners_cover_wanted_checkpoint_and_holdout_inside_or_outside_zone() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();

        // 1. WantedEscape while wanted vs clear.
        let mut party = PartyState { party_wanted: 3, ..PartyState::default() };
        let wanted_act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_WANTED_ESCAPE,
            40,
            165,
            300,
            [0.0; 3],
            "3-Star Police Escape: EVADE POLICE - LOSE ALL STARS",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([10.0, 10.0, 0.0]),
                party: &party,
                remotes: &[],
                activity: Some(&wanted_act),
                now_ms: 500.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_header.as_str(), "WANTED ESCAPE  02:45");
        assert_eq!(plan.top_action.as_str(), "EVADE POLICE - LOSE ALL STARS");
        assert!(plan.radar.is_none());

        party.party_wanted = 0;
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([10.0, 10.0, 0.0]),
                party: &party,
                remotes: &[],
                activity: Some(&wanted_act),
                now_ms: 600.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_action.as_str(), "CLEAR! HOLD 0 STARS");

        // 2. CheckpointRun with live distance, 3D projected GOAL badge, WorldLight, and RadarTarget.
        let cp_act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_CHECKPOINT_RUN,
            40,
            98,
            500,
            [185.0, 0.0, 10.0],
            "Checkpoint Run: CHECKPOINT 2/5",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 10.0]),
                party: &party,
                remotes: &[],
                activity: Some(&cp_act),
                now_ms: 1_000.0,
            },
            &mut plan,
            |_| Some([0.52, 0.42]),
        );
        assert_eq!(plan.top_header.as_str(), "CHECKPOINT RUN  01:38");
        assert_eq!(plan.top_action.as_str(), "CHECKPOINT 2/5  185M");
        assert_eq!(plan.waypoint_badge.as_str(), "GOAL 185M");
        assert_eq!(plan.lights().len(), 1);
        assert_eq!(plan.lights()[0].pos, [185.0, 0.0, 11.5]);
        assert_eq!(plan.radar, Some(RadarTarget { pos: [185.0, 0.0, 10.0], radius_m: CHECKPOINT_RADIUS_M }));

        // 3. Holdout inside radius vs outside radius.
        let hold_act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_HOLDOUT,
            65,
            112,
            750,
            [100.0, 100.0, 20.0],
            "Zone Holdout: HOLD ZONE - WAVE 2 (18S)",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([110.0, 100.0, 20.0]),
                party: &party,
                remotes: &[],
                activity: Some(&hold_act),
                now_ms: 2_000.0,
            },
            &mut plan,
            |_| Some([0.48, 0.38]),
        );
        assert_eq!(plan.top_header.as_str(), "CO-OP HOLDOUT  01:52");
        assert_eq!(plan.top_action.as_str(), "STAY IN ZONE AND SURVIVE");
        assert_eq!(plan.waypoint_badge.as_str(), "ZONE 10M");
        assert_eq!(plan.radar, Some(RadarTarget { pos: [100.0, 100.0, 20.0], radius_m: HOLDOUT_ZONE_RADIUS_M }));

        // Step 48m outside center (> 35m radius) -> pulsing amber RETURN TO ZONE - 48M.
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([148.0, 100.0, 20.0]),
                party: &party,
                remotes: &[],
                activity: Some(&hold_act),
                now_ms: 2_100.0,
            },
            &mut plan,
            |_| Some([0.48, 0.38]),
        );
        assert_eq!(plan.top_action.as_str(), "RETURN TO ZONE - 48M");
        assert_eq!(plan.waypoint_badge.as_str(), "ZONE 48M");
    }

    #[test]
    fn victory_and_failed_banners_hold_for_five_seconds_then_clear() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState::default();

        // Enter Completed at t = 10_000 ms.
        let win_act = make_activity(
            phase_code::COMPLETED,
            activity::KIND_CHECKPOINT_RUN,
            100,
            45,
            1200,
            [0.0; 3],
            "Checkpoint Run: VICTORY! SCORE 1200",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: Some(&win_act),
                now_ms: 10_000.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_action.as_str(), "VICTORY! SCORE 1200");
        assert!(plan.radar.is_none());

        // Server transitions to Cooldown after 2s (t = 12_000 ms) -> Victory banner STILL held!
        let cd_act = make_activity(
            phase_code::COOLDOWN,
            activity::KIND_CHECKPOINT_RUN,
            100,
            8,
            1200,
            [0.0; 3],
            "Checkpoint Run: VICTORY! SCORE 1200 (8S)",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: Some(&cd_act),
                now_ms: 14_900.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_action.as_str(), "VICTORY! SCORE 1200");
        assert!(!plan.rects.is_empty());

        // Past 5.0s (t = 15_001 ms) -> celebration banner clears cleanly even while server finishes cooldown!
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: Some(&cd_act),
                now_ms: 15_001.0,
            },
            &mut plan,
            |_| None,
        );
        assert!(plan.top_action.is_empty());
        assert!(plan.rects.is_empty());

        // Failed activity banner also holds 5s and clears.
        let fail_act = make_activity(
            phase_code::FAILED,
            activity::KIND_HOLDOUT,
            0,
            20,
            0,
            [0.0; 3],
            "Zone Holdout: FAILED - PARTY WIPED",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: Some(&fail_act),
                now_ms: 20_000.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_header.as_str(), "FAILED - PARTY WIPED");
        assert_eq!(plan.top_action.as_str(), "ACTIVITY FAILED");

        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: None,
                now_ms: 24_500.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_action.as_str(), "ACTIVITY FAILED");

        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: None,
                now_ms: 25_001.0,
            },
            &mut plan,
            |_| None,
        );
        assert!(plan.rects.is_empty());
    }

    #[test]
    fn local_and_remote_revive_hud_states_and_world_beacons_render_accurately() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();

        // 1. Local player downed (state 1) & being revived (state 2, 64%).
        let downed_party = PartyState { local_revive: 1, local_revive_pct: 0, ..PartyState::default() };
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &downed_party,
                remotes: &[],
                activity: None,
                now_ms: 100.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.bottom_prompt.as_str(), "YOU ARE DOWN - TEAMMATE STAND OR CROUCH NEAR");

        let reviving_party = PartyState { local_revive: 2, local_revive_pct: 64, ..PartyState::default() };
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &reviving_party,
                remotes: &[],
                activity: None,
                now_ms: 200.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.bottom_prompt.as_str(), "BEING REVIVED  64%");

        // 2. Alive local player with remote downed ally at 28m -> 3D badge "ALLY DOWN 28M" + WorldLight, no bottom bar.
        let alive_party = PartyState::default();
        let far_ally = [make_remote(2, [28.0, 0.0, 0.0], 1, 0, true)];
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &alive_party,
                remotes: &far_ally,
                activity: None,
                now_ms: 300.0,
            },
            &mut plan,
            |_| Some([0.6, 0.5]),
        );
        assert!(plan.bottom_prompt.is_empty());
        assert_eq!(plan.ally_badges().len(), 1);
        assert_eq!(plan.ally_badges()[0].as_str(), "ALLY DOWN 28M");
        assert_eq!(plan.lights().len(), 1);
        assert_eq!(plan.lights()[0].pos, [28.0, 0.0, 1.0]);

        // 3. Approach within 3.2m (<= 4.0m) -> floating badge + bottom rescue prompt!
        let near_ally = [make_remote(2, [3.2, 0.0, 0.0], 1, 0, true)];
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &alive_party,
                remotes: &near_ally,
                activity: None,
                now_ms: 400.0,
            },
            &mut plan,
            |_| Some([0.5, 0.5]),
        );
        assert_eq!(plan.ally_badges()[0].as_str(), "CROUCH OR STAND STILL TO REVIVE");
        assert_eq!(plan.bottom_prompt.as_str(), "STAND STILL OR CROUCH TO REVIVE ALLY");

        // 4. Actively reviving ally (revive == 2, 64%) -> live progress on both 3D badge and bottom bar!
        let rev_ally = [make_remote(2, [2.0, 0.0, 0.0], 2, 64, true)];
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &alive_party,
                remotes: &rev_ally,
                activity: None,
                now_ms: 500.0,
            },
            &mut plan,
            |_| Some([0.5, 0.5]),
        );
        assert_eq!(plan.ally_badges()[0].as_str(), "REVIVING 64%");
        assert_eq!(plan.bottom_prompt.as_str(), "REVIVING ALLY  64%");

        // 5. Cutscene suppresses all 2D rects and 3D lights.
        eng.build(
            &HudInput {
                in_cutscene: true,
                local_pos: Some([0.0; 3]),
                party: &alive_party,
                remotes: &rev_ally,
                activity: None,
                now_ms: 600.0,
            },
            &mut plan,
            |_| Some([0.5, 0.5]),
        );
        assert!(plan.rects.is_empty());
        assert!(plan.lights().is_empty());
    }

    #[test]
    fn nearest_downed_ally_priority_offscreen_projection_and_reset_work_cleanly() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState::default();

        // Ally #2 is 20m away; Ally #3 is 2.8m away and being revived at 80%.
        // Nearest ally (#3) must drive the bottom rescue bar and sort first!
        let remotes = [
            make_remote(2, [20.0, 0.0, 0.0], 1, 0, true),
            make_remote(3, [2.8, 0.0, 0.0], 2, 80, true),
        ];
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 0.0]),
                party: &party,
                remotes: &remotes,
                activity: None,
                now_ms: 1_000.0,
            },
            &mut plan,
            // Off-screen / behind camera (`None`), except extreme corner `[0.99, 0.99]` for near ally.
            |pos| if pos[0] < 5.0 { Some([0.99, 0.99]) } else { None },
        );
        assert_eq!(plan.bottom_prompt.as_str(), "REVIVING ALLY  80%");
        // Both downed teammates still get 3D WorldLight beacons even when one is behind the camera.
        assert_eq!(plan.lights().len(), 2);
        // Only the on-screen ally gets a 2D projected floating badge, clamped safely inside [0..=1].
        assert_eq!(plan.ally_badges().len(), 1);
        assert_eq!(plan.ally_badges()[0].as_str(), "REVIVING 80%");
        for r in &plan.rects {
            assert!((0.0..=1.0).contains(&(r.cx - 0.5 * r.w)));
            assert!((0.0..=1.0).contains(&(r.cx + 0.5 * r.w)));
            assert!((0.0..=1.0).contains(&(r.cy - 0.5 * r.h)));
            assert!((0.0..=1.0).contains(&(r.cy + 0.5 * r.h)));
        }

        // Latch a victory banner, then verify `reset()` clears it immediately.
        let win_act = make_activity(
            phase_code::COMPLETED,
            activity::KIND_WANTED_ESCAPE,
            100,
            30,
            1800,
            [0.0; 3],
            "VICTORY! SCORE 1800",
        );
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: Some(&win_act),
                now_ms: 2_000.0,
            },
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_action.as_str(), "VICTORY! SCORE 1800");

        eng.reset();
        eng.build(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0; 3]),
                party: &party,
                remotes: &[],
                activity: None,
                now_ms: 2_100.0,
            },
            &mut plan,
            |_| None,
        );
        assert!(plan.rects.is_empty());
    }

    #[test]
    fn floating_3d_nameplates_and_f7_coop_menu_render_within_budget() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState::default();
        let mut alive = make_remote(2, [20.0, 0.0, 0.0], 0, 0, false);
        put_str(&mut alive.name, "Buddy");
        alive.health = 150;
        alive.max_health = 200;
        let remotes = [alive];

        let mut menu = crate::menu::CoopMenu::default();
        let _ = menu.step(crate::menu::MenuKeys { toggle: true, ..Default::default() }, true, true, 100.0);
        let mv = menu.view(120.0);
        assert!(mv.open);

        eng.build_with_extras(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 0.0]),
                party: &party,
                remotes: &remotes,
                activity: None,
                now_ms: 120.0,
            },
            true,
            Some(&mv),
            &mut plan,
            |_| Some([0.55, 0.45]),
        );
        assert!(plan.rects.len() > 200 && plan.rects.len() <= MAX_RECTS_PER_FRAME, "rects={}", plan.rects.len());
        for r in &plan.rects {
            assert!((0.0..=1.0).contains(&r.cx) && (0.0..=1.0).contains(&r.cy));
            assert!(r.w > 0.0 && r.h > 0.0);
        }

        // Disabling nameplates and closing the menu emits zero rects.
        let closed = crate::menu::MenuView::default();
        eng.build_with_extras(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 0.0]),
                party: &party,
                remotes: &remotes,
                activity: None,
                now_ms: 140.0,
            },
            false,
            Some(&closed),
            &mut plan,
            |_| Some([0.55, 0.45]),
        );
        assert!(plan.rects.is_empty());
    }

    #[test]
    fn guest_story_guidance_banners_render_within_budget_and_never_claim_completion() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState::default();
        let mut host = make_remote(1, [40.0, 0.0, 10.0], 0, 0, false);
        put_str(&mut host.name, "Host");
        host.health = 200;
        host.max_health = 200;
        host.flags = pflag::IN_MISSION | pflag::IN_CUTSCENE;
        let remotes = [host];

        let mut menu = crate::menu::CoopMenu::default();
        let _ = menu.step(crate::menu::MenuKeys { toggle: true, ..Default::default() }, true, true, 100.0);
        menu.sync_regroup(crate::mission::RegroupMenuHint::HostWaiting("CUTSCENE"));
        menu.set_toast(crate::mission::RegroupBlockReason::HostInCutscene.toast(), 100.0);
        let mv = menu.view(120.0);

        let phases = [
            (GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true }, "HOST IN CUTSCENE", "FREE ROAM - WAIT"),
            (GuestStoryPhase::CutsceneEndedRegroup { host_id: 1, in_mission: false, dist_m: Some(140) }, "CUTSCENE ENDED", "F1 REGROUP  140M"),
            (GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(95), far: true }, "HOST IN MISSION", "F1 REGROUP  95M"),
            (GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(12), far: false }, "HOST IN MISSION", "STAY WITH HOST"),
            (GuestStoryPhase::HostMissionPaused { host_id: 1 }, "HOST IN MISSION", "HOST PAUSED"),
        ];

        for (phase, exp_hdr, exp_act) in phases {
            // 1. Gameplay view (F1 closed): full 2-line story guidance card + 3D host nameplate render cleanly.
            eng.build_with_story(
                &HudInput {
                    in_cutscene: false,
                    local_pos: Some([0.0, 0.0, 10.0]),
                    party: &party,
                    remotes: &remotes,
                    activity: None,
                    now_ms: 120.0,
                },
                true,
                None,
                Some(phase),
                &mut plan,
                |_| Some([0.55, 0.45]),
            );
            assert_eq!(plan.top_header.as_str(), exp_hdr);
            assert_eq!(plan.top_action.as_str(), exp_act);
            // Never claim mission completion, victory, or failure from flag transitions.
            for forbidden in ["COMPLETE", "VICTORY", "PASSED", "FAILED"] {
                assert!(!plan.top_header.as_str().contains(forbidden));
                assert!(!plan.top_action.as_str().contains(forbidden));
            }
            assert!(plan.rects.len() < 220, "story card + nameplate must stay lightweight: {}", plan.rects.len());

            // 2. With F1 menu open (including longest Row 0 + toast), menu renders with headroom and zero clipping.
            eng.build_with_story(
                &HudInput {
                    in_cutscene: false,
                    local_pos: Some([0.0, 0.0, 10.0]),
                    party: &party,
                    remotes: &remotes,
                    activity: None,
                    now_ms: 120.0,
                },
                true,
                Some(&mv),
                Some(phase),
                &mut plan,
                |_| Some([0.55, 0.45]),
            );
            assert!(plan.rects.len() < MAX_RECTS_PER_FRAME, "open F1 menu must never clip: {}", plan.rects.len());
        }

        // Active co-op activity owns the top-center card without overlapping story guidance.
        let act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_HOLDOUT,
            50,
            60,
            100,
            [10.0, 10.0, 10.0],
            "Zone Holdout: HOLD ZONE",
        );
        eng.build_with_story(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([10.0, 10.0, 10.0]),
                party: &party,
                remotes: &remotes,
                activity: Some(&act),
                now_ms: 200.0,
            },
            false,
            None,
            Some(GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true }),
            &mut plan,
            |_| None,
        );
        assert_eq!(plan.top_header.as_str(), "CO-OP HOLDOUT  01:00");

        // Local cutscene suppresses all 2D guidance quads.
        eng.build_with_story(
            &HudInput {
                in_cutscene: true,
                local_pos: Some([0.0, 0.0, 10.0]),
                party: &party,
                remotes: &remotes,
                activity: None,
                now_ms: 300.0,
            },
            true,
            Some(&mv),
            Some(GuestStoryPhase::HostInCutscene { host_id: 1, in_mission: true }),
            &mut plan,
            |_| Some([0.55, 0.45]),
        );
        assert!(plan.rects.is_empty());
    }

    #[test]
    fn story_contract_cards_objective_badge_and_all_f1_rows_stay_within_hud_budget() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState::default();
        let remotes = [make_remote(1, [200.0, 0.0, 10.0], 0, 0, false)];

        let contract_phases = [
            (
                GuestStoryPhase::CheckpointRetryRegroup { host_id: 1, attempt_seq: 2, dist_m: Some(180) },
                "RETRY ATTEMPT 2",
                "F1 REGROUP  180M",
            ),
            (
                GuestStoryPhase::HostMissionObjective {
                    host_id: 1,
                    mission_seq: 1,
                    attempt_seq: 1,
                    obj_dist_m: Some(140),
                    host_dist_m: Some(90),
                    far: true,
                },
                "MISSION OBJ 140M",
                "F1 REGROUP  90M",
            ),
            (
                GuestStoryPhase::PendingHostOutcome { retry_armed: false },
                "MISSION ENDED",
                "WAITING FOR HOST",
            ),
            (
                GuestStoryPhase::PendingHostOutcome { retry_armed: true },
                "MISSION RETRY",
                "WAITING FOR HOST",
            ),
            (
                GuestStoryPhase::HostPendingConfirm { retry_armed: false },
                "MISSION ENDED",
                "F1 TO CONFIRM",
            ),
            (
                GuestStoryPhase::OutcomeBanner { outcome: StoryOutcome::Completed, mission_seq: 1 },
                "MISSION COMPLETE",
                "CONFIRMED BY HOST",
            ),
            (
                GuestStoryPhase::OutcomeBanner { outcome: StoryOutcome::Abandoned, mission_seq: 1 },
                "MISSION ABANDONED",
                "CONFIRMED BY HOST",
            ),
            (
                GuestStoryPhase::OutcomeBanner { outcome: StoryOutcome::HostLeft, mission_seq: 1 },
                "MISSION CLOSED",
                "HOST LEFT SESSION",
            ),
        ];

        for (phase, exp_hdr, exp_act) in contract_phases {
            eng.build_with_story_objective(
                &HudInput {
                    in_cutscene: false,
                    local_pos: Some([0.0, 0.0, 10.0]),
                    party: &party,
                    remotes: &remotes,
                    activity: None,
                    now_ms: 150.0,
                },
                true,
                None,
                Some(phase),
                Some([0.0, 140.0, 10.0]),
                &mut plan,
                |_| Some([0.55, 0.45]),
            );
            assert_eq!(plan.top_header.as_str(), exp_hdr);
            assert_eq!(plan.top_action.as_str(), exp_act);
            // Confirmation cards must never claim a game save was written.
            assert!(!plan.top_header.as_str().contains("SAVE"));
            assert!(!plan.top_action.as_str().contains("SAVE"));
            assert_eq!(plan.waypoint_badge.as_str(), "OBJ 140M");
            assert!(plan.radar.is_some());
            assert!(
                plan.rects.len() <= MAX_RECTS_PER_FRAME,
                "story card + objective badge exceeded HUD cap: {}",
                plan.rects.len()
            );
        }

        // Sweep every selectable row (`0..MENU_ROWS`, including new Story/Objective rows 12-13)
        // with open F1 menu + longest toast and confirm zero clipping inside MAX_RECTS_PER_FRAME.
        let mut menu = crate::menu::CoopMenu::default();
        let none = crate::menu::MenuKeys::default();
        let down = crate::menu::MenuKeys { down: true, ..none };
        let _ = menu.step(crate::menu::MenuKeys { toggle: true, ..none }, true, true, 10.0);
        menu.sync_story(crate::mission::StoryMenuState {
            connected: true,
            valid: true,
            is_host: true,
            phase: coop_ipc::StoryPhase::PendingOutcome,
            mission_seq: 2,
            attempt_seq: 2,
            retry_armed: true,
            objective_active: true,
            local_waypoint_active: true,
        });
        menu.set_toast("ABANDONED", 10.0);
        for row in 0..crate::menu::MENU_ROWS {
            let mv = menu.view(20.0);
            assert_eq!(mv.selected, row);
            // Open F1 menu alone (every row + longest toast) must stay well below MAX_RECTS_PER_FRAME.
            eng.build_with_story_objective(
                &HudInput {
                    in_cutscene: false,
                    local_pos: Some([0.0, 0.0, 10.0]),
                    party: &party,
                    remotes: &remotes,
                    activity: None,
                    now_ms: 20.0,
                },
                false,
                Some(&mv),
                Some(GuestStoryPhase::HostPendingConfirm { retry_armed: true }),
                Some([0.0, 140.0, 10.0]),
                &mut plan,
                |_| Some([0.55, 0.45]),
            );
            if matches!(row, 0 | 12 | 13) {
                assert!(
                    plan.rects.len() < MAX_RECTS_PER_FRAME,
                    "open F1 menu regroup/story row {row} must never clip: {}",
                    plan.rects.len()
                );
            } else {
                assert!(
                    plan.rects.len() <= MAX_RECTS_PER_FRAME,
                    "open F1 menu row {row} exceeded HUD cap: {}",
                    plan.rects.len()
                );
            }
            // With 3D nameplates enabled, total frame rects must remain strictly bounded at <= MAX_RECTS_PER_FRAME.
            eng.build_with_story_objective(
                &HudInput {
                    in_cutscene: false,
                    local_pos: Some([0.0, 0.0, 10.0]),
                    party: &party,
                    remotes: &remotes,
                    activity: None,
                    now_ms: 20.0,
                },
                true,
                Some(&mv),
                Some(GuestStoryPhase::HostPendingConfirm { retry_armed: true }),
                Some([0.0, 140.0, 10.0]),
                &mut plan,
                |_| Some([0.55, 0.45]),
            );
            assert!(
                plan.rects.len() <= MAX_RECTS_PER_FRAME,
                "open F1 menu row {row} + nameplate exceeded HUD cap: {}",
                plan.rects.len()
            );
            let t = 40.0 + (row as f64) * 40.0;
            let _ = menu.step(down, true, true, t);
            let _ = menu.step(none, true, true, t + 10.0);
        }

        // Free-roam Phase 4 activity still owns both top banner AND radar/3D waypoint badge.
        let act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_CHECKPOINT_RUN,
            25,
            90,
            120,
            [50.0, 0.0, 10.0],
            "Street Sprint",
        );
        eng.build_with_story_objective(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 10.0]),
                party: &party,
                remotes: &remotes,
                activity: Some(&act),
                now_ms: 500.0,
            },
            false,
            None,
            Some(GuestStoryPhase::HostInMission { host_id: 1, dist_m: Some(200), far: true }),
            Some([0.0, 140.0, 10.0]),
            &mut plan,
            |_| Some([0.50, 0.50]),
        );
        assert_eq!(plan.waypoint_badge.as_str(), "GOAL 50M");
        assert_eq!(plan.radar.unwrap().pos, [50.0, 0.0, 10.0]);
    }

    #[test]
    fn f1_menu_never_corrupts_or_half_draws_letters_under_all_rows_toasts_and_dynamic_budgets() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState::default();
        let mut peer1 = make_remote(1, [20.0, 0.0, 10.0], 0, 0, false);
        put_str(&mut peer1.name, "MateOne");
        peer1.health = 180;
        peer1.max_health = 200;
        let mut peer2 = make_remote(2, [30.0, 0.0, 10.0], 0, 0, false);
        put_str(&mut peer2.name, "MateTwo");
        peer2.health = 120;
        peer2.max_health = 200;
        let remotes = [peer1, peer2];

        // 1. Sweep EVERY row 0..MENU_ROWS with longest toast AND active nameplates AND simulated
        //    engine DrawRectRt pressure (`used = 0, 60, 140` slots): NEVER half-draws a letter!
        for engine_used in [0u32, 60, 140] {
            let budget = compute_frame_rect_budget(engine_used);
            let mut menu = crate::menu::CoopMenu::default();
            let none = crate::menu::MenuKeys::default();
            let down = crate::menu::MenuKeys { down: true, ..none };
            let _ = menu.step(crate::menu::MenuKeys { toggle: true, ..none }, true, true, 10.0);
            menu.set_toast("USE F1->LOOK (SAFE WARDROBE)", 10.0);
            for row in 0..crate::menu::MENU_ROWS {
                let mv = menu.view(20.0);
                eng.build_with_budget(
                    &HudInput {
                        in_cutscene: false,
                        local_pos: Some([0.0, 0.0, 10.0]),
                        party: &party,
                        remotes: &remotes,
                        activity: None,
                        now_ms: 20.0,
                    },
                    true,
                    Some(&mv),
                    None,
                    None,
                    budget,
                    &mut plan,
                    |_| Some([0.55, 0.45]),
                );
                assert!(
                    plan.rects.len() <= budget,
                    "engine_used={engine_used} row={row}: {} > {budget}",
                    plan.rects.len()
                );
                assert!(
                    !plan.clipped_text,
                    "engine_used={engine_used} row={row}: F1 menu must NEVER emit clipped/corrupted glyphs"
                );
                assert!(!plan.rects.is_empty(), "F1 menu must remain visible even at engine_used={engine_used}");
                // Verify submit-time whole-widget slicing never slices inside a glyph even if engine
                // rect usage spikes unexpectedly right before DrawRectRt submission.
                for late_avail in [0usize, 50, 150, 220, 350] {
                    let safe_n = plan.complete_rect_count_within(late_avail);
                    assert!(safe_n <= late_avail && safe_n <= plan.rects.len());
                    assert!(
                        safe_n == 0 || safe_n == plan.rects.len() || plan.widget_ends[..plan.widget_count].contains(&safe_n),
                        "submit slice {safe_n} must always land on a whole-widget boundary"
                    );
                }
                let t = 40.0 + (row as f64) * 40.0;
                let _ = menu.step(down, true, true, t);
                let _ = menu.step(none, true, true, t + 10.0);
            }
        }

        // 2. Direct whole-glyph atomicity check: with 3 rects left and `'B'` needing 6 rects,
        //    draw_text_left emits 0 rects (NEVER 3 of 6 corrupted strokes!).
        plan.clear();
        plan.set_budget(3);
        let emitted = draw_text_left(&mut plan, b"B", 0.1, 0.1, 2.0, COL_TEXT);
        assert_eq!(emitted, 0, "glyph needing > remaining rects must never be half-drawn");
        assert!(plan.rects.is_empty());
        assert!(plan.clipped_text);

        // 3. UTF-8 safety in HudText::push_exact_upper (1 space per non-ASCII char, never 2-4 garbage bytes)
        //    and new ASCII glyphs (`#`, `=`, `_`, `'`).
        let mut t = HudText::<24>::new();
        t.push_exact_upper("HELI #1/3");
        assert_eq!(t.as_str(), "HELI #1/3");
        assert!(glyph_compiled(b'#').len > 0);
        let mut utf = HudText::<24>::new();
        utf.push_exact_upper("AéB");
        assert_eq!(utf.as_str(), "A B", "multi-byte UTF-8 char must map to single space, not 2 bytes");
    }

    #[test]
    fn hud_frame_submit_guard_prevents_double_alpha_and_recovers_after_buffer_wipe_or_flip() {
        let mut g = HudFrameSubmitGuard::default();

        // Frame 100, write_idx 0, empty buffer -> must submit.
        assert!(g.should_submit(Some(100), Some((0, 0))));
        g.record_submit(Some(100), Some((0, 210)), 210, 0);

        // Same frame 100, same write_idx 0, buffer still holds >= 210 quads -> skip (no double-alpha!).
        assert!(!g.should_submit(Some(100), Some((0, 210))));
        assert!(!g.should_submit(Some(100), Some((0, 245))));

        // Engine FUN_1406ae930 wipes the buffer mid-frame (count drops back to 0 on SAME frame 100!)
        // -> guard detects wipe immediately and re-submits so frame 100 never flickers blank!
        assert!(g.should_submit(Some(100), Some((0, 0))));
        g.record_submit(Some(100), Some((0, 210)), 210, 0);
        assert!(!g.should_submit(Some(100), Some((0, 210))));

        // Engine FUN_140511a80 flips double-buffer write index 0 -> 1 before frame counter increments
        // -> guard detects flip and submits cleanly into buffer 1!
        assert!(g.should_submit(Some(100), Some((1, 0))));
        g.record_submit(Some(100), Some((1, 210)), 210, 0);
        assert!(!g.should_submit(Some(100), Some((1, 210))));

        // Next frame 101 -> must submit.
        assert!(g.should_submit(Some(101), Some((1, 0))));

        // Zero-rect submission (e.g. engine momentarily full) never latches out later retries!
        let mut g2 = HudFrameSubmitGuard::default();
        g2.record_submit(Some(200), Some((0, 400)), 0, 0);
        assert!(g2.should_submit(Some(200), Some((0, 10))));
    }

    #[test]
    fn hud_coexistence_preserves_revive_and_f1_menu_without_corrupting_letters() {
        let mut eng = HudEngine::default();
        let mut plan = HudPlan::default();
        let party = PartyState { local_revive: 2, local_revive_pct: 64, local_reviver: 1, ..PartyState::default() };

        let mut peer1 = make_remote(1, [3.0, 0.0, 10.0], 1, 0, true);
        put_str(&mut peer1.name, "MateOne");
        let mut peer2 = make_remote(2, [12.0, 0.0, 10.0], 1, 0, true);
        put_str(&mut peer2.name, "MateTwo");
        let remotes = [peer1, peer2];

        let act = make_activity(
            phase_code::ACTIVE,
            activity::KIND_HOLDOUT,
            42,
            65,
            500,
            [30.0, 15.0, 10.0],
            "Zone Holdout: HOLD ZONE - WAVE 2 (18S)",
        );

        let mut menu = crate::menu::CoopMenu::default();
        let _ = menu.step(crate::menu::MenuKeys { toggle: true, ..Default::default() }, true, true, 10.0);
        menu.set_toast("USE F1->LOOK (SAFE WARDROBE)", 10.0);
        let mv = menu.view(20.0);

        // Tight engine pressure (`engine_used = 80` -> 312 rect ceiling) with EVERY HUD widget active:
        // local downed revive card + open F1 menu + longest toast + Holdout card + 2 downed ally badges + nameplates.
        let budget = compute_frame_rect_budget(80);
        eng.build_with_budget(
            &HudInput {
                in_cutscene: false,
                local_pos: Some([0.0, 0.0, 10.0]),
                party: &party,
                remotes: &remotes,
                activity: Some(&act),
                now_ms: 20.0,
            },
            true,
            Some(&mv),
            None,
            None,
            budget,
            &mut plan,
            |_| Some([0.5, 0.4]),
        );

        assert!(plan.rects.len() <= budget, "coexistence plan {} exceeded budget {budget}", plan.rects.len());
        assert!(!plan.clipped_text, "coexistence must drop whole lower-priority widgets, never clip glyphs");
        assert!(plan.widget_count >= 2, "both survival revive card and open F1 menu must commit cleanly");
        assert!(plan.min_widget_rects() > 0 && plan.min_widget_rects() <= plan.rects.len());
        assert_eq!(plan.complete_rect_count_within(plan.min_widget_rects() - 1), 0);
        assert_eq!(plan.complete_rect_count_within(plan.min_widget_rects()), plan.min_widget_rects());
    }
}
