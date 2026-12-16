//! Phase 3 on the title's script thread, for the local player (the logic is
//! [`crate::combat`]'s and [`crate::party`]'s): impacts applied with the
//! title's own damage event, the shot counter and the explosions the player
//! causes (shown elsewhere with zero damage), revive & clean respawn, the
//! shared wanted level, and the paused, drift-free clock.

use coop_ipc::IpcEvent;
use coop_proto::{ReviveKind, pflag};

use super::game::{asks, coords, exists, heading, place, push_game_event};
use super::rt::call;
use crate::combat::{self, ExplosionWatch, ShotCounter, WeaponClass};
use crate::crash::{self, phase};
use crate::native::{Args, Entity, Native, entity_of, vector_of};
use crate::party::{
    self, ClockHold, DOWN_DUCK_MS, DOWNED_CONTROLS, DownedInput, HealthReserve, LocalDowned, LocalRevive, ReserveAction,
    RespawnFadeLatch, WantedAction, WantedSync,
};
use crate::walk::{Vec3, far};

/// Explosion types asked of the title when naming one found.
const EXPLOSION_TYPES_ASKED: i32 = 40;

/// What the party tick needs to know of the local game.
pub struct PartyCtx {
    pub me: Entity,
    /// Co-op revive is live (world settled, connected, the server's REVIVE feature);
    /// deliberately NOT gated on cutscenes: the title's death camera looks like one.
    pub enabled: bool,
    /// A loading screen: nothing is touched this tick.
    pub loading: bool,
    /// Screen is currently black-faded / fading out (hospital respawn transition guard).
    pub faded: bool,
    /// Local player's live world position, if readable.
    pub local_pos: Option<Vec3>,
    /// Remote teammates in the session.
    pub partners: usize,
    pub server: ReviveKind,
    pub in_vehicle: bool,
    /// Whether this client holds the Secondary role (respawns beside Primary after a team wipe).
    pub is_secondary: bool,
    /// Primary's live `(pos, heading, is_alive)` from the remote slot table, if present.
    pub primary_spot: Option<(Vec3, f32, bool)>,
    pub now: f64,
}

/// Summary of local revive/respawn transitions observed during [`Fight::party_tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartyTickOutcome {
    /// Whether Downed entry, revive get-up, resurrection, or team-wipe rejoin moved/mutated `me` this tick.
    pub revive_transition: bool,
    /// Whether `NetworkResurrectLocalPlayer` swapped the local player ped handle this tick.
    pub ped_replaced: bool,
    /// Whether a Secondary post-wipe rejoin window is currently active.
    pub wipe_rejoin_active: bool,
}

#[derive(Default)]
pub struct Fight {
    clock: ClockHold,
    revive: LocalRevive,
    reserve: HealthReserve,
    downed: LocalDowned,
    /// The ped made invincible here (Downed or the post-revive shield).
    shielded_ped: Option<Entity>,
    /// The ped whose move-rate override was zeroed while Downed on foot.
    move_rate_locked_ped: Option<Entity>,
    /// Bridges hospital black-fade gap where the engine clears `IsEntityDead` before teleporting.
    respawn_fade: RespawnFadeLatch,
    party_ped: Option<Entity>,
    /// Deadline (ms) for Secondary to teleport beside Primary's live respawn spot after a team wipe.
    wipe_rejoin_until_ms: f64,
    wanted: WantedSync,
    shots: ShotCounter,
    explosion_shots: u8,
    watch: ExplosionWatch,
    classes: Vec<(u32, WeaponClass)>,
    taken: u32,
    damage_taken: u32,
    said_clock: bool,
    ai_melee_zeroed: bool,
}

/// `IS_EXPLOSION_IN_SPHERE(type or -1, at, radius)`: four cells.
unsafe fn explosion_near(exp_type: i32, at: Vec3, radius: f32) -> bool {
    // SAFETY: as the caller's.
    unsafe { call(Native::IsExplosionInSphere, Args::new().int(exp_type).vector(at).float(radius)) }.is_some_and(|r| r[0] as u8 != 0)
}

impl Fight {
    /// What `weapon` is (asked of the title once per weapon).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn class_of(&mut self, weapon: u32) -> WeaponClass {
        if combat::is_unarmed(weapon) {
            return WeaponClass::Unarmed;
        }
        if let Some(c) = self.classes.iter().find(|c| c.0 == weapon) {
            return c.1;
        }
        // SAFETY: as this function's; each takes the 32-bit hash in one cell.
        let class = unsafe {
            let ask = |n| call(n, Args::new().cell(u64::from(weapon))).is_some_and(|r| r[0] as u8 != 0);
            let group = |w: u32| call(Native::GetWeaponTypeGroup, Args::new().cell(u64::from(w))).map_or(0, |r| r[0] as u32);
            let unarmed_group = {
                let g = group(combat::DEFAULT_UNARMED);
                if g != 0 { g } else { group(combat::UNARMED) }
            };
            combat::weapon_class(weapon, ask(Native::IsWeaponMeleeWeapon), ask(Native::IsWeaponThrowable), ask(Native::IsWeaponAGun), group(weapon), unarmed_group)
        };
        if self.classes.len() >= 128 {
            self.classes.remove(0);
        }
        self.classes.push((weapon, class));
        class
    }

    /// An impact on the local player, from `source` (the attacker's clone):
    /// the title's own damage path, so its hit reaction plays.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn apply_impact(&mut self, me: Entity, ev: &IpcEvent, source: Option<Entity>, revive_active: bool, now: f64) {
        crash::push(now as u32, phase::COMBAT_APPLY, u64::from(ev.u32_a), u64::from(ev.role));
        // SAFETY (whole body): as this function's.
        unsafe {
            if !exists(me) || asks(Native::IsEntityDead, me) || self.revive.shield_active(now) || self.downed.is_down() {
                return;
            }
            let damage = ev.u32_a.min(u32::from(coop_proto::MAX_IMPACT_DAMAGE)) as u16;
            if damage == 0 {
                return;
            }
            let source = source.filter(|s| exists(*s));
            if revive_active {
                let raw = call(Native::GetEntityHealth, Args::new().entity(me)).map_or(0, |r| r[0] as i32);
                let max = call(Native::GetPedMaxHealth, Args::new().entity(me))
                    .map(|r| r[0] as i32)
                    .filter(|m| *m > 0)
                    .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(me)).map(|r| r[0] as i32))
                    .unwrap_or(200);
                // Safe non-lethal floor: confirmed cushion floor when active, else 1-hit sliver
                // (`10 HP` = 5% of the `0..200` HUD bar, visually nearly empty instead of half-full).
                let safe_floor = self.reserve.floor(me).unwrap_or_else(|| party::uncushioned_downed_floor(max));
                let headroom = raw.saturating_sub(safe_floor);
                if i32::from(damage) >= headroom {
                    // Intercept lethal / headshot impact before ApplyDamageToPed so the title
                    // never triggers its hospital respawn or spawns duplicate protagonists.
                    call(Native::SetEntityInvincible, Args::new().entity(me).flag(true));
                    self.shielded_ped = Some(me);
                    call(Native::SetEntityHealth, Args::new().entity(me).int(safe_floor).entity([0, 0]).flag(false).int(0));
                    call(Native::ClearPedTasks, Args::new().entity(me).flag(false));
                    call(Native::TaskDuck, Args::new().entity(me).int(DOWN_DUCK_MS));
                    let step = self.downed.enter_caught_death(now);
                    if let Some(why) = step.why {
                        log!("revive: {why} (intercepted {} dmg at raw {raw})", damage);
                    }
                    self.taken += 1;
                    self.damage_taken += ev.u32_a;
                    return;
                }
                // Strip lethal headshot bone multiplier while revive is live so a single
                // high-bone bullet cannot bypass the non-lethal floor.
                let bone = if i32::from(damage) * 2 >= headroom { -1 } else { ev.bone() };
                call(Native::ApplyDamageToPed, combat::apply_damage_args(me, damage, bone, source, ev.u32_b));
            } else {
                call(Native::ApplyDamageToPed, combat::apply_damage_args(me, damage, ev.bone(), source, ev.u32_b));
            }
        }
        self.taken += 1;
        self.damage_taken += ev.u32_a;
        if self.taken <= 5 || self.taken.is_multiple_of(50) {
            log!("combat: player #{} hit us for {} ({} hits, {} damage taken so far)", ev.role, ev.u32_a, self.taken, self.damage_taken);
        }
    }

    /// The local shot counter (every tick: a shot is true only around its
    /// frame) and the explosions the local player causes, sent once each.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn local_shots(&mut self, me: Entity, weapon: u32, aim: Option<Vec3>, pos: Option<Vec3>, send: bool, now: f64) -> u8 {
        // SAFETY (whole body): as this function's.
        unsafe {
            let shots = self.shots.observe(asks(Native::IsPedShooting, me));
            if !send {
                return shots;
            }
            if shots != self.explosion_shots {
                self.explosion_shots = shots;
                let class = self.class_of(weapon);
                self.watch.arm(class, now);
            }
            let Some(pos) = pos else { return shots };
            if self.watch.watching(now) {
                let center = aim.filter(|a| far(*a, pos) <= combat::EXPLOSION_PROBE_M).unwrap_or(pos);
                if let Some(at) = combat::locate_explosion(|c, r| explosion_near(-1, c, r), center, combat::EXPLOSION_PROBE_M, combat::LOCATE_LEVELS)
                    && self.watch.found(at, now)
                {
                    let exp_type = (0..=EXPLOSION_TYPES_ASKED).find(|t| explosion_near(*t, at, 3.0)).unwrap_or(0);
                    push_game_event(IpcEvent::explosion(0, exp_type, at));
                    log!("combat: an explosion the local player caused (type {exp_type}) at {at:.1?}: shown to the others with zero damage");
                }
            }
            shots
        }
    }

    /// Shows another player's explosion with audible fireball VFX while keeping
    /// close-range damage strictly controlled via `Impact`.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn show_explosion(&mut self, ev: &IpcEvent, local_pos: Option<Vec3>, now: f64) {
        let mut at = ev.f32_a;
        let dist = local_pos.map(|m| far(m, at));
        if !at.iter().all(|c| c.is_finite()) || dist.is_some_and(|d| d > combat::SHOWN_WITHIN_M) {
            return;
        }
        // SAFETY: script thread; probe ground height so fireball never clips below road.
        unsafe {
            if let Some(gz) = super::vehicles::probe_ground_z([at[0], at[1], at[2] + 2.0])
                && (gz - at[2]).abs() < 6.0
            {
                at[2] = gz + 0.35;
            }
            let scale = combat::shown_explosion_scale(dist);
            let exp_type = if ev.exp_type() < 0 { 0 } else { ev.exp_type() };
            // ADD_EXPLOSION (vector [2], type [1], scale [1], audible [1], invisible [1], cam_shake [1]): 7 cells.
            call(
                Native::AddExplosion,
                Args::new()
                    .vector(at)
                    .int(exp_type)
                    .float(scale)
                    .flag(true)
                    .flag(false)
                    .float(combat::SHOWN_CAM_SHAKE),
            );
        }
        self.watch.shown(at, now);
    }

    /// Zeroes AI melee damage while co-op combat is active so stand-in `TASK_MELEE`
    /// punches play their full visible swing without doubling relayed `Impact` damage.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn sync_ai_melee_damage(&mut self, combat_on: bool) {
        if combat_on == self.ai_melee_zeroed {
            return;
        }
        self.ai_melee_zeroed = combat_on;
        // SAFETY: script thread; verified 1-cell / 0-cell handlers in build 1.0.2.1.
        unsafe {
            if combat_on {
                call(Native::SetAiMeleeWeaponDamageModifier, Args::new().float(0.0));
            } else {
                call(Native::ResetAiMeleeWeaponDamageModifier, Args::new());
            }
        }
    }

    /// Whether the party tick holds anything on a ped (cushion, invincibility, Downed).
    pub fn holds_party(&self) -> bool {
        self.reserve.applied().is_some() || self.shielded_ped.is_some() || self.downed.is_down()
    }

    /// Whether the local player lies in co-op Downed (published as DEAD, health 0).
    pub fn is_downed(&self) -> bool {
        self.downed.is_down()
    }

    /// Whether post-death hospital black-fade hold is keeping `pflag::DEAD` stable until
    /// hospital arrival or fade-in completes.
    pub fn respawn_fade_holding(&self) -> bool {
        self.respawn_fade.is_holding()
    }

    /// The visible `(health, most)` of `me` (the hidden cushion taken off).
    pub fn visible_health(&self, me: Entity, raw: i32, max: i32) -> (i32, i32) {
        self.reserve.visible(me, raw, max)
    }

    /// Disables the Downed controls for this frame (called every tick and every render frame).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn hold_downed_controls(&self) {
        if !self.downed.is_down() {
            return;
        }
        for action in DOWNED_CONTROLS {
            // SAFETY: as this function's; (pad group, control hash, bool): three cells.
            unsafe { call(Native::DisableControlAction, Args::new().int(0).cell(u64::from(action)).flag(true)) };
        }
    }

    /// Co-op Downed & revive: the hidden health cushion, Downed at its floor
    /// (never the title's death or hospital while a teammate can help), the
    /// fast catch of a title death that still got through, getting up in
    /// place on the server's word, and the post-revive shield.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn party_tick(&mut self, c: &PartyCtx) -> PartyTickOutcome {
        if c.loading {
            self.respawn_fade.step(false, true, c.local_pos, c.now);
            return PartyTickOutcome {
                revive_transition: false,
                ped_replaced: false,
                wipe_rejoin_active: c.enabled && c.is_secondary && c.now < self.wipe_rejoin_until_ms,
            };
        }
        crash::push(c.now as u32, phase::REVIVE, c.server as u64, u64::from(self.downed.is_down()));
        let mut revive_transition = false;
        let mut ped_replaced = false;
        // SAFETY (whole body): as this function's; every command with the cells its handler reads.
        unsafe {
            let me = c.me;
            if self.party_ped != Some(me) {
                // A character switch (or a resurrect that made a new player ped): nothing
                // carried over from the old ped, which is let go completely.
                if let Some(old) = self.party_ped.take()
                    && self.shielded_ped == Some(old)
                {
                    if exists(old) {
                        call(Native::SetEntityInvincible, Args::new().entity(old).flag(false));
                    }
                    self.shielded_ped = None;
                }
                if let Some(old_mr) = self.move_rate_locked_ped.take()
                    && exists(old_mr)
                {
                    call(Native::SetPedMoveRateOverride, Args::new().entity(old_mr).float(1.0));
                }
                if self.downed.is_down() {
                    log!("revive: the player ped changed while Downed; the new ped starts up");
                }
                self.downed.reset();
                self.party_ped = Some(me);
            }
            let read = |e: Entity| {
                let raw = call(Native::GetEntityHealth, Args::new().entity(e)).map_or(0, |r| r[0] as i32);
                let max = call(Native::GetPedMaxHealth, Args::new().entity(e))
                    .map(|r| r[0] as i32)
                    .filter(|m| *m > 0)
                    .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(e)).map(|r| r[0] as i32))
                    .unwrap_or(0);
                (raw, max)
            };
            let set_health = |e: Entity, h: i32| {
                call(Native::SetEntityHealth, Args::new().entity(e).int(h).entity([0, 0]).flag(false).int(0));
            };
            let dead = asks(Native::IsEntityDead, me) || asks(Native::IsPedDeadOrDying, me);
            let live_pos = c.local_pos.or_else(|| coords(me));
            self.respawn_fade.step(dead, c.faded || c.loading, live_pos, c.now);
            let (raw, max) = read(me);
            let catch_death = c.enabled && c.partners > 0;

            // 1. Probe / maintain the hidden health cushion FIRST so `reserve.floor(me)` is
            // evaluated only after confirmation (and immediately restored if the title caps
            // raw ped health at 200, preventing any false Downed trigger on living players).
            let was_confirmed = self.reserve.is_confirmed();
            match self.reserve.step(catch_death, me, raw, max, dead) {
                Some(ReserveAction::Apply { ped, base }) => {
                    call(Native::SetPedMaxHealth, Args::new().entity(ped).int(base + party::HEALTH_RESERVE));
                    set_health(ped, party::reserve_applied_health(raw, base));
                }
                Some(ReserveAction::Release { ped, base }) => {
                    if exists(ped) {
                        let (old_raw, _) = read(ped);
                        call(Native::SetPedMaxHealth, Args::new().entity(ped).int(base));
                        if old_raw > 0 && !asks(Native::IsEntityDead, ped) {
                            let next_h = if was_confirmed {
                                party::reserve_released_health(old_raw, base)
                            } else {
                                old_raw.clamp(1, base.max(1))
                            };
                            set_health(ped, next_h);
                        }
                    }
                    if was_confirmed {
                        log!("revive: co-op health cushion off (most health {base} restored)");
                    }
                }
                None => {
                    if !was_confirmed
                        && let Some((_, base)) = self.reserve.applied()
                    {
                        log!("revive: co-op health cushion confirmed (+{} hidden HP over {base})", party::HEALTH_RESERVE);
                    }
                }
            }

            // 2. Downed: entered at a confirmed cushion floor, at the uncushioned 1-hit bar
            // floor (`10 HP`) once cushion rejection is confirmed, or directly on an in-place
            // lethal-hit catch; left only by the server's word (teammate revive or team wipe).
            let (raw, max) = read(me);
            let confirmed_floor = self.reserve.floor(me);
            let uncushioned_floor = (max > 0 && self.reserve.is_rejected()).then(|| party::uncushioned_downed_floor(max));
            let effective_floor = confirmed_floor.or(uncushioned_floor);
            let step = self.downed.step(&DownedInput {
                enabled: c.enabled,
                partners: c.partners,
                floor: effective_floor,
                raw,
                dead,
                server: c.server,
                now: c.now,
            });
            if let Some(why) = step.why {
                log!("revive: {why}");
            }
            if step.go_down {
                revive_transition = true;
            }
            if step.go_down && !c.in_vehicle {
                call(Native::ClearPedTasks, Args::new().entity(me).flag(false));
            }
            // Invincible on the very tick Downed begins: a second burst in the same
            // frame can never carry the ped through the floor into the title's death.
            if (step.go_down || self.downed.is_down()) && self.shielded_ped != Some(me) {
                call(Native::SetEntityInvincible, Args::new().entity(me).flag(true));
                self.shielded_ped = Some(me);
            }
            if step.hold {
                let hold_floor = effective_floor.unwrap_or_else(|| party::uncushioned_downed_floor(max.max(100)));
                if raw != hold_floor {
                    set_health(me, hold_floor);
                }
            }
            if step.duck && !c.in_vehicle {
                call(Native::TaskDuck, Args::new().entity(me).int(DOWN_DUCK_MS));
            }
            let teleport_beside_primary = |ped: Entity, p_pos: Vec3, p_head: f32| {
                let mut dest = party::respawn_beside_primary(p_pos, p_head);
                call(Native::RequestCollisionAtCoord, Args::new().vector(dest));
                if let Some(gz) = super::vehicles::probe_ground_z([dest[0], dest[1], dest[2] + 2.0])
                    && (gz - dest[2]).abs() < 6.0
                {
                    dest[2] = gz + party::RESURRECT_Z_OFFSET_M;
                }
                place(ped, dest, p_head.rem_euclid(std::f32::consts::TAU));
                dest
            };
            if let Some(up) = step.get_up {
                revive_transition = true;
                self.respawn_fade.reset();
                call(Native::ClearPedTasks, Args::new().entity(me).flag(false));
                call(Native::AnimpostfxStopAll, Args::new());
                let (cushioned, base) = match self.reserve.applied() {
                    Some((p, base)) if p == me => (true, base),
                    _ => (false, max.max(100)),
                };
                set_health(me, party::raw_for_visible_pct(base, up.health_pct, cushioned));
                if up.revived || up.team_wipe {
                    self.revive.arm_shield(c.now);
                }
                if up.team_wipe && c.is_secondary {
                    self.wipe_rejoin_until_ms = c.now + party::TEAM_WIPE_REJOIN_WINDOW_MS;
                    if let Some((p_pos, p_head, p_alive)) = c.primary_spot
                        && p_alive
                    {
                        let dest = teleport_beside_primary(me, p_pos, p_head);
                        log!("revive: team wipe — Secondary respawned beside Primary at {dest:.1?}");
                    }
                }
            }
            self.hold_downed_controls();

            // 3. A title death (a huge explosion, a fall, or any lethal hit when the engine
            // caps ped health at 200): caught within CATCH_DEATH_MS straight into in-place
            // Downed while a teammate can help, else the server's word as before.
            let here = coords(me).map(|p| (p, heading(me).unwrap_or(0.0)));
            let mut target = me;
            let back = if c.enabled { self.revive.step_with(c.server, dead, here, catch_death, c.now) } else { None };
            if let Some(back) = back {
                revive_transition = true;
                call(Native::AnimpostfxStopAll, Args::new());
                // First the same ped, in place: keeps the exact player ped (its character,
                // outfit and weapons). The title's local-player resurrect can bring back its
                // default protagonist for a frame or two before the role switch restores ours.
                let heading_rad = back.heading.rem_euclid(std::f32::consts::TAU);
                let cushioned_base = self.reserve.applied().filter(|(p, _)| *p == me).map(|(_, b)| b).filter(|b| *b > 0);
                let base = cushioned_base.unwrap_or_else(|| {
                    let (_, m) = read(me);
                    if m > party::HEALTH_RESERVE { m - party::HEALTH_RESERVE } else { m.max(100) }
                });
                call(Native::ResurrectPed, Args::new().entity(me));
                call(Native::ReviveInjuredPed, Args::new().entity(me));
                set_health(
                    me,
                    if cushioned_base.is_some() { base + party::HEALTH_RESERVE } else { base },
                );
                call(Native::ClearPedTasksImmediately, Args::new().entity(me).flag(false).flag(true));
                place(me, back.at, heading_rad);
                let in_place = !asks(Native::IsEntityDead, me) && !asks(Native::IsPedDeadOrDying, me);
                if in_place {
                    log!("revive: the same player ped resurrected in place (no character swap)");
                } else {
                    // Last resort: the title's local-player resurrect.
                    // NETWORK_RESURRECT_LOCAL_PLAYER (vector, heading radians, int, unused, vector, bool): eight cells.
                    call(
                        Native::NetworkResurrectLocalPlayer,
                        Args::new().vector(back.at).float(heading_rad).int(0).int(0).vector([0.0; 3]).flag(false),
                    );
                    if let Some(cur) = call(Native::PlayerPedId, Args::new()).and_then(entity_of) {
                        if cur != me {
                            ped_replaced = true;
                        }
                        target = cur;
                    }
                    call(Native::ResurrectPed, Args::new().entity(target));
                    call(Native::ReviveInjuredPed, Args::new().entity(target));
                    call(Native::ClearPedTasksImmediately, Args::new().entity(target).flag(false).flag(true));
                    log!("revive: in-place resurrect did not take; the title's local-player resurrect used");
                }
                if back.downed {
                    // Enter co-op Downed directly in place (works both with a confirmed cushion
                    // and when the engine caps raw ped health at 200!).
                    self.party_ped = Some(target);
                    if cushioned_base.is_some() {
                        call(Native::SetPedMaxHealth, Args::new().entity(target).int(base + party::HEALTH_RESERVE));
                        set_health(target, party::DOWNED_HEALTH_FLOOR);
                        self.reserve.adopt(target, base);
                    } else {
                        call(Native::SetPedMaxHealth, Args::new().entity(target).int(base));
                        set_health(target, party::uncushioned_downed_floor(base));
                    }
                    let caught = self.downed.enter_caught_death(c.now);
                    if let Some(why) = caught.why {
                        log!("revive: {why}");
                    }
                    call(Native::SetEntityInvincible, Args::new().entity(target).flag(true));
                    self.shielded_ped = Some(target);
                    if caught.duck && !c.in_vehicle {
                        call(Native::TaskDuck, Args::new().entity(target).int(DOWN_DUCK_MS));
                    }
                    self.hold_downed_controls();
                } else {
                    let (_, m) = read(target);
                    if m > 0 {
                        set_health(target, m);
                    }
                    self.shielded_ped = self.shielded_ped.filter(|p| *p != target);
                    if c.server == ReviveKind::Dead && c.is_secondary {
                        self.wipe_rejoin_until_ms = c.now + party::TEAM_WIPE_REJOIN_WINDOW_MS;
                    }
                }
                let alive = !asks(Native::IsEntityDead, target);
                log!(
                    "revive: {} at {:.1?} (alive now: {alive}{})",
                    back.why,
                    back.at,
                    if back.downed { ", Downed" } else { ", shield 2.5 s" }
                );
            }
            if c.enabled
                && c.is_secondary
                && c.now < self.wipe_rejoin_until_ms
                && !self.downed.is_down()
                && !dead
                && let Some((p_pos, p_head, p_alive)) = c.primary_spot
                && p_alive
            {
                let cur_far = coords(target).is_some_and(|here| far(here, p_pos) > 5.0);
                if cur_far {
                    revive_transition = true;
                    let dest = teleport_beside_primary(target, p_pos, p_head);
                    log!("revive: team wipe follow-up — Secondary placed beside Primary at {dest:.1?}");
                    self.wipe_rejoin_until_ms = 0.0;
                }
            }
            if !c.enabled {
                self.revive.disable();
                self.wipe_rejoin_until_ms = 0.0;
            }

            // 4. Invincible while Downed or shielded, and never a moment longer.
            // Also damp slow involuntary horizontal creep while Downed on foot without
            // interfering with real physics (explosion knockback, ragdoll, gravity/falling).
            let want_downed_zero_move = c.enabled && self.downed.is_down() && !c.in_vehicle && exists(target);
            if want_downed_zero_move {
                if let Some(prev) = self.move_rate_locked_ped
                    && prev != target
                    && exists(prev)
                {
                    call(Native::SetPedMoveRateOverride, Args::new().entity(prev).float(1.0));
                }
                call(Native::SetPedMoveRateOverride, Args::new().entity(target).float(0.0));
                self.move_rate_locked_ped = Some(target);
                let cur_vel = call(Native::GetEntityVelocity, Args::new().entity(target).int(0))
                    .map(vector_of)
                    .filter(|v| v.iter().all(|x| x.is_finite()));
                if let Some(vel) = cur_vel {
                    let ragdoll = asks(Native::IsPedRagdoll, target);
                    let falling = asks(Native::IsPedFalling, target);
                    if party::should_damp_downed_drift(true, c.in_vehicle, ragdoll, falling, vel[0].hypot(vel[1])) {
                        call(Native::SetEntityVelocity, Args::new().entity(target).vector([0.0, 0.0, vel[2]]));
                    }
                }
            } else if let Some(prev) = self.move_rate_locked_ped.take()
                && exists(prev)
            {
                call(Native::SetPedMoveRateOverride, Args::new().entity(prev).float(1.0));
            }
            let shield_edge = self.revive.poll_shield(c.now);
            let want_inv = c.enabled && (self.downed.is_down() || self.revive.shield_active(c.now));
            if want_inv {
                if self.shielded_ped != Some(target) && exists(target) {
                    call(Native::SetEntityInvincible, Args::new().entity(target).flag(true));
                    self.shielded_ped = Some(target);
                }
            } else if let Some(p) = self.shielded_ped.take() {
                if exists(p) {
                    call(Native::SetEntityInvincible, Args::new().entity(p).flag(false));
                }
                if shield_edge == Some(false) {
                    log!("revive: post-revive shield expired; normal vulnerability restored");
                }
            }
            PartyTickOutcome {
                revive_transition,
                ped_replaced,
                wipe_rejoin_active: c.enabled && c.is_secondary && c.now < self.wipe_rejoin_until_ms,
            }
        }
    }

    /// Lets go of everything the party tick holds on the ped (session stop, panic recovery).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn party_release(&mut self) {
        // SAFETY (whole body): as this function's.
        unsafe {
            if let Some(p) = self.shielded_ped.take()
                && exists(p)
            {
                call(Native::SetEntityInvincible, Args::new().entity(p).flag(false));
            }
            if let Some(p) = self.move_rate_locked_ped.take()
                && exists(p)
            {
                call(Native::SetPedMoveRateOverride, Args::new().entity(p).float(1.0));
            }
            if let Some((ped, base)) = self.reserve.applied() {
                if exists(ped) {
                    let raw = call(Native::GetEntityHealth, Args::new().entity(ped)).map_or(0, |r| r[0] as i32);
                    call(Native::SetPedMaxHealth, Args::new().entity(ped).int(base));
                    if raw > 0 {
                        let h = party::reserve_released_health(raw, base);
                        call(Native::SetEntityHealth, Args::new().entity(ped).int(h).entity([0, 0]).flag(false).int(0));
                    }
                }
                self.reserve.forget();
            }
            self.downed.reset();
            self.revive.disable();
            self.respawn_fade.reset();
            self.party_ped = None;
            self.wipe_rejoin_until_ms = 0.0;
        }
    }

    /// The shared wanted level: applied once per party epoch. The local
    /// level and the epoch applied, for the snapshot.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn wanted_tick(&mut self, me: Entity, party: u8, epoch: u16, enabled: bool, now: f64) -> (u8, u16) {
        // SAFETY (whole body): as this function's.
        unsafe {
            let mut local = call(Native::GetPlayerWantedLevel, Args::new().entity(me))
                .map_or(0, |r| (r[0] as i32).clamp(0, i32::from(coop_proto::MAX_WANTED)) as u8);
            if !enabled {
                self.wanted.reset();
                return (local, 0);
            }
            crash::push(now as u32, phase::WANTED, u64::from(party), u64::from(epoch));
            match self.wanted.step_at(party, epoch, local, now) {
                None => {
                    if self.wanted.in_clear_grace(now) && local > 0 {
                        call(Native::ClearPlayerWantedLevel, Args::new().entity(me));
                        local = 0;
                    }
                }
                Some(WantedAction::Raise(level)) => {
                    call(Native::RaisePlayerWantedLevel, Args::new().entity(me).int(i32::from(level)));
                    local = level;
                    log!("wanted: raised to the party's level {level} (epoch {epoch})");
                }
                Some(WantedAction::Clear) => {
                    call(Native::ClearPlayerWantedLevel, Args::new().entity(me));
                    local = 0;
                    log!("wanted: the party is clear (epoch {epoch})");
                }
                Some(WantedAction::Lower(level)) => {
                    call(Native::ClearPlayerWantedLevel, Args::new().entity(me));
                    call(Native::RaisePlayerWantedLevel, Args::new().entity(me).int(i32::from(level)));
                    local = level;
                    log!("wanted: lowered with the party to {level} (epoch {epoch})");
                }
            }
            (local, self.wanted.applied_epoch())
        }
    }

    /// The drift-free clock: paused and set to the server's once a second
    /// while held; running again when released.
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn clock_tick(&mut self, server: Option<(u8, u8, u8)>, now: f64) {
        let a = self.clock.step(server, now);
        if a.pause.is_none() && a.set.is_none() {
            return;
        }
        crash::push(now as u32, phase::CLOCK_HOLD, u64::from(a.pause.is_some()), 0);
        // SAFETY (whole body): as this function's.
        unsafe {
            if let Some(p) = a.pause {
                call(Native::PauseClock, Args::new().flag(p).int(0));
                if p != self.said_clock {
                    self.said_clock = p;
                    log!("clock: {}", if p { "paused and held to coop-server's (drift-free)" } else { "running again (local)" });
                }
            }
            if let Some((h, m, s)) = a.set {
                call(Native::SetClockTime, Args::new().int(i32::from(h)).int(i32::from(m)).int(i32::from(s)).flag(false));
            }
        }
    }

    /// Restores full health to `me` (respecting any active co-op health cushion) and
    /// clears local wanted stars immediately (used by Co-op Trainer `Heal & Clear Wanted`).
    ///
    /// # Safety
    /// On the script thread; `me` exists.
    pub unsafe fn heal_and_clear_wanted(&mut self, me: Entity) {
        // SAFETY: script thread; verified handlers in build 1.0.2.1.
        unsafe {
            if !exists(me) || asks(Native::IsEntityDead, me) {
                return;
            }
            let target_health = match self.reserve.applied() {
                Some((p, base)) if p == me => base + party::HEALTH_RESERVE,
                _ => call(Native::GetPedMaxHealth, Args::new().entity(me))
                    .map(|r| r[0] as i32)
                    .filter(|m| *m > 0)
                    .or_else(|| call(Native::GetEntityMaxHealth, Args::new().entity(me)).map(|r| r[0] as i32))
                    .unwrap_or(200)
                    .max(200),
            };
            call(Native::SetEntityHealth, Args::new().entity(me).int(target_health).entity([0, 0]).flag(false).int(0));
            call(Native::ClearPlayerWantedLevel, Args::new().entity(me));
            log!("sandbox: healed local player (health {target_health}) and cleared wanted level");
        }
    }

    /// Whether the local player lies ragdolled (for the state's RAGDOLL flag).
    ///
    /// # Safety
    /// On the script thread.
    pub unsafe fn ragdoll_flag(me: Entity) -> u16 {
        // SAFETY: as this function's.
        if unsafe { asks(Native::IsPedRagdoll, me) } { pflag::RAGDOLL } else { 0 }
    }
}
