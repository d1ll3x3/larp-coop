//! Script-thread in-game HUD, radar & 3D beacon renderer for co-op activities and revive feedback.
//!
//! Executes [`crate::hud::HudEngine`] on the title's script thread and dispatches
//! verified build `1.0.2.1` primitives:
//! - `SetScriptGfxDrawOrder(7)` + `DrawRectRt(-1, ...)` on the main screen (`rt_slot = -1`),
//! - `GetScreenCoordFromWorldCoord` for 3D-to-2D waypoint and downed-ally projection,
//! - `DrawLightWithRange` for pulsing 3D world beacons at objectives and fallen teammates,
//! - `BlipAddForCoords` / `SetBlipCoords` / `SetBlipScale` / `RemoveBlip` +
//!   `SetPausemapCoordsWithRadius` / `ClearPausemapCoords` for radar and pause-map guidance.

use crate::hud::{
    HudEngine, HudFrameSubmitGuard, HudInput, HudPlan, HudSubmitRecord, RadarTarget, compute_frame_rect_budget,
};
use crate::map::{BLIPS_EVERY_MS, Keeper, OnKeeper, STYLES_AGAIN_MS, WAYPOINT_BLIP_STYLES, name_hash};
use crate::native::{Args, Native};

use super::rt::{self, call};

const OBJECTIVE_BLIP_SCALE: f32 = 1.15;
const OBJECTIVE_MOVE_EPS_M: f32 = 1.0;

const OBJECTIVE_STYLES: [(&str, u32); 5] = [
    ("BLIP_STYLE_OBJECTIVE", name_hash("BLIP_STYLE_OBJECTIVE")),
    WAYPOINT_BLIP_STYLES[0],
    WAYPOINT_BLIP_STYLES[1],
    WAYPOINT_BLIP_STYLES[3],
    WAYPOINT_BLIP_STYLES[4],
];

/// Per-tick script-thread context passed to [`Hud::tick`].
pub struct HudCtx<'a> {
    pub enabled: bool,
    pub in_cutscene: bool,
    pub local_pos: Option<[f32; 3]>,
    pub party: &'a coop_ipc::PartyState,
    pub remotes: &'a [coop_ipc::RemotePlayerSlot],
    pub activity: Option<&'a coop_ipc::ActivityState>,
    pub nameplates_enabled: bool,
    pub menu: Option<&'a crate::menu::MenuView>,
    pub story_guidance: Option<crate::mission::GuestStoryPhase>,
    pub story_objective: Option<[f32; 3]>,
    pub now: f64,
}

/// Script-thread HUD, radar objective blip, pause-map radius & 3D beacon manager.
#[derive(Default)]
pub struct Hud {
    engine: HudEngine,
    plan: HudPlan,
    keeper: Keeper,
    blip: Option<i32>,
    blip_pos: Option<[f32; 3]>,
    blip_moved_ms: Option<f64>,
    blip_style: Option<u32>,
    style_tried_ms: Option<f64>,
    pausemap_active: bool,
    pausemap_pos: [f32; 3],
    pausemap_radius: f32,
    submit_guard: HudFrameSubmitGuard,
}

impl Hud {
    /// Whether an objective blip or pause-map highlight is currently owned on the game side.
    pub fn has_resources(&self) -> bool {
        self.blip.is_some() || self.pausemap_active
    }

    /// Whether cached 2D HUD quads or 3D beacons are active and need per-render-frame submission.
    pub fn has_drawables(&self) -> bool {
        !self.plan.rects.is_empty() || !self.plan.lights().is_empty()
    }

    /// Minimum free `DrawRectRt` slots required before a same-frame resubmit can draw anything
    /// (`0` when 3D lights are active or no 2D rects are queued).
    pub fn min_resubmit_budget(&self) -> usize {
        if !self.plan.lights().is_empty() {
            0
        } else {
            self.plan.min_widget_rects()
        }
    }

    /// Last successfully submitted `(frame_count, write_idx, end_slot)` batch, if any.
    pub fn last_submit(&self) -> Option<HudSubmitRecord> {
        self.submit_guard.last()
    }
    /// Evaluates and draws all active co-op activity and revive HUD widgets,
    /// 3D world beacons, radar objective blips, and pause-map highlights.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    pub unsafe fn tick(&mut self, ctx: &HudCtx<'_>) {
        if !ctx.enabled {
            if self.blip.is_some() || self.pausemap_active {
                // SAFETY: caller guarantees execution on the script thread.
                unsafe { self.clear() };
            } else {
                self.engine.reset();
                self.plan.clear();
            }
            return;
        }

        // Track the dominant script keeper so objective blips never attach to a short-lived script.
        // SAFETY: script thread.
        let keeper_state = unsafe { rt::script_now() }.map(|s| self.keeper.ride(s, ctx.now));
        if matches!(keeper_state, Some(OnKeeper::Yes { fresh: true })) {
            // Previous keeper script ended along with any blips it owned.
            self.blip = None;
            self.blip_pos = None;
        }

        let input = HudInput {
            in_cutscene: ctx.in_cutscene,
            local_pos: ctx.local_pos,
            party: ctx.party,
            remotes: ctx.remotes,
            activity: ctx.activity,
            now_ms: ctx.now,
        };
        let live_budget = compute_frame_rect_budget(rt::hud_rect_slots_used());
        self.engine.build_with_budget(
            &input,
            ctx.nameplates_enabled,
            ctx.menu,
            ctx.story_guidance,
            ctx.story_objective,
            live_budget,
            &mut self.plan,
            |world_pos| {
                // SAFETY: script thread; stack `f32` outputs live across the synchronous handler call.
                unsafe { project_world_to_screen(world_pos) }
            },
        );

        // 1. Synchronize pause-map radius & radar objective blip.
        // SAFETY: script thread.
        unsafe {
            self.sync_pausemap(self.plan.radar);
            self.sync_objective_blip(self.plan.radar, keeper_state, ctx.now);
            let fc = rt::engine_frame_count();
            let frame_id = if fc != 0 {
                Some(fc)
            } else {
                call(Native::GetFrameCount, Args::new()).map(|r| r[0] as u32).filter(|&t| t != 0)
            };
            self.draw_cached_for_frame(frame_id);
        }
    }

    /// Submits the cached 3D beacons and 2D screen quads at most once per live engine
    /// `DrawRectRt` double-buffer generation (recovering immediately if `FUN_1406ae930` cleared
    /// the write buffer after an early-frame hook or `FUN_140511a80` flipped `DAT_14a210d10`),
    /// and always truncates on whole-widget boundaries so letters are never sliced in half.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    pub unsafe fn draw_cached_for_frame(&mut self, frame_count: Option<u32>) {
        let buf_before = rt::hud_rect_buffer_state();
        if !self.submit_guard.should_submit(frame_count, buf_before) {
            return;
        }

        // 2. Render pulsing 3D world beacons (`DrawLightWithRange`).
        let mut lights_drawn = 0usize;
        for light in self.plan.lights() {
            // SAFETY: script thread; verified 7-cell `DrawLightWithRange` handler.
            unsafe {
                call(
                    Native::DrawLightWithRange,
                    Args::new()
                        .vector(light.pos)
                        .int(i32::from(light.r))
                        .int(i32::from(light.g))
                        .int(i32::from(light.b))
                        .float(light.range)
                        .float(light.intensity),
                );
            }
            lights_drawn += 1;
        }

        // 3. Render 2D screen quads (`SetScriptGfxDrawOrder(7)` + `DrawRectRt(-1, ...)`),
        // strictly on whole-widget boundaries inside the engine's 400-quad shared ring buffer.
        let mut rects_drawn = 0usize;
        if !self.plan.rects.is_empty() {
            let used = buf_before.map_or(0, |(_, u)| u);
            let avail = compute_frame_rect_budget(used);
            let limit = self.plan.complete_rect_count_within(avail);
            if limit > 0 {
                // SAFETY: script thread; verified 1-cell `SetScriptGfxDrawOrder` and 10-cell `DrawRectRt`.
                // `rt_slot = -1` targets the main screen (`0..=7` are offscreen render targets).
                unsafe {
                    call(Native::SetScriptGfxDrawOrder, Args::new().int(7));
                    for rect in &self.plan.rects[..limit] {
                        call(
                            Native::DrawRectRt,
                            Args::new()
                                .int(-1)
                                .float(rect.cx)
                                .float(rect.cy)
                                .float(rect.w)
                                .float(rect.h)
                                .float(0.0)
                                .int(i32::from(rect.color.r))
                                .int(i32::from(rect.color.g))
                                .int(i32::from(rect.color.b))
                                .int(i32::from(rect.color.a)),
                        );
                    }
                }
                rects_drawn = limit;
            }
        }
        let buf_after = rt::hud_rect_buffer_state();
        self.submit_guard.record_submit(frame_count, buf_after, rects_drawn, lights_drawn);
    }

    /// Immediately removes any active objective radar blip, clears pause-map
    /// radius coordinates, and resets HUD banner state.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    pub unsafe fn clear(&mut self) {
        if let Some(blip) = self.blip.take() {
            // SAFETY: script thread.
            unsafe {
                if blip_exists(blip) {
                    remove_blip(blip);
                }
            }
        }
        self.blip_pos = None;
        self.blip_moved_ms = None;

        if self.pausemap_active {
            // SAFETY: script thread; verified 0-cell `ClearPausemapCoords` handler.
            unsafe {
                call(Native::ClearPausemapCoords, Args::new());
            }
            self.pausemap_active = false;
        }
        self.pausemap_pos = [0.0; 3];
        self.pausemap_radius = 0.0;
        self.submit_guard.reset();
        self.engine.reset();
        self.plan.clear();
    }

    unsafe fn sync_pausemap(&mut self, radar: Option<RadarTarget>) {
        match radar {
            Some(target) => {
                let moved = !self.pausemap_active
                    || dist_xy(self.pausemap_pos, target.pos) > OBJECTIVE_MOVE_EPS_M
                    || (self.pausemap_radius - target.radius_m).abs() > 0.5;
                if moved {
                    // SAFETY: script thread; verified 4-cell `SetPausemapCoordsWithRadius` handler.
                    unsafe {
                        call(
                            Native::SetPausemapCoordsWithRadius,
                            Args::new().vector(target.pos).float(target.radius_m).flag(true),
                        );
                    }
                    self.pausemap_active = true;
                    self.pausemap_pos = target.pos;
                    self.pausemap_radius = target.radius_m;
                }
            }
            None => {
                if self.pausemap_active {
                    // SAFETY: script thread; verified 0-cell `ClearPausemapCoords` handler.
                    unsafe {
                        call(Native::ClearPausemapCoords, Args::new());
                    }
                    self.pausemap_active = false;
                    self.pausemap_pos = [0.0; 3];
                    self.pausemap_radius = 0.0;
                }
            }
        }
    }

    unsafe fn sync_objective_blip(
        &mut self,
        radar: Option<RadarTarget>,
        keeper_state: Option<OnKeeper>,
        now: f64,
    ) {
        let on_keeper = match keeper_state {
            None | Some(OnKeeper::Yes { .. }) => true,
            Some(OnKeeper::No) => false,
        };

        let Some(target) = radar else {
            if let Some(blip) = self.blip {
                // SAFETY: script thread.
                let exists = unsafe { blip_exists(blip) };
                if exists {
                    // SAFETY: script thread.
                    unsafe { remove_blip(blip) };
                    self.blip = None;
                    self.blip_pos = None;
                    self.blip_moved_ms = None;
                } else if on_keeper {
                    self.blip = None;
                    self.blip_pos = None;
                    self.blip_moved_ms = None;
                }
            }
            return;
        };

        if !on_keeper {
            return;
        }

        if let Some(blip) = self.blip {
            // SAFETY: script thread.
            if unsafe { blip_exists(blip) } {
                let needs_move = self
                    .blip_pos
                    .is_none_or(|prev| dist_xy(prev, target.pos) > OBJECTIVE_MOVE_EPS_M);
                let due = self.blip_moved_ms.is_none_or(|t| now - t >= BLIPS_EVERY_MS);
                if needs_move && due {
                    // SAFETY: script thread; verified 3-cell `SetBlipCoords` handler.
                    unsafe {
                        call(Native::SetBlipCoords, Args::new().int(blip).vector(target.pos));
                    }
                    self.blip_pos = Some(target.pos);
                    self.blip_moved_ms = Some(now);
                }
                return;
            }
            self.blip = None;
            self.blip_pos = None;
        }

        // SAFETY: script thread.
        if let Some(blip) = unsafe { self.create_objective_blip(target.pos, now) } {
            self.blip = Some(blip);
            self.blip_pos = Some(target.pos);
            self.blip_moved_ms = Some(now);
        }
    }

    unsafe fn create_objective_blip(&mut self, at: [f32; 3], now: f64) -> Option<i32> {
        if let Some(style) = self.blip_style {
            // SAFETY: script thread.
            return unsafe { make_scaled_blip(style, at) };
        }
        if self.style_tried_ms.is_some_and(|t| now >= t && now - t < STYLES_AGAIN_MS) {
            return None;
        }
        for (name, style) in OBJECTIVE_STYLES {
            // SAFETY: script thread.
            if let Some(blip) = unsafe { make_scaled_blip(style, at) } {
                log!("co-op objective radar blip active using style {name}");
                self.blip_style = Some(style);
                return Some(blip);
            }
        }
        self.style_tried_ms = Some(now);
        None
    }
}

unsafe fn project_world_to_screen(world_pos: [f32; 3]) -> Option<[f32; 2]> {
    if !world_pos.iter().all(|c| c.is_finite()) {
        return None;
    }
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    // SAFETY: script thread; verified 4-cell `GetScreenCoordFromWorldCoord` handler writing two `f32`s.
    let ok = unsafe {
        call(
            Native::GetScreenCoordFromWorldCoord,
            Args::new()
                .vector(world_pos)
                .cell(&raw mut sx as u64)
                .cell(&raw mut sy as u64),
        )
    }
    .is_some_and(|r| r[0] as u8 != 0);
    (ok && sx.is_finite() && sy.is_finite() && (0.0..=1.0).contains(&sx) && (0.0..=1.0).contains(&sy))
        .then_some([sx, sy])
}

unsafe fn blip_exists(blip: i32) -> bool {
    // SAFETY: script thread; verified 1-cell `DoesBlipExist` handler.
    blip != 0 && unsafe { call(Native::DoesBlipExist, Args::new().int(blip)) }.is_some_and(|r| r[0] & 1 != 0)
}

unsafe fn remove_blip(blip: i32) {
    if blip == 0 {
        return;
    }
    // Use an 8-byte cell matching `win/game.rs` so the 64-bit script VM pointer zero-write is stack-safe.
    let mut handle = blip as u32 as u64;
    // SAFETY: script thread; verified 1-cell `RemoveBlip` handler taking `*mut u64` cell.
    unsafe {
        call(Native::RemoveBlip, Args::new().cell(&raw mut handle as u64));
    }
}

unsafe fn make_scaled_blip(style: u32, at: [f32; 3]) -> Option<i32> {
    // SAFETY: script thread; verified `BlipAddForCoords` (3 cells) and `SetBlipScale` (2 cells).
    unsafe {
        let blip = call(Native::BlipAddForCoords, Args::new().cell(u64::from(style)).vector(at))?[0] as i32;
        if blip == 0 {
            return None;
        }
        if blip_exists(blip) {
            call(Native::SetBlipScale, Args::new().int(blip).float(OBJECTIVE_BLIP_SCALE));
            Some(blip)
        } else {
            remove_blip(blip);
            None
        }
    }
}

fn dist_xy(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}
