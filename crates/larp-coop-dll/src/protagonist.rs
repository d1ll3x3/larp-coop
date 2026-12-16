//! The two protagonists: never two of the same one on screen.
//!
//! The title keeps the protagonist the player is not playing in the world as
//! a companion NPC (`GET_SECONDARY_PLAYER_PED`). When a remote player plays
//! that protagonist, their stand-in and the NPC would be the same person
//! twice. [`SecondaryDedup`] parks the NPC for as long as that lasts: its
//! place is saved once, it is frozen and put under the map (z = [`PARK_Z`],
//! as the game itself parks a protagonist out of play), and it is put back
//! (unfrozen, at its saved place, or beside the player if that is now far
//! away) the moment the reason ends: the stand-in leaves, stand-ins are
//! turned off, the bridge goes, the game makes another NPC the secondary,
//! or the player switches to the parked character. If the game moves the
//! parked NPC back into play itself (a mission, a cutscene), it is let go
//! and left alone, longer each time ([`RECLAIM_BACKOFF_MS`]: 20 s, 60 s,
//! 180 s): the game always wins.
//!
//! Only an NPC the player could actually see is parked ([`eligible_to_park`]):
//! within [`DEDUP_NEAR_M`] of the player, on the map, not in the game's own
//! holding area. The first live run (2026-12-06) showed why: the title keeps
//! the protagonist out of play at `[4000, 4000, 2500]` / `[4000, 4000, 20]`,
//! km away from the player; parking it there made the game's script put it
//! back 250 ms later, every 20 s for the whole session.
//!
//! The two protagonists are called *primary* (role 1) and *secondary* (role
//! 2) here and known by their model keys in build 1.0.2.1 ([`MODEL_PRIMARY`],
//! [`MODEL_SECONDARY`], read live in that run).
//!
//! Nothing here switches the player's character: that is the game's own
//! (its character wheel); a switch shows up as a new local model and the
//! stand-ins and the parking follow it ([`RoleWatch`] logs both models).

use crate::native::Entity;
use crate::walk::{Vec3, far, secondary_in_play};

/// Where a parked NPC is put: safely high above the map (never below water or
/// the engine's out-of-world void kill plane, which kills peds at negative Z).
/// Above [`PLAY_MAX_Z`] so `is_playable_pos` / `eligible_to_park` still distinguish
/// a parked protagonist from one in live play.
pub const PARK_Z: f32 = 1_800.0;
/// A saved place farther than this from the player is not used on restore:
/// the NPC is put beside the player instead.
pub const RESTORE_NEAR_M: f32 = 300.0;
/// How far beside the player a restored NPC is put (m).
pub const RESTORE_BESIDE_M: f32 = 2.5;
/// After the game reclaims a parked NPC, no parking for this long (ms):
/// the first time, the second, and from the third on.
pub const RECLAIM_BACKOFF_MS: [f64; 3] = [20_000.0, 60_000.0, 180_000.0];
/// Grace window (ms) before restoring a parked secondary NPC on a non-urgent
/// `!want` blip (e.g. brief stand-in reload or free-roam camera transition),
/// preventing `+277 m / -277 m` restore/re-park tug-of-war.
pub const DEDUP_RELEASE_GRACE_MS: f64 = 3_000.0;
/// Only an NPC within this distance of the player is parked (m).
pub const DEDUP_NEAR_M: f32 = 250.0;
/// Above this height an NPC is not where a player could be (m).
pub const PLAY_MAX_Z: f32 = 1500.0;
pub const PLAY_MIN_Z: f32 = -100.0;
/// Where the game itself holds a protagonist out of play (x, y), and how
/// near to it counts as "there" (m).
pub const HOLDING_AREA: [f32; 2] = [4000.0, 4000.0];
pub const HOLDING_AREA_M: f32 = 100.0;

/// The model keys of the two protagonists in build 1.0.2.1 (seen live:
/// the local player as the primary, `GET_SECONDARY_PLAYER_PED` as the secondary).
pub const MODEL_PRIMARY: u64 = 0xfbf1_dae4_1545_b75d;
pub const MODEL_SECONDARY: u64 = 0x6b13_b6b4_3f95_9856;
/// Non-playable placeholder ped seen while the title is still on its loading
/// screen / menu; requesting it via `RequestModel` triggers an engine assert.
pub const MODEL_PLACEHOLDER: u64 = 0xb7b4_fc80_6678_d5d2;

/// Verified build `1.0.2.1` non-protagonist human civilian NPC models used as safe
/// remote-only defaults for 3rd/4th extra (`ROLE_ANY`) co-op players (excludes both story
/// protagonists, police models, [`MODEL_PLACEHOLDER`], and models lacking ECS slot `0x25`).
/// Index 2 (`player_id = 3`) matches RC2's `0x1ac3_3233_2a7e_7c3f` for live wire compatibility.
pub const VERIFIED_EXTRA_NPC_MODELS: [u64; 3] = [
    0x8a7a_70e9_6c6f_56a8,
    0xe6cb_a91c_740f_aa34,
    0x1ac3_3233_2a7e_7c3f,
];

/// Confirmation window (ms) requiring `(server_connected, local_id != 0, assigned_role == ROLE_ANY)`
/// to hold stably before treating the local client as a 3rd/4th extra player (guards against
/// 1-tick IPC torn reads between `server_connected` and `assigned_role` on `Welcome`).
pub const EXTRA_ROLE_CONFIRM_MS: f64 = 150.0;

/// Whether a model key is a real, spawnable character model (not zero and not
/// the loading-screen placeholder).
pub fn is_playable_model(model: u64) -> bool {
    model != 0 && model != MODEL_PLACEHOLDER
}

/// Whether a model key is a playable non-protagonist NPC model (excludes zero,
/// [`MODEL_PLACEHOLDER`], [`MODEL_PRIMARY`], and [`MODEL_SECONDARY`]).
pub fn is_non_protagonist_playable_model(model: u64) -> bool {
    is_playable_model(model) && known_role_for_model(model).is_none()
}

/// Deterministically picks a verified, safe, non-protagonist human NPC model for an
/// extra (`ROLE_ANY`) co-op player (`player_id`, retrying with `attempt = 0, 1, ...`
/// if an earlier candidate failed spawn/outfit validation).
///
/// Checks [`VERIFIED_EXTRA_NPC_MODELS`] first, then falls back to `catalog` (runtime
/// discovered non-protagonist peds). Returns `None` if nothing passes `is_valid`
/// (fail closed — never auto-assigns a story protagonist).
pub fn pick_verified_extra_npc(
    player_id: u8,
    attempt: usize,
    mut is_valid: impl FnMut(u64) -> bool,
    catalog: &[u64],
) -> Option<u64> {
    let curated_len = VERIFIED_EXTRA_NPC_MODELS.len();
    let base = usize::from(player_id.saturating_sub(1));
    for step in 0..curated_len {
        let cand = VERIFIED_EXTRA_NPC_MODELS[(base + attempt + step) % curated_len];
        if is_non_protagonist_playable_model(cand) && is_valid(cand) {
            return Some(cand);
        }
    }
    if !catalog.is_empty() {
        let cat_base = base.wrapping_add(attempt);
        for step in 0..catalog.len() {
            let cand = catalog[(cat_base + step) % catalog.len()];
            if is_non_protagonist_playable_model(cand) && is_valid(cand) {
                return Some(cand);
            }
        }
    }
    None
}

/// Pure deterministic fallback model for rendering a remote extra (`ROLE_ANY`) peer
/// before their own NPC model arrives (never returns a story protagonist).
pub fn fallback_extra_npc_for_peer(player_id: u8) -> u64 {
    let idx = usize::from(player_id.saturating_sub(1)) % VERIFIED_EXTRA_NPC_MODELS.len();
    VERIFIED_EXTRA_NPC_MODELS[idx]
}

/// Model key published in `LocalSnapshot` for remote stand-ins, plus whether to clear
/// protagonist MetaPed outfit layers/hash before publishing.
///
/// Connected 3rd/4th extra (`ROLE_ANY`) players stay natively on their real local story
/// protagonist (zero local `CHANGE_PLAYER_PED`, preserving Phone, Melee/Punches, and Wallet)
/// while publishing a deterministic verified street civilian NPC model so all remote peers
/// (including live RC2 clients) render them cleanly via `walk.rs` without protagonist duplication.
pub fn remote_published_model(is_extra_role: bool, local_id: u8, local_model: u64) -> (u64, bool) {
    if is_extra_role && local_id != 0 {
        (fallback_extra_npc_for_peer(local_id), true)
    } else {
        (local_model, false)
    }
}

/// Stability latch distinguishing an offline/connecting `ROLE_ANY` state from an
/// authoritative 3rd/4th extra-player `ROLE_ANY` assignment from the server.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExtraRoleGate {
    seen_since: Option<f64>,
}

impl ExtraRoleGate {
    pub fn reset(&mut self) {
        self.seen_since = None;
    }

    pub fn is_extra_active(&mut self, server_connected: bool, local_id: u8, assigned_role: u8, now_ms: f64) -> bool {
        if !server_connected || local_id == 0 || assigned_role != ROLE_ANY {
            self.seen_since = None;
            return false;
        }
        let since = *self.seen_since.get_or_insert(now_ms);
        now_ms - since >= EXTRA_ROLE_CONFIRM_MS
    }
}

/// Reason a character appearance swap was rejected under co-op role-identity rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapDenial {
    /// Connected extra (`ROLE_ANY`) player cannot switch into a reserved story protagonist.
    ProtagonistReservedForExtra,
    /// `Primary` / `Secondary` player has not explicitly enabled experimental full-NPC avatar mode.
    ExperimentalOptInRequired,
    /// Local non-protagonist NPC `CHANGE_PLAYER_PED` is disabled fail-closed because script-spawned
    /// NPCs lack ECS slot `0x25` (`+0x56fac50` crash), melee input bindings, and Phone support.
    UnsafeLocalNpcSwapDisabled,
    /// Model key is zero or the non-playable loading placeholder.
    UnplayableModel,
}

impl SwapDenial {
    pub fn toast(self) -> &'static str {
        match self {
            SwapDenial::ProtagonistReservedForExtra => "EXTRA ROLE: NPC ONLY",
            SwapDenial::ExperimentalOptInRequired => "EXP NPC: OPT IN FIRST",
            SwapDenial::UnsafeLocalNpcSwapDisabled => "NPC SWAP DISABLED (SAFE)",
            SwapDenial::UnplayableModel => "INVALID CHARACTER MODEL",
        }
    }
}

/// Allowed outcome of [`check_character_swap_policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapDecision {
    /// Standard story protagonist switch (`MODEL_PRIMARY` / `MODEL_SECONDARY` on non-extra slots).
    AllowNormal,
    /// Legacy experimental variant (never emitted while unsafe local NPC `CHANGE_PLAYER_PED` is disabled).
    AllowExperimentalNpc,
}

/// Enforces co-op identity and crash-safety boundaries without mutating role assignment, saves, or cash:
/// - Connected extra (`ROLE_ANY`) players stay natively on their local protagonist (no local
///   `CHANGE_PLAYER_PED`) and appear remotely as a verified civilian NPC via [`remote_published_model`].
/// - `Primary` / `Secondary` (and offline) players may only target real story protagonists; all local
///   non-protagonist NPC `CHANGE_PLAYER_PED` swaps are rejected fail-closed (`+0x56fac50` safety).
pub fn check_character_swap_policy(
    is_extra_role: bool,
    _experimental_npc_opt_in: bool,
    target_model: u64,
) -> Result<SwapDecision, SwapDenial> {
    if !is_playable_model(target_model) {
        return Err(SwapDenial::UnplayableModel);
    }
    if is_extra_role {
        if known_role_for_model(target_model).is_some() {
            return Err(SwapDenial::ProtagonistReservedForExtra);
        }
        return Err(SwapDenial::UnsafeLocalNpcSwapDisabled);
    }
    if known_role_for_model(target_model).is_some() {
        return Ok(SwapDecision::AllowNormal);
    }
    Err(SwapDenial::UnsafeLocalNpcSwapDisabled)
}

/// Whether `pos` lies inside the live playable world (finite, not the origin,
/// not the engine's off-map holding area, and at a playable elevation above
/// [`PLAY_MIN_Z`] and below [`PLAY_MAX_Z`]).
pub fn is_playable_pos(pos: Vec3) -> bool {
    if !pos.iter().all(|c| c.is_finite()) {
        return false;
    }
    let at_origin = pos[0] == 0.0 && pos[1] == 0.0 && pos[2] == 0.0;
    let in_holding = (pos[0] - HOLDING_AREA[0]).hypot(pos[1] - HOLDING_AREA[1]) < HOLDING_AREA_M;
    !at_origin && !in_holding && (PLAY_MIN_Z..=PLAY_MAX_Z).contains(&pos[2])
}

/// Whether the local player appears to be in the live playable world (and not
/// on the loading screen / title menu or parked in the off-map holding area).
pub fn local_in_world(model: u64, pos: Vec3, collision_loaded: bool) -> bool {
    if !is_playable_model(model) || !is_playable_pos(pos) {
        return false;
    }
    collision_loaded || known_role_for_model(model).is_some()
}

/// The known model of a role (0 for `Any` or an unknown byte).
pub fn known_model_for_role(role: u8) -> u64 {
    match role {
        ROLE_PRIMARY => MODEL_PRIMARY,
        ROLE_SECONDARY => MODEL_SECONDARY,
        _ => 0,
    }
}

/// The role a model is known to be.
pub fn known_role_for_model(model: u64) -> Option<u8> {
    match model {
        MODEL_PRIMARY => Some(ROLE_PRIMARY),
        MODEL_SECONDARY => Some(ROLE_SECONDARY),
        _ => None,
    }
}

pub fn role_name(role: u8) -> &'static str {
    match role {
        ROLE_PRIMARY => "primary",
        ROLE_SECONDARY => "secondary",
        ROLE_ANY => "any",
        _ => "?",
    }
}

/// `primary protagonist (0x...)`, `secondary protagonist (0x...)` or `unknown character 0x...`, for the log.
pub fn character_name(model: u64) -> String {
    match known_role_for_model(model) {
        Some(r) => format!("{} protagonist ({model:#x})", role_name(r)),
        None => format!("unknown character {model:#x}"),
    }
}

/// The player was assigned one protagonist but plays the other (by model).
pub fn role_mismatch(local_role: u8, local_model: u64) -> bool {
    local_role != ROLE_ANY && known_role_for_model(local_model).is_some_and(|r| r != local_role)
}

/// Whether an NPC at `at` may be parked with the player at `me`: the player
/// is known, the NPC is within [`DEDUP_NEAR_M`], at a playable height, and
/// not in the game's own holding area.
pub fn eligible_to_park(at: Vec3, me: Option<Vec3>) -> bool {
    let Some(me) = me else { return false };
    let in_holding = (at[0] - HOLDING_AREA[0]).hypot(at[1] - HOLDING_AREA[1]) < HOLDING_AREA_M;
    at.iter().all(|c| c.is_finite())
        && secondary_in_play(at[2])
        && (PLAY_MIN_Z..=PLAY_MAX_Z).contains(&at[2])
        && !in_holding
        && far(at, me) <= DEDUP_NEAR_M
}

/// What [`SecondaryDedup`] needs of the title.
pub trait PedWorld {
    /// `GET_SECONDARY_PLAYER_PED()`.
    fn secondary(&mut self) -> Option<Entity>;
    fn exists(&mut self, id: Entity) -> bool;
    fn dead(&mut self, id: Entity) -> bool;
    fn coords(&mut self, id: Entity) -> Option<Vec3>;
    fn freeze(&mut self, id: Entity, frozen: bool);
    fn place(&mut self, id: Entity, at: Vec3);
    /// Applies/clears visibility, invincibility, and non-temporary event lock
    /// while parked so the parked protagonist can never die or interfere.
    fn set_parked_protection(&mut self, _id: Entity, _parked: bool) {}
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Parked {
    pub id: Entity,
    pub saved: Vec3,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DedupEvent {
    Nothing,
    Parked { id: Entity, saved: Vec3 },
    Restored { id: Entity, to: Vec3 },
    /// The parked NPC no longer exists (the game removed it).
    Vanished { id: Entity },
    /// The game moved it back into play: let go, not parked again for a while.
    Reclaimed { id: Entity },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SecondaryDedup {
    parked: Option<Parked>,
    cooldown_until: f64,
    /// How many times in a row the game took the NPC back (backoff step).
    reclaims: usize,
    /// When a non-urgent `!want` condition started (for [`DEDUP_RELEASE_GRACE_MS`]).
    unwanted_since: Option<f64>,
}

/// Where a parked NPC goes back to (never restoring beside an off-map/parked `me` position).
pub fn restore_to(saved: Vec3, me: Option<Vec3>) -> Vec3 {
    match me {
        Some(p) if is_playable_pos(p) && far(saved, p) > RESTORE_NEAR_M => [p[0] + RESTORE_BESIDE_M, p[1], p[2]],
        _ => saved,
    }
}

impl SecondaryDedup {
    pub fn parked(&self) -> Option<Parked> {
        self.parked
    }

    pub fn is_parked(&self) -> bool {
        self.parked.is_some()
    }

    /// The pause after the game's latest reclaim (0 if none).
    pub fn backoff_ms(&self) -> f64 {
        match self.reclaims {
            0 => 0.0,
            n => RECLAIM_BACKOFF_MS[(n - 1).min(RECLAIM_BACKOFF_MS.len() - 1)],
        }
    }

    fn restore(&mut self, w: &mut impl PedWorld, me_pos: Option<Vec3>) -> DedupEvent {
        self.unwanted_since = None;
        let Some(p) = self.parked.take() else { return DedupEvent::Nothing };
        if !w.exists(p.id) {
            return DedupEvent::Vanished { id: p.id };
        }
        let to = restore_to(p.saved, me_pos);
        w.place(p.id, to);
        w.freeze(p.id, false);
        w.set_parked_protection(p.id, false);
        DedupEvent::Restored { id: p.id, to }
    }

    /// The player now controls `id` (a character switch): if it is the parked
    /// NPC it is let go and its saved playable position is returned so the
    /// caller can place it back above ground if the game switched into it while
    /// it was still at [`PARK_Z`].
    pub fn take_parked_if(&mut self, id: Entity) -> Option<Vec3> {
        if let Some(p) = self.parked
            && p.id == id
        {
            self.parked = None;
            self.unwanted_since = None;
            return Some(p.saved);
        }
        None
    }

    /// The player now controls `id` (a character switch): if it is the parked
    /// NPC it is let go at once where it stands (never moved, never re-parked
    /// while it is the player); the caller unfreezes it. Whether it was parked.
    pub fn forget_if_parked(&mut self, id: Entity) -> bool {
        self.take_parked_if(id).is_some()
    }

    /// Puts everything back now (the DLL's session ends).
    pub fn release(&mut self, w: &mut impl PedWorld, me_pos: Option<Vec3>) -> DedupEvent {
        self.restore(w, me_pos)
    }

    /// One step with immediate restore when `!want`.
    pub fn step(&mut self, w: &mut impl PedWorld, want: bool, me: Entity, me_pos: Option<Vec3>, owned: Option<Entity>, now: f64) -> DedupEvent {
        self.step_with_grace(w, want, true, me, me_pos, owned, now)
    }

    /// One step. `want`: a remote player plays the other protagonist now
    /// (and dedup is on); `urgent_release`: when `!want`, restore immediately
    /// (disconnect, dedup disabled, or active story mission) instead of waiting
    /// [`DEDUP_RELEASE_GRACE_MS`] for transient stand-in or camera blips;
    /// `me`: the local player; `owned`: a ped the local role switch already
    /// parked ([`LocalRoleSwitch::parked_orig`]), never touched here.
    #[allow(clippy::too_many_arguments)]
    pub fn step_with_grace(
        &mut self,
        w: &mut impl PedWorld,
        want: bool,
        urgent_release: bool,
        me: Entity,
        me_pos: Option<Vec3>,
        owned: Option<Entity>,
        now: f64,
    ) -> DedupEvent {
        if let Some(p) = self.parked {
            if owned == Some(p.id) {
                // The role switch took this ped over: it is its to park and put back.
                self.parked = None;
                self.unwanted_since = None;
                return DedupEvent::Nothing;
            }
            if !w.exists(p.id) {
                self.parked = None;
                self.unwanted_since = None;
                return DedupEvent::Vanished { id: p.id };
            }
            // The player switched into the parked character or the game has
            // another secondary now: put it back immediately.
            if p.id == me || w.secondary().is_some_and(|s| s != p.id) {
                return self.restore(w, me_pos);
            }
            // The game moved it back into play itself: it wins immediately,
            // even while a non-urgent release grace timer is running.
            if w.coords(p.id).is_some_and(|c| (c[2] - PARK_Z).abs() > 50.0) {
                self.parked = None;
                self.unwanted_since = None;
                w.freeze(p.id, false);
                w.set_parked_protection(p.id, false);
                self.reclaims += 1;
                self.cooldown_until = now + self.backoff_ms();
                return DedupEvent::Reclaimed { id: p.id };
            }
            if !want {
                if urgent_release {
                    return self.restore(w, me_pos);
                }
                let since = *self.unwanted_since.get_or_insert(now);
                if now - since >= DEDUP_RELEASE_GRACE_MS {
                    return self.restore(w, me_pos);
                }
                return DedupEvent::Nothing;
            }
            self.unwanted_since = None;
            return DedupEvent::Nothing;
        }
        if !want {
            if urgent_release {
                // The reason is truly gone (disconnect, dedup off, mission):
                // reset reclaim backoff so next session starts fresh.
                self.reclaims = 0;
                self.cooldown_until = 0.0;
                self.unwanted_since = None;
            } else {
                let since = *self.unwanted_since.get_or_insert(now);
                if now - since >= DEDUP_RELEASE_GRACE_MS {
                    self.reclaims = 0;
                    self.cooldown_until = 0.0;
                }
            }
            return DedupEvent::Nothing;
        }
        self.unwanted_since = None;
        if now < self.cooldown_until {
            return DedupEvent::Nothing;
        }
        let Some(other) = w.secondary().filter(|o| *o != me && *o != [0, 0] && Some(*o) != owned) else {
            return DedupEvent::Nothing;
        };
        if !w.exists(other) || w.dead(other) {
            return DedupEvent::Nothing;
        }
        // Far away, off the map or in the game's own holding area: nobody
        // sees two of them, and the game owns that place. Never touched.
        let Some(saved) = w.coords(other).filter(|c| eligible_to_park(*c, me_pos)) else {
            return DedupEvent::Nothing;
        };
        w.set_parked_protection(other, true);
        w.freeze(other, true);
        w.place(other, [saved[0], saved[1], PARK_Z]);
        self.parked = Some(Parked { id: other, saved });
        DedupEvent::Parked { id: other, saved }
    }
}

/// `Protagonist` bytes of the IPC.
pub const ROLE_ANY: u8 = 0;
pub const ROLE_PRIMARY: u8 = 1;
pub const ROLE_SECONDARY: u8 = 2;

pub fn complement(role: u8) -> u8 {
    match role {
        ROLE_PRIMARY => ROLE_SECONDARY,
        ROLE_SECONDARY => ROLE_PRIMARY,
        other => other,
    }
}

/// One remote player's stand-in, as dedup sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StandIn {
    pub role: u8,
    pub model: u64,
    /// The stand-in is in the world now.
    pub here: bool,
}

/// Whether the other protagonist's NPC must be parked: dedup is on and either
/// the local player (e.g. after switching character) or a stand-in in the world
/// plays the NPC's protagonist.
pub fn should_dedup(enabled: bool, local_role: u8, local_model: u64, stand_ins: &[StandIn], secondary_model: Option<u64>) -> bool {
    if !enabled {
        return false;
    }
    if let Some(m) = secondary_model.filter(|m| *m != 0) {
        if local_model == m {
            return true;
        }
        let npc_role = known_role_for_model(m);
        return stand_ins.iter().any(|s| s.here && (s.model == m || npc_role.is_some_and(|r| s.role == r)));
    }
    stand_ins.iter().any(|s| s.here && local_role != ROLE_ANY && s.role == complement(local_role) && s.role != ROLE_ANY)
}

/// How long to wait for the assigned protagonist model to stream in before
/// retrying (ms).
pub const SWITCH_MODEL_WAIT_MS: f64 = 15_000.0;
pub const SWITCH_RETRY_MS: f64 = 10_000.0;
/// How long to wait for the title's story protagonist manager to stream the real
/// secondary protagonist ped before falling back to a script-spawned ped (ms).
pub const STORY_PROTAGONIST_WAIT_MS: f64 = 3_500.0;
/// Settle window after the real story protagonist ped appears so its MetaPed layers
/// and weapon wheel inventory finish binding before `CHANGE_PLAYER_PED` (ms).
pub const STORY_PROTAGONIST_SETTLE_MS: f64 = 350.0;
/// After the borrowed character died, the switch back comes this long (ms)
/// after the player is no longer busy (alive, the screen faded in, no
/// cutscene nor switch under way): not the 10 s of a failure.
pub const SWITCH_RESPAWN_MS: f64 = 500.0;
pub const SWITCH_YIELD_MS: f64 = 30_000.0;

/// What [`LocalRoleSwitch`] needs of the title.
pub trait SwitchWorld {
    fn can_switch(&self) -> bool;
    fn model_number(&mut self, model: u64) -> Option<u32>;
    fn request_model(&mut self, model: u64) -> bool;
    fn model_loaded(&mut self, model: u64) -> bool;
    fn release_model(&mut self, model: u64, asked: bool);
    fn spawn_ped(&mut self, number: u32, pos: Vec3, heading: f32, outfit: u32) -> Option<(usize, Entity)>;
    fn change_player_ped(&mut self, new_ped: Entity) -> bool;
    fn player_ped(&mut self) -> Option<Entity>;
    fn exists(&mut self, id: Entity) -> bool;
    fn dead(&mut self, id: Entity) -> bool;
    fn coords(&mut self, id: Entity) -> Option<Vec3>;
    fn park_original(&mut self, id: Entity, at: Vec3);
    fn unpark_original(&mut self, id: Entity, at: Vec3);
    fn destroy_ped(&mut self, ped: usize, id: Entity);
    /// Asks the title's protagonist manager to stream and spawn the real story protagonist
    /// ped for `target_model` (preserving full weapon wheel, 200 HP, and player aiming clipsets).
    fn request_story_protagonist(&mut self, _target_model: u64) -> bool {
        false
    }
    /// Returns the real story protagonist ped entity once spawned and matching `target_model`.
    fn story_protagonist_ped(&mut self, _target_model: u64) -> Option<Entity> {
        None
    }
    /// Places an existing story protagonist ped beside `(pos, heading)` with MLO room refresh.
    fn place_protagonist(&mut self, _id: Entity, _pos: Vec3, _heading: f32) {}
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum SwitchState {
    #[default]
    Idle,
    Loading {
        target_role: u8,
        target_model: u64,
        number: u32,
        asked: bool,
        since: f64,
    },
    Active {
        target_role: u8,
        target_model: u64,
        orig_id: Entity,
        orig_saved: Vec3,
        borrowed_ped: usize,
        borrowed_id: Entity,
        asked: bool,
    },
    Cooldown {
        until: f64,
    },
    /// The borrowed character died: switched again [`SWITCH_RESPAWN_MS`]
    /// after the player stopped being busy (`calm_since`).
    Respawn {
        calm_since: Option<f64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SwitchEvent {
    Nothing,
    Loading { role: u8, model: u64 },
    Switched { role: u8, model: u64, orig_id: Entity, borrowed_id: Entity },
    Restored { reason: &'static str, orig_id: Entity },
    Failed { reason: &'static str },
}

/// What keeps the automatic character switch waiting this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchBusy {
    pub in_vehicle: bool,
    /// Dead or dying (also the game's own death and respawn).
    pub dead: bool,
    pub ragdoll: bool,
    /// Down, waiting for a revive.
    pub down: bool,
    /// Held beside the host, or held for the host's cutscene.
    pub held: bool,
    /// The screen faded out or fading out (a death, a respawn, a load).
    pub faded: bool,
    /// The player's own cutscene or scripted camera.
    pub in_cutscene: bool,
    /// The title's own character switch (and its camera) is under way.
    pub player_switching: bool,
    /// The world not settled yet (just loaded, just respawned).
    pub unsettled: bool,
    /// Climbing, vaulting, jumping or falling (a fence, a ledge): never a
    /// character switch in the middle of it.
    pub moving: bool,
}

/// Whether the switch waits: any of [`SwitchBusy`].
pub fn switch_busy(b: &SwitchBusy) -> bool {
    b.in_vehicle || b.dead || b.ragdoll || b.down || b.held || b.faded || b.in_cutscene || b.player_switching || b.unsettled || b.moving
}

/// Grace window (ms) before restoring the original story protagonist when a switched
/// secondary protagonist dies while co-op revive is active (`Fight::party_tick` catches
/// the lethal hit in place at 80 ms, preventing 500 ms `0x6b13 <-> 0xfbf1` alive/downed flapping).
pub const BORROWED_DEATH_GRACE_MS: f64 = 1_500.0;

/// Automatically switches the local player ped to match their assigned co-op
/// role (e.g. secondary protagonist when joining as `secondary` from a primary
/// save) via `CHANGE_PLAYER_PED`, preserving the original story protagonist
/// parked and restoring it automatically on death, disconnect, or game takeover.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LocalRoleSwitch {
    state: SwitchState,
    story_requested: bool,
    story_ready_since: Option<f64>,
    pending_orig: Option<(Entity, Vec3)>,
    custom_model: Option<u64>,
    /// Assigned verified non-protagonist NPC model for connected 3rd/4th extra (`ROLE_ANY`)
    /// players; persists across death/respawn so extra players never duplicate protagonists.
    extra_npc_model: Option<u64>,
    /// Timestamp (ms) when `borrowed_id` first became dead while co-op revive is active.
    borrowed_dead_since: Option<f64>,
}

impl LocalRoleSwitch {
    fn clear_story_pending(&mut self) {
        self.story_requested = false;
        self.story_ready_since = None;
        self.pending_orig = None;
        self.borrowed_dead_since = None;
    }

    pub fn state(&self) -> SwitchState {
        self.state
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.state, SwitchState::Loading { .. })
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, SwitchState::Active { .. })
    }

    /// Local non-protagonist `CHANGE_PLAYER_PED` is disabled for connected 3rd/4th extra
    /// (`ROLE_ANY`) players: they stay natively on their real local protagonist and publish
    /// a remote-only civilian NPC model via [`remote_published_model`].
    /// Always clears any pending extra target; returns `true` only when clearing (`None`).
    pub fn set_extra_npc_model(&mut self, model: Option<u64>) -> bool {
        self.extra_npc_model = None;
        model.is_none()
    }

    pub fn extra_npc_model(&self) -> Option<u64> {
        self.extra_npc_model
    }

    pub fn has_extra_npc(&self) -> bool {
        self.extra_npc_model.is_some()
    }

    /// Requests switching the local player ped to a verified real story protagonist model
    /// (`Some(MODEL_PRIMARY | MODEL_SECONDARY)`) or restoring the original protagonist (`None`).
    /// Rejects zero, [`MODEL_PLACEHOLDER`], and all non-protagonist NPCs fail-closed to prevent
    /// `+0x56fac50` null-deref crashes and broken native Phone/Melee.
    pub fn set_custom_model(&mut self, model: Option<u64>) -> bool {
        match model {
            Some(m) => {
                if known_role_for_model(m).is_none() {
                    return false;
                }
                self.custom_model = Some(m);
                if matches!(self.state, SwitchState::Cooldown { .. }) {
                    self.state = SwitchState::Idle;
                }
                true
            }
            None => {
                self.custom_model = None;
                true
            }
        }
    }

    pub fn clear_custom_model(&mut self) {
        self.custom_model = None;
    }

    pub fn custom_model(&self) -> Option<u64> {
        self.custom_model
    }

    pub fn has_custom_model(&self) -> bool {
        self.custom_model.is_some()
    }

    /// Extra (`ROLE_ANY`) players use remote-only NPC rendering (`walk.rs`) and never perform
    /// local non-protagonist `CHANGE_PLAYER_PED`.
    fn extra_target(&self, _local_role: u8) -> Option<u64> {
        None
    }

    /// Whether a switch is loading or should start (enabled, and either a custom
    /// character was requested, a connected extra `ROLE_ANY` player needs their safe
    /// NPC, or the player plays another protagonist than the one assigned).
    pub fn wants_to_switch(&self, enabled: bool, local_role: u8, local_model: u64) -> bool {
        match self.state {
            SwitchState::Loading { .. } => true,
            SwitchState::Active { target_model, .. } => {
                if let Some(extra_m) = self.extra_target(local_role) {
                    extra_m != target_model
                } else {
                    self.custom_model.is_some_and(|m| m != target_model)
                }
            }
            SwitchState::Idle | SwitchState::Cooldown { .. } | SwitchState::Respawn { .. } => {
                enabled
                    && (self.extra_target(local_role).is_some_and(|m| m != local_model)
                        || self.custom_model.is_some_and(|m| m != local_model)
                        || (role_mismatch(local_role, local_model) && known_model_for_role(local_role) != 0))
            }
        }
    }

    /// The original story ped this switch parked (while it is active).
    pub fn parked_orig(&self) -> Option<Entity> {
        match self.state {
            SwitchState::Active { orig_id, .. } => Some(orig_id),
            _ => None,
        }
    }

    /// Restores the original story protagonist immediately (e.g. session ended,
    /// left playable world, or mission started) and clears any custom selection.
    pub fn restore(&mut self, w: &mut impl SwitchWorld, current_pos: Option<Vec3>, reason: &'static str) -> SwitchEvent {
        self.restore_inner(w, current_pos, reason, true)
    }

    fn restore_inner(
        &mut self,
        w: &mut impl SwitchWorld,
        current_pos: Option<Vec3>,
        reason: &'static str,
        clear_custom: bool,
    ) -> SwitchEvent {
        self.clear_story_pending();
        if clear_custom {
            self.custom_model = None;
        }
        match self.state {
            SwitchState::Loading { target_model, asked, .. } => {
                w.release_model(target_model, asked);
                self.state = SwitchState::Idle;
                SwitchEvent::Nothing
            }
            SwitchState::Active { target_model, orig_id, orig_saved, borrowed_ped, borrowed_id, asked, .. } => {
                let restore_pos = current_pos
                    .or_else(|| w.coords(borrowed_id))
                    .filter(|c| is_playable_pos(*c))
                    .unwrap_or(orig_saved);
                if w.exists(orig_id) {
                    w.unpark_original(orig_id, restore_pos);
                    if w.player_ped() != Some(orig_id) {
                        let _ = w.change_player_ped(orig_id);
                    }
                }
                if borrowed_ped != 0 {
                    w.destroy_ped(borrowed_ped, borrowed_id);
                }
                w.release_model(target_model, asked);
                self.state = SwitchState::Idle;
                SwitchEvent::Restored { reason, orig_id }
            }
            SwitchState::Idle | SwitchState::Cooldown { .. } | SwitchState::Respawn { .. } => {
                self.state = SwitchState::Idle;
                SwitchEvent::Nothing
            }
        }
    }

    /// One step on the script thread (without co-op revive death grace).
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        w: &mut impl SwitchWorld,
        enabled: bool,
        local_role: u8,
        local_model: u64,
        me: Entity,
        pos: Vec3,
        heading: f32,
        busy: bool,
        fallback_outfit: u32,
        now: f64,
    ) -> SwitchEvent {
        self.step_with_revive(w, enabled, local_role, local_model, me, pos, heading, busy, fallback_outfit, false, now)
    }

    /// One step on the script thread; when `revive_active` is `true`, gives `Fight::party_tick`
    /// [`BORROWED_DEATH_GRACE_MS`] to catch a lethal hit in place on the switched protagonist
    /// before restoring `orig_id` (preventing `downed <-> alive` character-swap flapping).
    #[allow(clippy::too_many_arguments)]
    pub fn step_with_revive(
        &mut self,
        w: &mut impl SwitchWorld,
        enabled: bool,
        local_role: u8,
        local_model: u64,
        me: Entity,
        pos: Vec3,
        heading: f32,
        busy: bool,
        fallback_outfit: u32,
        revive_active: bool,
        now: f64,
    ) -> SwitchEvent {
        match self.state {
            SwitchState::Active { target_role, target_model, orig_id, orig_saved, borrowed_ped, borrowed_id, asked } => {
                if !enabled {
                    return self.restore(w, Some(pos), "session paused or ended");
                }
                let extra_desired = self.extra_target(local_role);
                let persist_extra = extra_desired.is_some();
                let is_custom = target_role == ROLE_ANY;
                if is_custom {
                    let desired = if persist_extra { extra_desired } else { self.custom_model };
                    match desired {
                        None => return self.restore(w, Some(pos), "restored protagonist"),
                        Some(next_m) if next_m != target_model => {
                            return self.restore_inner(w, Some(pos), "switching character", false);
                        }
                        Some(_) => {}
                    }
                } else if self.custom_model.is_some_and(|m| m != target_model) {
                    return self.restore_inner(w, Some(pos), "switching character", false);
                } else if self.custom_model.is_none() && local_role != target_role {
                    return self.restore(w, Some(pos), "assigned role changed");
                }
                if me != borrowed_id {
                    // The game or character wheel switched player control elsewhere:
                    // make sure the original story ped is unparked at a playable
                    // elevation (never leaving the player parked out of play)
                    // and yield cleanly.
                    self.borrowed_dead_since = None;
                    if !persist_extra {
                        self.custom_model = None;
                    }
                    if w.exists(orig_id) {
                        let at = if me == orig_id && is_playable_pos(pos) { pos } else { orig_saved };
                        w.unpark_original(orig_id, at);
                    }
                    if borrowed_ped != 0 {
                        w.destroy_ped(borrowed_ped, borrowed_id);
                    }
                    w.release_model(target_model, asked);
                    self.state = SwitchState::Cooldown { until: now + SWITCH_YIELD_MS };
                    return SwitchEvent::Restored { reason: "game took player control", orig_id };
                }
                if !w.exists(borrowed_id) {
                    let ev = self.restore_inner(w, Some(pos), "borrowed ped removed", !persist_extra);
                    self.state = if is_custom && !persist_extra {
                        SwitchState::Idle
                    } else {
                        SwitchState::Cooldown { until: now + SWITCH_RETRY_MS }
                    };
                    return ev;
                }
                if w.dead(borrowed_id) {
                    if revive_active {
                        let since = *self.borrowed_dead_since.get_or_insert(now);
                        if now - since < BORROWED_DEATH_GRACE_MS {
                            return SwitchEvent::Nothing;
                        }
                    }
                    let ev = self.restore_inner(w, Some(pos), "borrowed ped died", !persist_extra);
                    // Auto-role AND connected extra `ROLE_ANY` NPC return after hospital respawn
                    // settles; Primary/Secondary custom disguise yields cleanly to protagonist.
                    self.state = if is_custom && !persist_extra {
                        SwitchState::Idle
                    } else {
                        SwitchState::Respawn { calm_since: None }
                    };
                    return ev;
                }
                self.borrowed_dead_since = None;
                SwitchEvent::Nothing
            }
            SwitchState::Loading { target_role, target_model, number, asked, since } => {
                let extra_desired = self.extra_target(local_role);
                let persist_extra = extra_desired.is_some();
                let is_custom = target_role == ROLE_ANY;
                let still_wanted = if is_custom {
                    if persist_extra {
                        extra_desired == Some(target_model)
                    } else {
                        self.custom_model == Some(target_model)
                    }
                } else {
                    self.custom_model.is_none() && local_role == target_role
                };
                if !enabled || !still_wanted {
                    if !enabled {
                        self.custom_model = None;
                    }
                    self.clear_story_pending();
                    w.release_model(target_model, asked);
                    self.state = SwitchState::Idle;
                    return SwitchEvent::Nothing;
                }
                let already_target = if is_custom { local_model == target_model } else { !role_mismatch(local_role, local_model) };
                if already_target {
                    if self.story_requested
                        && let Some((orig_id, orig_saved)) = self.pending_orig.take()
                        && me != orig_id
                    {
                        if w.coords(me).is_none_or(|c| far(c, orig_saved) > 3.5) {
                            w.place_protagonist(me, orig_saved, heading);
                        }
                        if w.exists(orig_id) {
                            w.park_original(orig_id, [orig_saved[0], orig_saved[1], PARK_Z]);
                        }
                        self.clear_story_pending();
                        self.state = SwitchState::Active {
                            target_role,
                            target_model,
                            orig_id,
                            orig_saved,
                            borrowed_ped: 0,
                            borrowed_id: me,
                            asked,
                        };
                        return SwitchEvent::Switched {
                            role: target_role,
                            model: target_model,
                            orig_id,
                            borrowed_id: me,
                        };
                    }
                    if is_custom && !persist_extra {
                        self.custom_model = None;
                    }
                    self.clear_story_pending();
                    w.release_model(target_model, asked);
                    self.state = SwitchState::Idle;
                    return SwitchEvent::Nothing;
                }
                if now - since > SWITCH_MODEL_WAIT_MS {
                    if is_custom && (!persist_extra || self.custom_model == Some(target_model)) {
                        self.custom_model = None;
                    }
                    self.clear_story_pending();
                    w.release_model(target_model, asked);
                    self.state = if is_custom && !persist_extra {
                        SwitchState::Idle
                    } else {
                        SwitchState::Cooldown { until: now + SWITCH_RETRY_MS }
                    };
                    return SwitchEvent::Failed { reason: "model did not load in time" };
                }
                if busy {
                    return SwitchEvent::Nothing;
                }
                if self.story_requested {
                    if let Some(sec_id) = w
                        .story_protagonist_ped(target_model)
                        .filter(|&id| id != me && w.exists(id) && !w.dead(id))
                    {
                        let ready_at = *self.story_ready_since.get_or_insert(now);
                        if now - ready_at < STORY_PROTAGONIST_SETTLE_MS {
                            return SwitchEvent::Nothing;
                        }
                        w.place_protagonist(sec_id, pos, heading);
                        if w.change_player_ped(sec_id) && w.player_ped() == Some(sec_id) {
                            w.park_original(me, [pos[0], pos[1], PARK_Z]);
                            self.clear_story_pending();
                            self.state = SwitchState::Active {
                                target_role,
                                target_model,
                                orig_id: me,
                                orig_saved: pos,
                                borrowed_ped: 0,
                                borrowed_id: sec_id,
                                asked,
                            };
                            return SwitchEvent::Switched {
                                role: target_role,
                                model: target_model,
                                orig_id: me,
                                borrowed_id: sec_id,
                            };
                        }
                        // `CHANGE_PLAYER_PED` refused on story ped; fall back cleanly.
                        self.story_requested = false;
                        self.story_ready_since = None;
                    } else if now - since < STORY_PROTAGONIST_WAIT_MS {
                        return SwitchEvent::Nothing;
                    } else {
                        self.story_requested = false;
                        self.story_ready_since = None;
                    }
                }
                if !w.model_loaded(target_model) {
                    return SwitchEvent::Nothing;
                }
                let Some((ped, new_id)) = w.spawn_ped(number, pos, heading, fallback_outfit) else {
                    if is_custom && (!persist_extra || self.custom_model == Some(target_model)) {
                        self.custom_model = None;
                    }
                    self.clear_story_pending();
                    w.release_model(target_model, asked);
                    self.state = if is_custom && !persist_extra {
                        SwitchState::Idle
                    } else {
                        SwitchState::Cooldown { until: now + SWITCH_RETRY_MS }
                    };
                    return SwitchEvent::Failed { reason: "could not spawn role ped" };
                };
                self.clear_story_pending();
                if w.change_player_ped(new_id) && w.player_ped() == Some(new_id) {
                    w.park_original(me, [pos[0], pos[1], PARK_Z]);
                    self.state = SwitchState::Active {
                        target_role,
                        target_model,
                        orig_id: me,
                        orig_saved: pos,
                        borrowed_ped: ped,
                        borrowed_id: new_id,
                        asked,
                    };
                    SwitchEvent::Switched { role: target_role, model: target_model, orig_id: me, borrowed_id: new_id }
                } else {
                    if is_custom && (!persist_extra || self.custom_model == Some(target_model)) {
                        self.custom_model = None;
                    }
                    w.destroy_ped(ped, new_id);
                    w.release_model(target_model, asked);
                    self.state = if is_custom && !persist_extra {
                        SwitchState::Idle
                    } else {
                        SwitchState::Cooldown { until: now + SWITCH_YIELD_MS }
                    };
                    SwitchEvent::Failed { reason: "CHANGE_PLAYER_PED refused" }
                }
            }
            SwitchState::Cooldown { until } => {
                if !enabled || now >= until {
                    self.state = SwitchState::Idle;
                }
                SwitchEvent::Nothing
            }
            SwitchState::Respawn { calm_since } => {
                // Dead, faded out, in a cutscene or a switch, or the world not settled:
                // the calm starts over; SWITCH_RESPAWN_MS of it, then the switch.
                if busy || !enabled {
                    self.state = SwitchState::Respawn { calm_since: None };
                    return SwitchEvent::Nothing;
                }
                let calm = calm_since.unwrap_or(now);
                if now - calm < SWITCH_RESPAWN_MS {
                    self.state = SwitchState::Respawn { calm_since: Some(calm) };
                    return SwitchEvent::Nothing;
                }
                self.state = SwitchState::Idle;
                self.step(w, enabled, local_role, local_model, me, pos, heading, busy, fallback_outfit, now)
            }
            SwitchState::Idle => {
                if !enabled || busy || !w.can_switch() {
                    return SwitchEvent::Nothing;
                }
                let persist_extra = self.extra_target(local_role).is_some();
                let (target_role, target_model) = if let Some(extra_m) = self.extra_target(local_role) {
                    if local_model == extra_m {
                        return SwitchEvent::Nothing;
                    }
                    (ROLE_ANY, extra_m)
                } else if let Some(custom) = self.custom_model {
                    if local_model == custom {
                        self.custom_model = None;
                        return SwitchEvent::Nothing;
                    }
                    (ROLE_ANY, custom)
                } else {
                    if !role_mismatch(local_role, local_model) {
                        return SwitchEvent::Nothing;
                    }
                    let m = known_model_for_role(local_role);
                    if m == 0 {
                        return SwitchEvent::Nothing;
                    }
                    (local_role, m)
                };
                let is_custom = target_role == ROLE_ANY;
                if known_role_for_model(target_model).is_none() {
                    self.custom_model = None;
                    self.extra_npc_model = None;
                    return SwitchEvent::Failed { reason: "unsafe local NPC swap disabled" };
                }
                let Some(number) = w.model_number(target_model) else {
                    if is_custom && (!persist_extra || self.custom_model == Some(target_model)) {
                        self.custom_model = None;
                    }
                    self.state = if is_custom && !persist_extra {
                        SwitchState::Idle
                    } else {
                        SwitchState::Cooldown { until: now + SWITCH_YIELD_MS }
                    };
                    return SwitchEvent::Failed { reason: "role model not in this build" };
                };
                let is_story_target = known_role_for_model(target_model).is_some();
                let already_there = is_story_target
                    && w.story_protagonist_ped(target_model)
                        .is_some_and(|id| id != me && w.exists(id) && !w.dead(id));
                let story_ok = is_story_target && (already_there || w.request_story_protagonist(target_model));
                let asked = w.request_model(target_model);
                self.story_requested = story_ok;
                self.story_ready_since = already_there.then_some(now);
                self.pending_orig = Some((me, pos));
                self.state = SwitchState::Loading { target_role, target_model, number, asked, since: now };
                SwitchEvent::Loading { role: target_role, model: target_model }
            }
        }
    }
}

/// Whether something about the protagonists is off: a remote player plays
/// the same protagonist as this one (same role, or same character model),
/// or this player plays the other protagonist than the one assigned.
pub fn role_warning(local_role: u8, local_model: u64, remotes: &[(u8, u64)]) -> bool {
    role_mismatch(local_role, local_model)
        || remotes.iter().any(|(role, model)| (local_role != ROLE_ANY && *role == local_role) || (local_model != 0 && *model == local_model))
}

/// Session-aware role warning: flags protagonist duplication/mismatch for `Primary`/`Secondary`.
/// Connected extra (`ROLE_ANY`) players stay natively on their real local protagonist while
/// publishing a verified non-protagonist NPC model remotely, so they do not raise a false warning.
pub fn role_warning_in_session(server_connected: bool, local_role: u8, local_model: u64, remotes: &[(u8, u64)]) -> bool {
    if server_connected && local_role == ROLE_ANY {
        return false;
    }
    role_warning(local_role, local_model, remotes)
}

/// What reading a person's outfit found (`win/rt.rs::outfit_probe`), for
/// a one-line diagnosis in the log. The reading follows
/// the person-making recipe of build 1.0.2.1: the MetaPed component record of
/// the entity's number, its layer count at +0x154, the first layer of the
/// stack at +0x158, the layer's kind (low nibble at +0x3e8; 3 is "no named
/// outfit": clothes built from layers) and its outfit name hash at +0x3e0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutfitProbe {
    /// A named outfit (its hash).
    Named(u32),
    /// Clothes put together from layers, no outfit name (kind 3).
    Layered,
    /// A named-outfit layer whose name hash is 0.
    NamedZero,
    NoLayers,
    /// The MetaPed component lookup gave nothing (not a MetaPed person?).
    NoComp,
    /// The outfit lookup function was not found in this build.
    NoSite,
    /// A pointer on the way could not be read (which one).
    Unreadable(&'static str),
}

impl OutfitProbe {
    /// The outfit hash the protocol carries (0: none / not known).
    pub fn outfit(self) -> u32 {
        match self {
            OutfitProbe::Named(o) => o,
            _ => 0,
        }
    }

    pub fn describe(self) -> String {
        match self {
            OutfitProbe::Named(o) => format!("named {o:#x}"),
            OutfitProbe::Layered => "layered (kind=3, no outfit name; stand-ins get PickOutfit's choice)".into(),
            OutfitProbe::NamedZero => "named layer with hash 0".into(),
            OutfitProbe::NoLayers => "no layers".into(),
            OutfitProbe::NoComp => "no MetaPed component".into(),
            OutfitProbe::NoSite => "outfit lookup not in this build".into(),
            OutfitProbe::Unreadable(what) => format!("unreadable {what}"),
        }
    }
}

/// The outfit probe from what was read along the way (`None`: not readable).
pub fn classify_outfit(comp: Option<usize>, layers: Option<u32>, first_layer: Option<usize>, kind: Option<u8>, name: Option<u32>) -> OutfitProbe {
    let Some(comp) = comp else { return OutfitProbe::NoComp };
    if comp < 0x1_0000 {
        return OutfitProbe::NoComp;
    }
    let Some(layers) = layers else { return OutfitProbe::Unreadable("layer count") };
    if layers == 0 {
        return OutfitProbe::NoLayers;
    }
    if first_layer.is_none_or(|l| l < 0x1_0000) {
        return OutfitProbe::Unreadable("first layer");
    }
    let Some(kind) = kind else { return OutfitProbe::Unreadable("layer kind") };
    if kind & 0x0f == 3 {
        return OutfitProbe::Layered;
    }
    match name {
        None => OutfitProbe::Unreadable("outfit name"),
        Some(0) => OutfitProbe::NamedZero,
        Some(n) => OutfitProbe::Named(n),
    }
}

/// Deterministic 32-bit FNV-1a digest of `(model, items)` matching
/// `coop_proto::appearance_hash` (never 0 when `model != 0` and `items` is non-empty).
pub fn appearance_hash(model: u64, items: &[(u32, u32)]) -> u32 {
    if model == 0 || items.is_empty() {
        return 0;
    }
    let mut h: u32 = 0x811c_9dc5;
    for b in model.to_le_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    for &(item, palette) in items.iter().take(coop_ipc::MAX_OUTFIT_ITEMS) {
        for b in item.to_le_bytes().into_iter().chain(palette.to_le_bytes()) {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    if h == 0 { 1 } else { h }
}

/// Notices changes of the local and secondary characters (for the log).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RoleWatch {
    local: Option<(u64, u32)>,
    secondary: Option<Option<(u64, u32)>>,
}

impl RoleWatch {
    /// `Some(previous)` when the local character changed.
    pub fn local(&mut self, now: (u64, u32)) -> Option<Option<(u64, u32)>> {
        if now.0 == 0 || self.local == Some(now) {
            return None;
        }
        Some(self.local.replace(now))
    }

    /// `Some(previous)` when the secondary changed (appeared, left, another).
    pub fn secondary(&mut self, now: Option<(u64, u32)>) -> Option<Option<(u64, u32)>> {
        if self.secondary == Some(now) {
            return None;
        }
        Some(self.secondary.replace(now).flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Entity = [1, 0];
    const OTHER: Entity = [2, 0];

    #[derive(Default)]
    struct World {
        secondary: Option<Entity>,
        alive: Vec<Entity>,
        dead: Vec<Entity>,
        at: Vec<(Entity, Vec3)>,
        frozen: Vec<Entity>,
    }

    impl World {
        fn with_other_at(at: Vec3) -> World {
            World { secondary: Some(OTHER), alive: vec![ME, OTHER], at: vec![(OTHER, at), (ME, [0.0; 3])], ..World::default() }
        }
        fn pos(&self, id: Entity) -> Vec3 {
            self.at.iter().find(|(e, _)| *e == id).map(|(_, p)| *p).unwrap()
        }
    }

    impl PedWorld for World {
        fn secondary(&mut self) -> Option<Entity> {
            self.secondary
        }
        fn exists(&mut self, id: Entity) -> bool {
            self.alive.contains(&id)
        }
        fn dead(&mut self, id: Entity) -> bool {
            self.dead.contains(&id)
        }
        fn coords(&mut self, id: Entity) -> Option<Vec3> {
            self.at.iter().find(|(e, _)| *e == id).map(|(_, p)| *p)
        }
        fn freeze(&mut self, id: Entity, frozen: bool) {
            self.frozen.retain(|e| *e != id);
            if frozen {
                self.frozen.push(id);
            }
        }
        fn place(&mut self, id: Entity, at: Vec3) {
            self.at.retain(|(e, _)| *e != id);
            self.at.push((id, at));
        }
    }

    #[test]
    fn the_npc_is_parked_while_wanted_and_restored_exactly_after() {
        let mut w = World::with_other_at([100.0, 50.0, 30.0]);
        let mut d = SecondaryDedup::default();
        assert_eq!(d.step(&mut w, false, ME, Some([0.0; 3]), None, 0.0), DedupEvent::Nothing, "not wanted: untouched");
        assert_eq!(w.pos(OTHER), [100.0, 50.0, 30.0]);
        let e = d.step(&mut w, true, ME, Some([0.0; 3]), None, 10.0);
        assert_eq!(e, DedupEvent::Parked { id: OTHER, saved: [100.0, 50.0, 30.0] });
        assert_eq!(w.pos(OTHER), [100.0, 50.0, PARK_Z]);
        assert!(w.frozen.contains(&OTHER));
        assert!(d.is_parked());
        // Staying wanted: nothing more is done (saved once).
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 20.0), DedupEvent::Nothing);
        // The stand-in goes: restored where she was, unfrozen.
        let e = d.step(&mut w, false, ME, Some([0.0; 3]), None, 30.0);
        assert_eq!(e, DedupEvent::Restored { id: OTHER, to: [100.0, 50.0, 30.0] });
        assert_eq!(w.pos(OTHER), [100.0, 50.0, 30.0]);
        assert!(w.frozen.is_empty());
        assert!(!d.is_parked());
    }

    #[test]
    fn a_far_saved_place_restores_beside_the_player() {
        let mut w = World::with_other_at([100.0, 0.0, 30.0]);
        let mut d = SecondaryDedup::default();
        d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0);
        let me = [2000.0, 0.0, 10.0];
        assert_eq!(d.release(&mut w, Some(me)), DedupEvent::Restored { id: OTHER, to: [2002.5, 0.0, 10.0] });
        assert_eq!(restore_to([1.0, 1.0, 1.0], None), [1.0, 1.0, 1.0]);
        assert_eq!(restore_to([1.0, 1.0, 1.0], Some([0.0; 3])), [1.0, 1.0, 1.0]);
    }

    #[test]
    fn switching_into_the_parked_character_puts_it_back_at_once() {
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        let mut d = SecondaryDedup::default();
        d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0);
        // The game's character wheel: the player is now the parked character.
        let e = d.step(&mut w, true, OTHER, Some([5.0, 5.0, PARK_Z]), None, 10.0);
        assert!(matches!(e, DedupEvent::Restored { id: OTHER, .. }), "{e:?}");
        assert!(w.frozen.is_empty(), "the player is never left frozen under the map");
        assert_eq!(w.pos(OTHER), [5.0, 5.0, 5.0]);
    }

    #[test]
    fn a_new_secondary_restores_the_old_one_first() {
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        let mut d = SecondaryDedup::default();
        d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0);
        w.secondary = Some([9, 0]);
        w.alive.push([9, 0]);
        w.at.push(([9, 0], [1.0, 1.0, 1.0]));
        assert!(matches!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 10.0), DedupEvent::Restored { id: OTHER, .. }));
        assert!(matches!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 20.0), DedupEvent::Parked { id: [9, 0], .. }));
    }

    #[test]
    fn the_game_wins_when_it_takes_the_npc_back_with_a_growing_pause() {
        let near = Some([0.0f32; 3]);
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        let mut d = SecondaryDedup::default();
        let mut t = 0.0;
        for (round, pause) in RECLAIM_BACKOFF_MS.iter().chain(std::iter::once(&RECLAIM_BACKOFF_MS[2])).enumerate() {
            assert!(matches!(d.step(&mut w, true, ME, near, None, t), DedupEvent::Parked { .. }), "round {round}");
            // A mission puts her back into play.
            w.place(OTHER, [7.0, 7.0, 7.0]);
            t += 250.0;
            assert_eq!(d.step(&mut w, true, ME, near, None, t), DedupEvent::Reclaimed { id: OTHER });
            assert!(w.frozen.is_empty());
            assert_eq!(w.pos(OTHER), [7.0, 7.0, 7.0], "left where the game put her");
            assert_eq!(d.backoff_ms(), *pause, "round {round}: 20 s, 60 s, then 180 s");
            assert_eq!(d.step(&mut w, true, ME, near, None, t + pause - 1.0), DedupEvent::Nothing, "still pausing");
            t += pause;
        }
        // The remote player leaves: the pause starts over from the shortest.
        assert_eq!(d.step(&mut w, false, ME, near, None, t), DedupEvent::Nothing);
        assert_eq!(d.backoff_ms(), 0.0);
        assert!(matches!(d.step(&mut w, true, ME, near, None, t + 1.0), DedupEvent::Parked { .. }));
        w.place(OTHER, [7.0, 7.0, 7.0]);
        d.step(&mut w, true, ME, near, None, t + 2.0);
        assert_eq!(d.backoff_ms(), RECLAIM_BACKOFF_MS[0]);
        // Removed by the game while parked.
        d.step(&mut w, true, ME, near, None, t + 1e9);
        w.alive.retain(|e| *e != OTHER);
        assert_eq!(d.step(&mut w, true, ME, near, None, t + 2e9), DedupEvent::Vanished { id: OTHER });
        assert!(!d.is_parked());
    }

    #[test]
    fn the_games_own_holding_area_is_never_touched_as_in_the_first_live_run() {
        // 2026-12-06, larp.exe under Proton: the player near the origin, the
        // other protagonist held by the game at [4000, 4000, 2500], then at [4000, 4000, 20].
        let me = Some([0.0, 0.0, 10.0]);
        for held in [[4000.0, 4000.0, 2500.0], [4000.0, 4000.0, 20.0]] {
            let mut w = World::with_other_at(held);
            let mut d = SecondaryDedup::default();
            for t in 0..200 {
                assert_eq!(d.step(&mut w, true, ME, me, None, f64::from(t) * 250.0), DedupEvent::Nothing, "{held:?}");
            }
            assert_eq!(w.pos(OTHER), held, "not moved");
            assert!(w.frozen.is_empty(), "not frozen");
            assert!(!d.is_parked());
        }
        // Even with the player standing right there, the holding area is the game's.
        let mut w = World::with_other_at([4000.0, 4000.0, 20.0]);
        assert_eq!(SecondaryDedup::default().step(&mut w, true, ME, Some([3990.0, 4000.0, 20.0]), None, 0.0), DedupEvent::Nothing);
    }

    #[test]
    fn only_an_npc_near_the_player_is_parked() {
        let me = Some([100.0, 100.0, 20.0]);
        assert!(eligible_to_park([150.0, 120.0, 22.0], me));
        assert!(eligible_to_park([100.0, 100.0 + DEDUP_NEAR_M - 1.0, 20.0], me));
        assert!(!eligible_to_park([100.0, 100.0 + DEDUP_NEAR_M + 1.0, 20.0], me), "too far");
        assert!(!eligible_to_park([150.0, 120.0, 22.0], None), "player unknown");
        assert!(!eligible_to_park([150.0, 120.0, 1600.0], Some([150.0, 120.0, 1500.0])), "above the playable height");
        assert!(!eligible_to_park([150.0, 120.0, -150.0], Some([150.0, 120.0, -100.0])), "below the map");
        assert!(!eligible_to_park([4010.0, 3990.0, 20.0], Some([4010.0, 3990.0, 20.0])), "holding area");
        assert!(!eligible_to_park([f32::NAN, 0.0, 0.0], me));
        // Near: parked, then put back exactly.
        let mut w = World::with_other_at([150.0, 120.0, 22.0]);
        let mut d = SecondaryDedup::default();
        assert!(matches!(d.step(&mut w, true, ME, me, None, 0.0), DedupEvent::Parked { .. }));
        assert_eq!(w.pos(OTHER), [150.0, 120.0, PARK_Z]);
        assert!(matches!(d.step(&mut w, false, ME, me, None, 250.0), DedupEvent::Restored { to: [150.0, 120.0, 22.0], .. }));
        assert!(w.frozen.is_empty());
    }

    #[test]
    fn outfit_readings_are_classified_for_the_log() {
        let comp = Some(0x7000_0000usize);
        let layer = Some(0x7100_0000usize);
        assert_eq!(classify_outfit(comp, Some(2), layer, Some(0x21), Some(0xabcd)), OutfitProbe::Named(0xabcd));
        assert_eq!(classify_outfit(comp, Some(2), layer, Some(0x13), Some(0xabcd)), OutfitProbe::Layered, "kind 3 in the low nibble");
        assert_eq!(classify_outfit(comp, Some(2), layer, Some(1), Some(0)), OutfitProbe::NamedZero);
        assert_eq!(classify_outfit(comp, Some(0), layer, Some(1), Some(5)), OutfitProbe::NoLayers);
        assert_eq!(classify_outfit(None, None, None, None, None), OutfitProbe::NoComp);
        assert_eq!(classify_outfit(Some(0x10), Some(1), layer, Some(1), Some(5)), OutfitProbe::NoComp);
        assert_eq!(classify_outfit(comp, None, None, None, None), OutfitProbe::Unreadable("layer count"));
        assert_eq!(classify_outfit(comp, Some(1), None, None, None), OutfitProbe::Unreadable("first layer"));
        assert_eq!(classify_outfit(comp, Some(1), layer, None, None), OutfitProbe::Unreadable("layer kind"));
        assert_eq!(OutfitProbe::Named(9).outfit(), 9);
        assert_eq!(OutfitProbe::Layered.outfit(), 0, "the live run's outfit 0x0 is one of these");
        assert!(OutfitProbe::Layered.describe().contains("kind=3"));
    }

    #[test]
    fn the_two_protagonists_are_known_by_their_models() {
        assert_eq!(known_model_for_role(ROLE_PRIMARY), 0xfbf1_dae4_1545_b75d);
        assert_eq!(known_model_for_role(ROLE_SECONDARY), 0x6b13_b6b4_3f95_9856);
        assert_eq!(known_model_for_role(ROLE_ANY), 0);
        assert_eq!(known_role_for_model(MODEL_PRIMARY), Some(ROLE_PRIMARY));
        assert_eq!(known_role_for_model(MODEL_SECONDARY), Some(ROLE_SECONDARY));
        assert_eq!(known_role_for_model(0x1234), None);
        assert_eq!(character_name(MODEL_SECONDARY), "secondary protagonist (0x6b13b6b43f959856)");
        assert_eq!(character_name(7), "unknown character 0x7");
        // Assigned the secondary but playing the primary (or the reverse) is a mismatch.
        assert!(role_mismatch(ROLE_SECONDARY, MODEL_PRIMARY));
        assert!(role_mismatch(ROLE_PRIMARY, MODEL_SECONDARY));
        assert!(!role_mismatch(ROLE_PRIMARY, MODEL_PRIMARY));
        assert!(!role_mismatch(ROLE_ANY, MODEL_PRIMARY));
        assert!(!role_mismatch(ROLE_SECONDARY, 0x1234), "an unknown model is not judged");
        assert!(role_warning(ROLE_SECONDARY, MODEL_PRIMARY, &[]), "the mismatch raises the warning");
        assert!(!role_warning(ROLE_PRIMARY, MODEL_PRIMARY, &[(ROLE_SECONDARY, MODEL_SECONDARY)]), "the live run's case: all as it should be");
    }

    #[test]
    fn nothing_is_parked_that_is_out_of_play_dead_or_the_player() {
        let mut d = SecondaryDedup::default();
        let mut w = World::with_other_at([5.0, 5.0, -180.0]);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0), DedupEvent::Nothing, "already parked by the game");
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        w.dead.push(OTHER);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0), DedupEvent::Nothing, "dead");
        let mut w = World::with_other_at([5.0, 5.0, 5.0]);
        w.secondary = Some(ME);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0), DedupEvent::Nothing, "the player");
        w.secondary = None;
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 0.0), DedupEvent::Nothing, "none");
        assert_eq!(d.release(&mut w, None), DedupEvent::Nothing);
    }

    #[test]
    fn dedup_is_wanted_only_for_a_stand_in_of_the_other_protagonist() {
        let secondary_here = StandIn { role: ROLE_SECONDARY, model: MODEL_SECONDARY, here: true };
        let primary_here = StandIn { role: ROLE_PRIMARY, model: MODEL_PRIMARY, here: true };
        assert!(should_dedup(true, ROLE_PRIMARY, MODEL_PRIMARY, &[secondary_here], None));
        assert!(!should_dedup(false, ROLE_PRIMARY, MODEL_PRIMARY, &[secondary_here], None), "turned off");
        assert!(!should_dedup(true, ROLE_PRIMARY, MODEL_PRIMARY, &[StandIn { here: false, ..secondary_here }], None), "not made yet");
        assert!(!should_dedup(true, ROLE_SECONDARY, MODEL_SECONDARY, &[secondary_here], None), "same role: not the NPC's");
        // Client playing primary with secondary NPC present and host playing primary:
        // host is NOT the secondary NPC, so do NOT park the secondary NPC!
        assert!(!should_dedup(true, ROLE_SECONDARY, MODEL_PRIMARY, &[primary_here], Some(MODEL_SECONDARY)));
        // Client auto-switched to secondary while secondary NPC is also secondary:
        // local player duplicates the NPC, so park the NPC!
        assert!(should_dedup(true, ROLE_SECONDARY, MODEL_SECONDARY, &[primary_here], Some(MODEL_SECONDARY)));
        // A bot made as the NPC's own model counts whatever its role.
        let bot = StandIn { role: ROLE_ANY, model: 0x22, here: true };
        assert!(should_dedup(true, ROLE_ANY, MODEL_PRIMARY, &[bot], Some(0x22)));
        assert!(!should_dedup(true, ROLE_ANY, MODEL_PRIMARY, &[bot], Some(0x33)));
        assert!(!should_dedup(true, ROLE_ANY, MODEL_PRIMARY, &[bot], Some(0)));
        assert_eq!(complement(ROLE_PRIMARY), ROLE_SECONDARY);
        assert_eq!(complement(ROLE_ANY), ROLE_ANY);
    }

    #[derive(Default)]
    struct MockSwitch {
        can: bool,
        loaded: bool,
        accept_swap: bool,
        current: Entity,
        alive: Vec<Entity>,
        dead: Vec<Entity>,
        parked: Vec<(Entity, Vec3)>,
        unparked: Vec<(Entity, Vec3)>,
        destroyed: Vec<(usize, Entity)>,
        released: Vec<u64>,
    }

    impl SwitchWorld for MockSwitch {
        fn can_switch(&self) -> bool {
            self.can
        }
        fn model_number(&mut self, model: u64) -> Option<u32> {
            (model == MODEL_SECONDARY).then_some(42)
        }
        fn request_model(&mut self, _model: u64) -> bool {
            true
        }
        fn model_loaded(&mut self, _model: u64) -> bool {
            self.loaded
        }
        fn release_model(&mut self, model: u64, asked: bool) {
            if asked {
                self.released.push(model);
            }
        }
        fn spawn_ped(&mut self, _number: u32, _pos: Vec3, _heading: f32, _outfit: u32) -> Option<(usize, Entity)> {
            let id = [99, 0];
            self.alive.push(id);
            Some((0xdead_beef, id))
        }
        fn change_player_ped(&mut self, new_ped: Entity) -> bool {
            if self.accept_swap {
                self.current = new_ped;
                true
            } else {
                false
            }
        }
        fn player_ped(&mut self) -> Option<Entity> {
            Some(self.current)
        }
        fn exists(&mut self, id: Entity) -> bool {
            self.alive.contains(&id)
        }
        fn dead(&mut self, id: Entity) -> bool {
            self.dead.contains(&id)
        }
        fn coords(&mut self, _id: Entity) -> Option<Vec3> {
            Some([10.0, 20.0, 5.0])
        }
        fn park_original(&mut self, id: Entity, at: Vec3) {
            self.parked.push((id, at));
        }
        fn unpark_original(&mut self, id: Entity, at: Vec3) {
            self.unparked.push((id, at));
        }
        fn destroy_ped(&mut self, ped: usize, id: Entity) {
            self.destroyed.push((ped, id));
            self.alive.retain(|e| *e != id);
        }
    }

    #[test]
    fn local_role_switch_swaps_parks_original_and_restores_on_death_or_disconnect() {
        let orig = ME;
        let mut w = MockSwitch { can: true, loaded: false, accept_swap: true, current: orig, alive: vec![orig], ..MockSwitch::default() };
        let mut sw = LocalRoleSwitch::default();
        let pos = [1.0, 2.0, 3.0];

        // No mismatch (primary playing primary): nothing done.
        assert_eq!(sw.step(&mut w, true, ROLE_PRIMARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, 0.0), SwitchEvent::Nothing);
        // Role mismatch (secondary playing primary): begins loading secondary model.
        assert_eq!(
            sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, 100.0),
            SwitchEvent::Loading { role: ROLE_SECONDARY, model: MODEL_SECONDARY }
        );
        assert!(sw.is_loading());
        // Still loading: waits.
        assert_eq!(sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, 200.0), SwitchEvent::Nothing);
        // Loaded: spawns, switches via CHANGE_PLAYER_PED, parks original.
        w.loaded = true;
        let ev = sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, 300.0);
        assert_eq!(ev, SwitchEvent::Switched { role: ROLE_SECONDARY, model: MODEL_SECONDARY, orig_id: orig, borrowed_id: [99, 0] });
        assert!(sw.is_active());
        assert_eq!(w.current, [99, 0]);
        assert_eq!(w.parked, vec![(orig, [1.0, 2.0, PARK_Z])]);

        // Borrowed ped dies: automatically restores original story ped and cleans up borrowed ped.
        w.dead.push([99, 0]);
        let ev = sw.step(&mut w, true, ROLE_SECONDARY, MODEL_SECONDARY, [99, 0], [10.0, 20.0, 5.0], 0.0, false, 0, 500.0);
        assert_eq!(ev, SwitchEvent::Restored { reason: "borrowed ped died", orig_id: orig });
        assert_eq!(w.current, orig);
        assert_eq!(w.unparked, vec![(orig, [10.0, 20.0, 5.0])]);
        assert_eq!(w.destroyed, vec![(0xdead_beef, [99, 0])]);
        assert_eq!(w.released, vec![MODEL_SECONDARY]);
        assert!(!sw.is_active());

        // Once the respawn settled (SWITCH_RESPAWN_MS not busy), switches again; restores cleanly on disconnect.
        assert_eq!(sw.state(), SwitchState::Respawn { calm_since: None });
        sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, 600.0);
        let t = 600.0 + SWITCH_RESPAWN_MS;
        assert_eq!(
            sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, t),
            SwitchEvent::Loading { role: ROLE_SECONDARY, model: MODEL_SECONDARY }
        );
        w.dead.clear();
        assert!(matches!(
            sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 0.0, false, 0, t + 20.0),
            SwitchEvent::Switched { .. }
        ));
        let ev = sw.step(&mut w, false, ROLE_SECONDARY, MODEL_SECONDARY, [99, 0], [5.0, 6.0, 7.0], 0.0, false, 0, t + 30.0);
        assert_eq!(ev, SwitchEvent::Restored { reason: "session paused or ended", orig_id: orig });
        assert_eq!(w.current, orig);
    }

    #[test]
    fn local_role_switch_cleans_up_if_change_player_ped_refuses_or_game_takes_over() {
        let orig = ME;
        let mut w = MockSwitch { can: true, loaded: true, accept_swap: false, current: orig, alive: vec![orig], ..MockSwitch::default() };
        let mut sw = LocalRoleSwitch::default();
        sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, false, 0, 0.0);
        let ev = sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, false, 0, 10.0);
        assert_eq!(ev, SwitchEvent::Failed { reason: "CHANGE_PLAYER_PED refused" });
        assert_eq!(w.destroyed.len(), 1);
        assert_eq!(w.released.len(), 1);

        // Now accept swap, then simulate the game switching player control to another ped.
        w.accept_swap = true;
        sw.step(&mut w, false, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, false, 0, 20.0);
        sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, false, 0, 30.0);
        assert!(matches!(
            sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, false, 0, 40.0),
            SwitchEvent::Switched { .. }
        ));
        let ev = sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [3.0, 4.0, 5.0], 0.0, false, 0, 50.0);
        assert_eq!(ev, SwitchEvent::Restored { reason: "game took player control", orig_id: orig });
        assert_eq!(w.unparked.last(), Some(&(orig, [3.0, 4.0, 5.0])));
    }

    #[test]
    fn same_role_or_model_is_warned_and_changes_are_noticed() {
        assert!(role_warning(ROLE_SECONDARY, 5, &[(ROLE_SECONDARY, 9)]));
        assert!(role_warning(ROLE_PRIMARY, 5, &[(ROLE_SECONDARY, 5)]));
        assert!(!role_warning(ROLE_PRIMARY, 5, &[(ROLE_SECONDARY, 9)]));
        assert!(!role_warning(ROLE_ANY, 0, &[(ROLE_ANY, 0)]));
        let mut w = RoleWatch::default();
        assert_eq!(w.local((0, 0)), None, "unknown model is not a change");
        assert_eq!(w.local((5, 1)), Some(None));
        assert_eq!(w.local((5, 1)), None);
        assert_eq!(w.local((6, 1)), Some(Some((5, 1))));
        assert_eq!(w.secondary(None), Some(None));
        assert_eq!(w.secondary(None), None);
        assert_eq!(w.secondary(Some((7, 2))), Some(None));
        assert_eq!(w.secondary(Some((7, 2))), None);
        assert_eq!(w.secondary(None), Some(Some((7, 2))));
    }

    #[test]
    fn dedup_leaves_alone_the_story_ped_the_role_switch_parked() {
        // Live run (joined as secondary from a primary save): the role switch
        // parked the original primary ped; GET_SECONDARY_PLAYER_PED then
        // names it, still near the player for a moment. Dedup must not park
        // it a second time (the game took it back 260 ms later).
        let mut sw = LocalRoleSwitch::default();
        assert_eq!(sw.parked_orig(), None, "idle: nothing parked");
        let orig = OTHER;
        sw.state = SwitchState::Active {
            target_role: ROLE_SECONDARY,
            target_model: MODEL_SECONDARY,
            orig_id: orig,
            orig_saved: [5.0, 5.0, 6.0],
            borrowed_ped: 0x1000,
            borrowed_id: ME,
            asked: true,
        };
        assert_eq!(sw.parked_orig(), Some(orig));
        let mut w = World::with_other_at([5.0, 5.0, 6.0]);
        let mut d = SecondaryDedup::default();
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), sw.parked_orig(), 0.0), DedupEvent::Nothing);
        assert!(!d.is_parked());
        assert!(w.frozen.is_empty(), "not touched");
        assert_eq!(w.pos(OTHER), [5.0, 5.0, 6.0]);
        // Without the role switch the same ped would be parked.
        assert!(matches!(d.step(&mut w, true, ME, Some([0.0; 3]), None, 10.0), DedupEvent::Parked { id: OTHER, .. }));
        // ...and if the role switch takes it over while dedup holds it, dedup lets go without moving it.
        let held = w.pos(OTHER);
        assert_eq!(d.step(&mut w, true, ME, Some([0.0; 3]), Some(OTHER), 20.0), DedupEvent::Nothing);
        assert!(!d.is_parked());
        assert_eq!(w.pos(OTHER), held);
        // Another NPC is still deduplicated while the switch holds the original.
        let third = [3, 0];
        w.secondary = Some(third);
        w.alive.push(third);
        w.at.push((third, [6.0, 6.0, 6.0]));
        assert!(matches!(d.step(&mut w, true, ME, Some([0.0; 3]), Some(OTHER), 30.0), DedupEvent::Parked { id: [3, 0], .. }));
    }

    #[test]
    fn appearance_hash_is_deterministic_and_sensitive() {
        assert_eq!(appearance_hash(0, &[(1, 2)]), 0);
        assert_eq!(appearance_hash(MODEL_PRIMARY, &[]), 0);
        let a = appearance_hash(MODEL_PRIMARY, &[(0x1122_3344, 0x5566_7788), (0x99aa_bbcc, 0)]);
        let b = appearance_hash(MODEL_PRIMARY, &[(0x1122_3344, 0x5566_7789), (0x99aa_bbcc, 0)]);
        let c = appearance_hash(MODEL_SECONDARY, &[(0x1122_3344, 0x5566_7788), (0x99aa_bbcc, 0)]);
        assert_ne!(a, 0);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, appearance_hash(MODEL_PRIMARY, &[(0x1122_3344, 0x5566_7788), (0x99aa_bbcc, 0)]));
    }

    #[test]
    fn after_a_death_the_switch_comes_back_500_ms_after_the_respawn_not_10_s() {
        let orig = ME;
        let mut w = MockSwitch { can: true, loaded: true, accept_swap: true, current: orig, alive: vec![orig], ..MockSwitch::default() };
        let mut sw = LocalRoleSwitch::default();
        let pos = [1.0, 2.0, 3.0];
        let step = |sw: &mut LocalRoleSwitch, w: &mut MockSwitch, me: Entity, busy: bool, now: f64| {
            sw.step(w, true, ROLE_SECONDARY, MODEL_PRIMARY, me, pos, 0.0, busy, 0, now)
        };
        step(&mut sw, &mut w, orig, false, 0.0);
        assert!(matches!(step(&mut sw, &mut w, orig, false, 10.0), SwitchEvent::Switched { .. }));
        // The borrowed character dies at 1 s: the original back.
        w.dead.push([99, 0]);
        assert!(matches!(step(&mut sw, &mut w, [99, 0], false, 1000.0), SwitchEvent::Restored { reason: "borrowed ped died", .. }));
        w.dead.clear();
        // Dead, the screen black, the hospital fade-in: busy for 6 s. Never a switch meanwhile.
        for t in (1..60).map(|k| 1000.0 + f64::from(k) * 100.0) {
            assert_eq!(step(&mut sw, &mut w, orig, true, t), SwitchEvent::Nothing, "{t}");
        }
        // Faded in at 7 s: 500 ms of calm, then the switch (not at 11 s).
        assert_eq!(step(&mut sw, &mut w, orig, false, 7000.0), SwitchEvent::Nothing);
        assert_eq!(step(&mut sw, &mut w, orig, false, 7000.0 + SWITCH_RESPAWN_MS - 1.0), SwitchEvent::Nothing);
        assert!(matches!(step(&mut sw, &mut w, orig, false, 7000.0 + SWITCH_RESPAWN_MS), SwitchEvent::Loading { .. }));
        assert!(matches!(step(&mut sw, &mut w, orig, false, 7000.0 + SWITCH_RESPAWN_MS + 33.0), SwitchEvent::Switched { .. }), "one tick later");
        // A busy moment within the calm starts it over.
        let mut sw = LocalRoleSwitch {
            state: SwitchState::Respawn { calm_since: None },
            ..LocalRoleSwitch::default()
        };
        step(&mut sw, &mut w, orig, false, 0.0);
        step(&mut sw, &mut w, orig, true, 300.0);
        assert_eq!(step(&mut sw, &mut w, orig, false, 600.0), SwitchEvent::Nothing);
        assert_eq!(step(&mut sw, &mut w, orig, false, 600.0 + SWITCH_RESPAWN_MS - 1.0), SwitchEvent::Nothing);
        // A real failure still backs off 10 s.
        let mut w = MockSwitch { can: true, loaded: true, accept_swap: false, current: orig, alive: vec![orig], ..MockSwitch::default() };
        let mut sw = LocalRoleSwitch::default();
        step(&mut sw, &mut w, orig, false, 0.0);
        assert!(matches!(step(&mut sw, &mut w, orig, false, 10.0), SwitchEvent::Failed { .. }));
        assert!(matches!(sw.state(), SwitchState::Cooldown { until } if until >= 10.0 + SWITCH_RETRY_MS.min(SWITCH_YIELD_MS)));
        // A restore (session over) from the respawn wait is clean.
        let mut sw = LocalRoleSwitch {
            state: SwitchState::Respawn { calm_since: Some(1.0) },
            ..LocalRoleSwitch::default()
        };
        assert_eq!(sw.restore(&mut w, None, "bridge disconnected"), SwitchEvent::Nothing);
        assert_eq!(sw.state(), SwitchState::Idle);
        const { assert!(SWITCH_RESPAWN_MS == 500.0 && SWITCH_RETRY_MS == 10_000.0) };
    }

    #[test]
    fn the_switch_stays_quiet_while_the_player_climbs_a_fence() {
        let orig = ME;
        let mut w = MockSwitch { can: true, loaded: true, accept_swap: true, current: orig, alive: vec![orig], ..MockSwitch::default() };
        let mut sw = LocalRoleSwitch::default();
        let climbing = switch_busy(&SwitchBusy { moving: true, ..SwitchBusy::default() });
        for k in 0..20 {
            assert_eq!(sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, climbing, 0, f64::from(k) * 100.0), SwitchEvent::Nothing);
        }
        assert_eq!(sw.state(), SwitchState::Idle, "nothing started mid-climb");
        // Over the fence: the switch goes ahead.
        assert!(matches!(sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, [0.0; 3], 0.0, false, 0, 2100.0), SwitchEvent::Loading { .. }));
    }

    #[test]
    fn the_switch_waits_while_dead_faded_in_a_cutscene_or_switching() {
        assert!(!switch_busy(&SwitchBusy::default()));
        let each = [
            SwitchBusy { in_vehicle: true, ..SwitchBusy::default() },
            SwitchBusy { dead: true, ..SwitchBusy::default() },
            SwitchBusy { ragdoll: true, ..SwitchBusy::default() },
            SwitchBusy { down: true, ..SwitchBusy::default() },
            SwitchBusy { held: true, ..SwitchBusy::default() },
            SwitchBusy { faded: true, ..SwitchBusy::default() },
            SwitchBusy { in_cutscene: true, ..SwitchBusy::default() },
            SwitchBusy { player_switching: true, ..SwitchBusy::default() },
            SwitchBusy { unsettled: true, ..SwitchBusy::default() },
            SwitchBusy { moving: true, ..SwitchBusy::default() },
        ];
        for b in each {
            assert!(switch_busy(&b), "{b:?}");
        }
    }

    #[test]
    fn a_wanted_switch_is_known_before_it_starts() {
        let primary = known_model_for_role(ROLE_PRIMARY);
        let secondary = known_model_for_role(ROLE_SECONDARY);
        let idle = LocalRoleSwitch::default();
        assert!(idle.wants_to_switch(true, ROLE_SECONDARY, primary), "assigned the other protagonist");
        assert!(!idle.wants_to_switch(false, ROLE_SECONDARY, primary), "switching off");
        assert!(!idle.wants_to_switch(true, ROLE_SECONDARY, secondary), "already them");
        assert!(!idle.wants_to_switch(true, ROLE_ANY, primary), "any role");
        let loading = LocalRoleSwitch {
            state: SwitchState::Loading { target_role: ROLE_SECONDARY, target_model: secondary, number: 1, asked: true, since: 0.0 },
            ..LocalRoleSwitch::default()
        };
        assert!(loading.wants_to_switch(false, ROLE_SECONDARY, primary), "loading: always first");
        let active = LocalRoleSwitch {
            state: SwitchState::Active {
                target_role: ROLE_SECONDARY,
                target_model: secondary,
                orig_id: [1, 0],
                orig_saved: [0.0; 3],
                borrowed_ped: 1,
                borrowed_id: [2, 0],
                asked: true,
            },
            ..LocalRoleSwitch::default()
        };
        assert!(!active.wants_to_switch(true, ROLE_SECONDARY, secondary), "done");
    }

    #[test]
    fn local_role_switch_prefers_real_story_protagonist_and_never_destroys_it_on_restore() {
        #[derive(Default)]
        struct StoryMock {
            current: Entity,
            story_sec: Option<Entity>,
            requested: bool,
            placed: Vec<(Entity, Vec3)>,
            parked: Vec<(Entity, Vec3)>,
            destroyed: Vec<(usize, Entity)>,
            spawned_fallback: usize,
        }
        impl SwitchWorld for StoryMock {
            fn can_switch(&self) -> bool { true }
            fn model_number(&mut self, _: u64) -> Option<u32> { Some(7) }
            fn request_model(&mut self, _: u64) -> bool { true }
            fn model_loaded(&mut self, _: u64) -> bool { true }
            fn release_model(&mut self, _: u64, _: bool) {}
            fn spawn_ped(&mut self, _: u32, _: Vec3, _: f32, _: u32) -> Option<(usize, Entity)> {
                self.spawned_fallback += 1;
                Some((0x1111, [88, 0]))
            }
            fn change_player_ped(&mut self, new_ped: Entity) -> bool {
                self.current = new_ped;
                true
            }
            fn player_ped(&mut self) -> Option<Entity> { Some(self.current) }
            fn exists(&mut self, _: Entity) -> bool { true }
            fn dead(&mut self, _: Entity) -> bool { false }
            fn coords(&mut self, _: Entity) -> Option<Vec3> { Some([1.0, 2.0, 3.0]) }
            fn park_original(&mut self, id: Entity, at: Vec3) { self.parked.push((id, at)); }
            fn unpark_original(&mut self, _: Entity, _: Vec3) {}
            fn destroy_ped(&mut self, ped: usize, id: Entity) { self.destroyed.push((ped, id)); }
            fn request_story_protagonist(&mut self, _: u64) -> bool {
                self.requested = true;
                true
            }
            fn story_protagonist_ped(&mut self, _: u64) -> Option<Entity> { self.story_sec }
            fn place_protagonist(&mut self, id: Entity, pos: Vec3, _: f32) { self.placed.push((id, pos)); }
        }

        let orig = ME;
        let real_sec = [77, 0];
        let pos = [10.0, 20.0, 5.4];
        let mut w = StoryMock { current: orig, ..StoryMock::default() };
        let mut sw = LocalRoleSwitch::default();

        assert_eq!(
            sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 1.0, false, 0, 100.0),
            SwitchEvent::Loading { role: ROLE_SECONDARY, model: MODEL_SECONDARY }
        );
        assert!(w.requested);
        assert_eq!(w.spawned_fallback, 0, "must wait for real story protagonist rather than spawning civilian NPC");

        // Story protagonist ped streams in at t=400 ms; waits 350 ms settle, then switches at t=760 ms.
        w.story_sec = Some(real_sec);
        assert_eq!(sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 1.0, false, 0, 400.0), SwitchEvent::Nothing);
        assert_eq!(
            sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, orig, pos, 1.0, false, 0, 760.0),
            SwitchEvent::Switched { role: ROLE_SECONDARY, model: MODEL_SECONDARY, orig_id: orig, borrowed_id: real_sec }
        );
        assert_eq!(w.spawned_fallback, 0);
        assert_eq!(w.placed, vec![(real_sec, pos)]);
        assert_eq!(w.parked, vec![(orig, [10.0, 20.0, PARK_Z])]);

        // Restoring on disconnect switches back to `orig` WITHOUT destroying the real story secondary protagonist!
        assert_eq!(
            sw.step(&mut w, false, ROLE_SECONDARY, MODEL_SECONDARY, real_sec, pos, 1.0, false, 0, 1_000.0),
            SwitchEvent::Restored { reason: "session paused or ended", orig_id: orig }
        );
        assert!(w.destroyed.is_empty(), "real story protagonist ped must never be destroyed");
    }

    #[test]
    fn dedup_grace_absorbs_transient_blips_without_277m_tug_of_war() {
        let near = Some([0.0f32; 3]);
        let mut w = World::with_other_at([12.0, 8.0, 27.0]);
        let mut d = SecondaryDedup::default();

        // Park once.
        assert!(matches!(d.step_with_grace(&mut w, true, false, ME, near, None, 0.0), DedupEvent::Parked { .. }));
        assert_eq!(w.pos(OTHER), [12.0, 8.0, PARK_Z]);

        // Brief !want blip (e.g. stand-in reload or 1 s free-roam camera blip) must NOT restore.
        assert_eq!(d.step_with_grace(&mut w, false, false, ME, near, None, 500.0), DedupEvent::Nothing);
        assert_eq!(d.step_with_grace(&mut w, false, false, ME, near, None, 2_000.0), DedupEvent::Nothing);
        assert!(d.is_parked());
        assert_eq!(w.pos(OTHER), [12.0, 8.0, PARK_Z]);

        // Want returns before grace expires: grace resets cleanly with zero restores.
        assert_eq!(d.step_with_grace(&mut w, true, false, ME, near, None, 2_500.0), DedupEvent::Nothing);
        assert!(d.is_parked());

        // Sustained !want beyond DEDUP_RELEASE_GRACE_MS restores once cleanly.
        assert_eq!(d.step_with_grace(&mut w, false, false, ME, near, None, 4_000.0), DedupEvent::Nothing);
        assert_eq!(
            d.step_with_grace(&mut w, false, false, ME, near, None, 4_000.0 + DEDUP_RELEASE_GRACE_MS),
            DedupEvent::Restored { id: OTHER, to: [12.0, 8.0, 27.0] }
        );
        assert!(!d.is_parked());

        // Urgent release (e.g. mission start or disconnect) still restores immediately.
        assert!(matches!(d.step_with_grace(&mut w, true, false, ME, near, None, 10_000.0), DedupEvent::Parked { .. }));
        assert_eq!(
            d.step_with_grace(&mut w, false, true, ME, near, None, 10_250.0),
            DedupEvent::Restored { id: OTHER, to: [12.0, 8.0, 27.0] }
        );
    }

    #[test]
    fn dedup_yields_immediately_if_game_reclaims_during_grace_and_preserves_backoff() {
        let near = Some([0.0f32; 3]);
        let mut w = World::with_other_at([12.0, 8.0, 27.0]);
        let mut d = SecondaryDedup::default();

        assert!(matches!(d.step_with_grace(&mut w, true, false, ME, near, None, 0.0), DedupEvent::Parked { .. }));
        // Non-urgent !want starts, then game pulls NPC back to street: Reclaimed wins immediately.
        assert_eq!(d.step_with_grace(&mut w, false, false, ME, near, None, 250.0), DedupEvent::Nothing);
        w.place(OTHER, [12.0, 8.0, 27.0]);
        assert_eq!(d.step_with_grace(&mut w, false, false, ME, near, None, 500.0), DedupEvent::Reclaimed { id: OTHER });
        assert_eq!(d.backoff_ms(), RECLAIM_BACKOFF_MS[0]);

        // Brief !want while unparked does NOT reset reclaim backoff.
        assert_eq!(d.step_with_grace(&mut w, false, false, ME, near, None, 1_000.0), DedupEvent::Nothing);
        assert_eq!(d.backoff_ms(), RECLAIM_BACKOFF_MS[0]);
        assert_eq!(d.step_with_grace(&mut w, true, false, ME, near, None, 1_500.0), DedupEvent::Nothing, "cooldown still respected");
    }

    #[test]
    fn role_switch_game_takeover_never_unparks_original_underground() {
        #[derive(Default)]
        struct Mock {
            unparked: Vec<(Entity, Vec3)>,
        }
        impl SwitchWorld for Mock {
            fn can_switch(&self) -> bool { true }
            fn model_number(&mut self, _: u64) -> Option<u32> { Some(1) }
            fn request_model(&mut self, _: u64) -> bool { true }
            fn model_loaded(&mut self, _: u64) -> bool { true }
            fn release_model(&mut self, _: u64, _: bool) {}
            fn spawn_ped(&mut self, _: u32, _: Vec3, _: f32, _: u32) -> Option<(usize, Entity)> { Some((0, [5, 0])) }
            fn change_player_ped(&mut self, _: Entity) -> bool { true }
            fn player_ped(&mut self) -> Option<Entity> { Some(ME) }
            fn exists(&mut self, _: Entity) -> bool { true }
            fn dead(&mut self, _: Entity) -> bool { false }
            fn coords(&mut self, _: Entity) -> Option<Vec3> { Some([10.0, 20.0, PARK_Z]) }
            fn park_original(&mut self, _: Entity, _: Vec3) {}
            fn unpark_original(&mut self, id: Entity, at: Vec3) { self.unparked.push((id, at)); }
            fn destroy_ped(&mut self, _: usize, _: Entity) {}
        }

        let mut sw = LocalRoleSwitch {
            state: SwitchState::Active {
                target_role: ROLE_SECONDARY,
                target_model: MODEL_SECONDARY,
                orig_id: ME,
                orig_saved: [10.0, 20.0, 27.0],
                borrowed_ped: 0,
                borrowed_id: [77, 0],
                asked: false,
            },
            ..LocalRoleSwitch::default()
        };
        let mut w = Mock::default();
        // Game switched `me` back to `orig_id` while `orig_id` was still at PARK_Z (-250 m).
        let ev = sw.step(&mut w, true, ROLE_SECONDARY, MODEL_PRIMARY, ME, [10.0, 20.0, PARK_Z], 0.0, false, 0, 500.0);
        assert_eq!(ev, SwitchEvent::Restored { reason: "game took player control", orig_id: ME });
        assert_eq!(w.unparked, vec![(ME, [10.0, 20.0, 27.0])], "must restore to orig_saved above ground, not PARK_Z");
    }

    #[test]
    fn playable_pos_rejects_underground_origin_and_holding_area() {
        assert!(is_playable_pos([100.0, 200.0, 27.0]));
        assert!(is_playable_pos([100.0, 200.0, -15.0]), "tunnels/basements are playable");
        assert!(!is_playable_pos([0.0, 0.0, 0.0]), "origin");
        assert!(!is_playable_pos([100.0, 200.0, PARK_Z]), "parked underground");
        assert!(!is_playable_pos([4000.0, 4000.0, 20.0]), "holding area");
        assert!(!is_playable_pos([100.0, 200.0, 2500.0]), "above playable ceiling");
        assert!(!is_playable_pos([f32::NAN, 0.0, 10.0]));
    }

    #[test]
    fn custom_character_switch_rejects_unsafe_npcs_and_allows_real_story_protagonist_restore() {
        const UNSAFE_NPC_A: u64 = 0xaaaa_1111_2222_3333;
        const UNSAFE_NPC_B: u64 = 0x0027_32c4_9a2b_3b85;
        struct CustomMock {
            loaded: bool,
            current: Entity,
            next_id: u64,
            alive: Vec<Entity>,
            destroyed: Vec<Entity>,
            change_calls: usize,
        }
        impl SwitchWorld for CustomMock {
            fn can_switch(&self) -> bool { true }
            fn model_number(&mut self, model: u64) -> Option<u32> {
                (model == MODEL_SECONDARY).then_some(102)
            }
            fn request_model(&mut self, _: u64) -> bool { true }
            fn model_loaded(&mut self, _: u64) -> bool { self.loaded }
            fn release_model(&mut self, _: u64, _: bool) {}
            fn spawn_ped(&mut self, number: u32, _: Vec3, _: f32, _: u32) -> Option<(usize, Entity)> {
                let id = [self.next_id, 0];
                self.next_id += 1;
                self.alive.push(id);
                Some((number as usize + 0x1000, id))
            }
            fn change_player_ped(&mut self, new_ped: Entity) -> bool {
                self.change_calls += 1;
                self.current = new_ped;
                true
            }
            fn player_ped(&mut self) -> Option<Entity> { Some(self.current) }
            fn exists(&mut self, id: Entity) -> bool { self.alive.contains(&id) }
            fn dead(&mut self, _: Entity) -> bool { false }
            fn coords(&mut self, _: Entity) -> Option<Vec3> { Some([10.0, 20.0, 27.0]) }
            fn park_original(&mut self, _: Entity, _: Vec3) {}
            fn unpark_original(&mut self, _: Entity, _: Vec3) {}
            fn destroy_ped(&mut self, _: usize, id: Entity) {
                self.destroyed.push(id);
                self.alive.retain(|e| *e != id);
            }
        }
        let mut w = CustomMock {
            loaded: true,
            current: ME,
            next_id: 200,
            alive: vec![ME],
            destroyed: Vec::new(),
            change_calls: 0,
        };
        let mut sw = LocalRoleSwitch::default();
        let p0 = [10.0, 20.0, 27.0];

        // Zero, placeholder, and ALL non-protagonist NPCs are rejected fail-closed.
        assert!(!sw.set_custom_model(Some(0)));
        assert!(!sw.set_custom_model(Some(MODEL_PLACEHOLDER)));
        assert!(!sw.set_custom_model(Some(UNSAFE_NPC_A)));
        assert!(!sw.set_custom_model(Some(UNSAFE_NPC_B)));
        assert!(!sw.set_custom_model(Some(VERIFIED_EXTRA_NPC_MODELS[0])));
        assert_eq!(sw.step(&mut w, true, ROLE_PRIMARY, MODEL_PRIMARY, ME, p0, 0.0, false, 0, 100.0), SwitchEvent::Nothing);
        assert_eq!(w.change_calls, 0);

        // Real story protagonist target still works and restores cleanly when cleared.
        assert!(sw.set_custom_model(Some(MODEL_SECONDARY)));
        assert_eq!(
            sw.step(&mut w, true, ROLE_PRIMARY, MODEL_PRIMARY, ME, p0, 0.0, false, 0, 200.0),
            SwitchEvent::Loading { role: ROLE_ANY, model: MODEL_SECONDARY }
        );
        let ev = sw.step(&mut w, true, ROLE_PRIMARY, MODEL_PRIMARY, ME, p0, 0.0, false, 0, 300.0);
        let SwitchEvent::Switched { role: ROLE_ANY, model: MODEL_SECONDARY, orig_id: ME, borrowed_id } = ev else {
            panic!("expected switch to MODEL_SECONDARY, got {ev:?}");
        };
        assert_eq!(sw.parked_orig(), Some(ME));

        sw.clear_custom_model();
        assert_eq!(
            sw.step(&mut w, true, ROLE_PRIMARY, MODEL_SECONDARY, borrowed_id, [15.0, 20.0, 27.0], 0.0, false, 0, 400.0),
            SwitchEvent::Restored { reason: "restored protagonist", orig_id: ME }
        );
        assert!(!sw.is_active());
        assert_eq!(w.current, ME);
        assert_eq!(w.destroyed, vec![borrowed_id]);
    }

    #[test]
    fn extra_role_gate_and_verified_npc_picker_never_assign_protagonists() {
        let mut gate = ExtraRoleGate::default();
        // Offline or missing local_id or Primary/Secondary never trigger extra NPC mode.
        assert!(!gate.is_extra_active(false, 3, ROLE_ANY, 0.0));
        assert!(!gate.is_extra_active(true, 0, ROLE_ANY, 200.0));
        assert!(!gate.is_extra_active(true, 1, ROLE_PRIMARY, 400.0));
        assert!(!gate.is_extra_active(true, 2, ROLE_SECONDARY, 600.0));

        // 1-tick torn read on Welcome (server_connected=true before assigned_role updates) does NOT trigger.
        assert!(!gate.is_extra_active(true, 1, ROLE_ANY, 1_000.0));
        assert!(!gate.is_extra_active(true, 1, ROLE_PRIMARY, 1_033.0));

        // Stable connected ROLE_ANY (3rd/4th player) activates cleanly after EXTRA_ROLE_CONFIRM_MS.
        assert!(!gate.is_extra_active(true, 3, ROLE_ANY, 2_000.0));
        assert!(!gate.is_extra_active(true, 3, ROLE_ANY, 2_100.0));
        assert!(gate.is_extra_active(true, 3, ROLE_ANY, 2_150.0));

        // Player #3 matches RC2's 0x1ac3_3233_2a7e_7c3f; Player #4 gets distinct street civilian NPC.
        let p3 = fallback_extra_npc_for_peer(3);
        let p4 = fallback_extra_npc_for_peer(4);
        assert_eq!(p3, 0x1ac3_3233_2a7e_7c3f);
        assert_ne!(p3, p4);
        assert!(is_non_protagonist_playable_model(p3));
        assert!(is_non_protagonist_playable_model(p4));
        assert_eq!(remote_published_model(true, 3, MODEL_PRIMARY), (p3, true));
        assert_eq!(remote_published_model(true, 4, MODEL_PRIMARY), (p4, true));
        assert_eq!(remote_published_model(false, 1, MODEL_PRIMARY), (MODEL_PRIMARY, false));

        // Fallback to catalog still filters out protagonists and placeholder, and fails closed if none valid.
        let catalog = [MODEL_PRIMARY, MODEL_SECONDARY, MODEL_PLACEHOLDER, 0x5555_6666_7777_8888];
        let picked = pick_verified_extra_npc(3, 0, |m| !VERIFIED_EXTRA_NPC_MODELS.contains(&m), &catalog);
        assert_eq!(picked, Some(0x5555_6666_7777_8888));
        assert_eq!(pick_verified_extra_npc(3, 0, |_| false, &catalog), None);
    }

    #[test]
    fn character_swap_policy_blocks_unsafe_local_npc_swaps_for_all_roles() {
        let npc = VERIFIED_EXTRA_NPC_MODELS[0];
        // Extra (ROLE_ANY) uses remote-only NPC rendering; blocks both protagonists and local NPC swaps.
        assert_eq!(
            check_character_swap_policy(true, false, npc),
            Err(SwapDenial::UnsafeLocalNpcSwapDisabled)
        );
        assert_eq!(
            check_character_swap_policy(true, true, MODEL_PRIMARY),
            Err(SwapDenial::ProtagonistReservedForExtra)
        );
        assert_eq!(
            check_character_swap_policy(true, true, MODEL_SECONDARY),
            Err(SwapDenial::ProtagonistReservedForExtra)
        );
        assert_eq!(check_character_swap_policy(true, false, MODEL_PLACEHOLDER), Err(SwapDenial::UnplayableModel));

        // Primary / Secondary keep real protagonist identity and block all local non-protagonist NPC swaps.
        assert_eq!(check_character_swap_policy(false, false, MODEL_PRIMARY), Ok(SwapDecision::AllowNormal));
        assert_eq!(check_character_swap_policy(false, false, MODEL_SECONDARY), Ok(SwapDecision::AllowNormal));
        assert_eq!(
            check_character_swap_policy(false, false, npc),
            Err(SwapDenial::UnsafeLocalNpcSwapDisabled)
        );
        assert_eq!(
            check_character_swap_policy(false, true, npc),
            Err(SwapDenial::UnsafeLocalNpcSwapDisabled)
        );
    }

    #[test]
    fn extra_any_player_never_runs_local_change_player_ped_and_publishes_remote_npc() {
        const ME: Entity = [10, 0];
        let npc_default = fallback_extra_npc_for_peer(3);

        struct ExtraMock {
            current: Entity,
            change_calls: usize,
            spawn_calls: usize,
        }
        impl SwitchWorld for ExtraMock {
            fn can_switch(&self) -> bool { true }
            fn model_number(&mut self, _: u64) -> Option<u32> { Some(42) }
            fn request_model(&mut self, _: u64) -> bool { true }
            fn model_loaded(&mut self, _: u64) -> bool { true }
            fn release_model(&mut self, _: u64, _: bool) {}
            fn spawn_ped(&mut self, _: u32, _: Vec3, _: f32, _: u32) -> Option<(usize, Entity)> {
                self.spawn_calls += 1;
                Some((0x2000, [300, 0]))
            }
            fn change_player_ped(&mut self, new_ped: Entity) -> bool {
                self.change_calls += 1;
                self.current = new_ped;
                true
            }
            fn player_ped(&mut self) -> Option<Entity> { Some(self.current) }
            fn exists(&mut self, _: Entity) -> bool { true }
            fn dead(&mut self, _: Entity) -> bool { false }
            fn coords(&mut self, _: Entity) -> Option<Vec3> { Some([10.0, 20.0, 27.0]) }
            fn park_original(&mut self, _: Entity, _: Vec3) {}
            fn unpark_original(&mut self, _: Entity, _: Vec3) {}
            fn destroy_ped(&mut self, _: usize, _: Entity) {}
        }

        let mut w = ExtraMock { current: ME, change_calls: 0, spawn_calls: 0 };
        let mut sw = LocalRoleSwitch::default();
        let p0 = [10.0, 20.0, 27.0];

        // Refuses ALL local extra NPC targets (extra stays on native protagonist locally).
        assert!(!sw.set_extra_npc_model(Some(MODEL_PRIMARY)));
        assert!(!sw.set_extra_npc_model(Some(MODEL_SECONDARY)));
        assert!(!sw.set_extra_npc_model(Some(MODEL_PLACEHOLDER)));
        assert!(!sw.set_extra_npc_model(Some(npc_default)));
        assert!(!sw.has_extra_npc());
        assert!(!sw.wants_to_switch(true, ROLE_ANY, MODEL_PRIMARY));

        // Stepping repeatedly never spawns a borrowed ped or calls CHANGE_PLAYER_PED.
        for t in [100.0, 125.0, 150.0, 500.0, 2_000.0] {
            assert_eq!(sw.step(&mut w, true, ROLE_ANY, MODEL_PRIMARY, ME, p0, 0.0, false, 0, t), SwitchEvent::Nothing);
        }
        assert_eq!(w.spawn_calls, 0);
        assert_eq!(w.change_calls, 0);
        assert_eq!(w.current, ME);

        // Remote publication emits the deterministic street civilian NPC with outfit cleared,
        // and raises no false role warning.
        let (pub_model, clear_outfit) = remote_published_model(true, 3, MODEL_PRIMARY);
        assert_eq!((pub_model, clear_outfit), (npc_default, true));
        assert!(!role_warning_in_session(
            true,
            ROLE_ANY,
            pub_model,
            &[(ROLE_PRIMARY, MODEL_PRIMARY), (ROLE_SECONDARY, MODEL_SECONDARY)]
        ));
    }

    #[test]
    fn secondary_death_with_revive_active_waits_for_inplace_catch_before_swapping_back() {
        const ORIG: Entity = [10, 0];
        const BORROWED: Entity = [20, 0];

        struct ReviveDeathMock {
            current: Entity,
            dead_borrowed: bool,
            restores: u32,
        }
        impl SwitchWorld for ReviveDeathMock {
            fn can_switch(&self) -> bool { true }
            fn model_number(&mut self, _: u64) -> Option<u32> { Some(42) }
            fn request_model(&mut self, _: u64) -> bool { true }
            fn model_loaded(&mut self, _: u64) -> bool { true }
            fn release_model(&mut self, _: u64, _: bool) {}
            fn spawn_ped(&mut self, _: u32, _: Vec3, _: f32, _: u32) -> Option<(usize, Entity)> { None }
            fn change_player_ped(&mut self, new_ped: Entity) -> bool {
                self.current = new_ped;
                self.restores += 1;
                true
            }
            fn player_ped(&mut self) -> Option<Entity> { Some(self.current) }
            fn exists(&mut self, _: Entity) -> bool { true }
            fn dead(&mut self, id: Entity) -> bool { id == BORROWED && self.dead_borrowed }
            fn coords(&mut self, _: Entity) -> Option<Vec3> { Some([10.0, 20.0, 27.0]) }
            fn park_original(&mut self, _: Entity, _: Vec3) {}
            fn unpark_original(&mut self, _: Entity, _: Vec3) {}
            fn destroy_ped(&mut self, _: usize, _: Entity) {}
        }

        let p0 = [10.0, 20.0, 27.0];
        let mut sw = LocalRoleSwitch {
            state: SwitchState::Active {
                target_role: ROLE_SECONDARY,
                target_model: MODEL_SECONDARY,
                orig_id: ORIG,
                orig_saved: p0,
                borrowed_ped: 0,
                borrowed_id: BORROWED,
                asked: false,
            },
            ..LocalRoleSwitch::default()
        };
        let mut w = ReviveDeathMock { current: BORROWED, dead_borrowed: true, restores: 0 };

        // While revive_active == true, Secondary stays on BORROWED during the grace window so
        // Fight::party_tick catches death in place at 80 ms without flapping to ORIG (0xfbf1)!
        assert_eq!(
            sw.step_with_revive(&mut w, true, ROLE_SECONDARY, MODEL_SECONDARY, BORROWED, p0, 0.0, false, 0, true, 1_000.0),
            SwitchEvent::Nothing
        );
        assert_eq!(
            sw.step_with_revive(&mut w, true, ROLE_SECONDARY, MODEL_SECONDARY, BORROWED, p0, 0.0, false, 0, true, 1_500.0),
            SwitchEvent::Nothing
        );
        assert_eq!(w.restores, 0);

        // If Fight::party_tick catches death and resurrects BORROWED in place, grace clears cleanly!
        w.dead_borrowed = false;
        assert_eq!(
            sw.step_with_revive(&mut w, true, ROLE_SECONDARY, MODEL_SECONDARY, BORROWED, p0, 0.0, false, 0, true, 1_600.0),
            SwitchEvent::Nothing
        );
        assert!(sw.is_active());

        // If a genuine death persists past BORROWED_DEATH_GRACE_MS (e.g. uncatchable/bleed-out),
        // Secondary still restores ORIG cleanly into Respawn state.
        w.dead_borrowed = true;
        assert_eq!(
            sw.step_with_revive(&mut w, true, ROLE_SECONDARY, MODEL_SECONDARY, BORROWED, p0, 0.0, false, 0, true, 5_000.0),
            SwitchEvent::Nothing
        );
        assert_eq!(
            sw.step_with_revive(
                &mut w,
                true,
                ROLE_SECONDARY,
                MODEL_SECONDARY,
                BORROWED,
                p0,
                0.0,
                false,
                0,
                true,
                5_000.0 + BORROWED_DEATH_GRACE_MS,
            ),
            SwitchEvent::Restored { reason: "borrowed ped died", orig_id: ORIG }
        );
        assert_eq!(w.restores, 1);
    }
}
