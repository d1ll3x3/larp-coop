//! Phase 3 party state on the game's side, as pure logic.
//!
//! - [`ClockHold`]: the drift-free server clock. While connected the title's
//!   own clock is stopped (`PAUSE_CLOCK(true, 0)`, which holds in free roam)
//!   and set to the server's `WorldTick` once a second; it runs again
//!   (`PAUSE_CLOCK(false, 0)`) on disconnect.
//! - [`LocalRevive`]: what the local game does about the server's revive
//!   state: a finished revive or a bleed-out brings the local player back
//!   (`NETWORK_RESURRECT_LOCAL_PLAYER`, verified to work in free roam), tried
//!   again every [`RESURRECT_RETRY_MS`] while still dead; the game's own
//!   respawn is never fought. The role switch's 500 ms post-respawn restore
//!   then puts the assigned protagonist back.
//! - [`WantedSync`]: applies the authoritative party wanted level once per
//!   party epoch (raise up to it; clear only when the party cleared) and
//!   tells which epoch was applied, for the next report.

use coop_proto::ReviveKind;

use crate::combat::joaat;
use crate::native::Entity;
use crate::walk::Vec3;

/// Hidden raw-health cushion kept under the visible bar while co-op revive is
/// live: the local ped's most health is raised by this much, a visible `0`
/// is raw [`HEALTH_RESERVE`], and the title's own death (raw `0`) needs a
/// single hit worth more than the whole cushion. Large enough (2,000 HP) that a
/// headshot, a burst, a crash, a fall or an explosion lands in co-op Downed
/// first: the title's death (and its resurrect, which can bring back the
/// default protagonist for a frame or two) never happens.
pub const HEALTH_RESERVE: i32 = 2_000;
/// Raw health held every tick while co-op Downed (visible `0`; never the title's death).
pub const DOWNED_HEALTH_FLOOR: i32 = HEALTH_RESERVE;
/// Raw health held while Downed when the title caps raw ped health at 200 (5% of 200 HP =
/// visually 1-hit remaining sliver on the HUD bar, strictly above 0 so the ped never dies).
pub const UNCUSHIONED_DOWNED_HP: i32 = 10;
/// Distance (m) beside Primary where Secondary respawns after a synchronized Team Wipe.
pub const TEAM_WIPE_REJOIN_BESIDE_M: f32 = 2.2;
/// How long (ms) Secondary watches for Primary's live respawn spot after a Team Wipe.
pub const TEAM_WIPE_REJOIN_WINDOW_MS: f64 = 8_000.0;
/// The largest most-health accepted as a real reading (anything above is a bad read).
pub const MAX_SANE_HEALTH: i32 = 5_000;
/// Visible health after a teammate's revive: this percentage of the visible most.
pub const REVIVED_HEALTH_PCT: i32 = 100;
/// Visible health after bleeding out or a lost session: this percentage of the visible most.
pub const RECOVERED_HEALTH_PCT: i32 = 50;
/// The crouch held while Downed is ordered again this often (ms)...
pub const DOWN_DUCK_EVERY_MS: f64 = 1_500.0;
/// ...each order lasting this long (ms).
pub const DOWN_DUCK_MS: i32 = 2_000;
/// Downed this long without the server ever acknowledging it: back up anyway (ms).
pub const DOWNED_ORPHAN_MS: f64 = 60_000.0;
/// A title death while a teammate could help is undone this soon (ms): long
/// before the title's own wasted screen and hospital respawn (~7.6 s).
pub const CATCH_DEATH_MS: f64 = 80.0;

/// Controls disabled (pad group 0) while Downed: no moving, shooting, entering
/// or switching weapons; the camera stays free so the player can watch the rescue.
pub const DOWNED_CONTROLS: [u32; 18] = [
    joaat("input_attack"),
    joaat("input_attack2"),
    joaat("input_aim"),
    joaat("input_move_lr"),
    joaat("input_move_ud"),
    joaat("input_move_left_only"),
    joaat("input_move_right_only"),
    joaat("input_move_up_only"),
    joaat("input_move_down_only"),
    joaat("input_jump"),
    joaat("input_sprint"),
    joaat("input_enter"),
    joaat("input_melee_attack"),
    joaat("input_select_weapon"),
    joaat("input_cover"),
    joaat("input_reload"),
    joaat("input_veh_accelerate"),
    joaat("input_veh_exit"),
];

/// What [`HealthReserve::step`] asks of the title this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveAction {
    /// Raise `ped`'s most health to `base + HEALTH_RESERVE` and its health by the cushion.
    Apply { ped: Entity, base: i32 },
    /// Give `ped` back its most health `base` and take the cushion off its health.
    Release { ped: Entity, base: i32 },
}

/// The hidden health cushion on the local ped (see [`HEALTH_RESERVE`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HealthReserve {
    on: Option<(Entity, i32)>,
    confirmed: bool,
    rejected: bool,
}

impl HealthReserve {
    /// `(ped, visible most health)` the cushion currently sits on (only once confirmed
    /// accepted by the title: both most health AND raw health above the Downed floor).
    pub fn applied(&self) -> Option<(Entity, i32)> {
        (self.confirmed && !self.rejected).then_some(self.on).flatten()
    }

    /// Whether the cushion was just confirmed on the latest [`HealthReserve::step`].
    pub fn is_confirmed(&self) -> bool {
        self.confirmed && !self.rejected && self.on.is_some()
    }

    /// Whether the title rejected or clamped raising max/raw health above 200, so
    /// uncushioned 1-hit-bar Downed floor ([`uncushioned_downed_floor`]) is active.
    pub fn is_rejected(&self) -> bool {
        self.rejected && self.on.is_some()
    }

    /// The raw Downed floor on `me`, when the cushion is confirmed on it.
    pub fn floor(&self, me: Entity) -> Option<i32> {
        self.applied().filter(|(p, _)| *p == me).map(|_| DOWNED_HEALTH_FLOOR)
    }

    /// The visible `(health, most)` of `me` from its raw reading.
    pub fn visible(&self, me: Entity, raw: i32, max: i32) -> (i32, i32) {
        match self.applied() {
            Some((p, base)) if p == me => ((raw - HEALTH_RESERVE).clamp(0, base), base),
            _ => {
                // While an unconfirmed Apply is still being probed (or was clamped in max only),
                // report the clean pre-cushion base instead of a 2,200 max bar.
                let clean_max = match self.on {
                    Some((p, base)) if p == me && max >= base + HEALTH_RESERVE => base,
                    _ => max,
                };
                (raw.clamp(0, clean_max.max(0)), clean_max.max(0))
            }
        }
    }

    /// Takes over a cushion the caller set itself (after an in-place resurrect).
    ///
    /// Called only after the title already accepted the cushion on this ped, so keeping
    /// `confirmed = true` prevents the next tick (`raw == DOWNED_HEALTH_FLOOR`) from
    /// misreading the downed floor as a title-side raw-health clamp and stripping the cushion.
    pub fn adopt(&mut self, ped: Entity, base: i32) {
        self.on = Some((ped, base));
        self.confirmed = true;
        self.rejected = false;
    }

    /// Forgets the cushion without touching the title (the ped is gone).
    pub fn forget(&mut self) {
        self.on = None;
        self.confirmed = false;
        self.rejected = false;
    }

    /// `want`: co-op revive is live with a teammate around; `me`: the local
    /// ped, `raw`/`max` its health and most health, `dead`: the title says so.
    pub fn step(&mut self, want: bool, me: Entity, raw: i32, max: i32, dead: bool) -> Option<ReserveAction> {
        if let Some((ped, base)) = self.on {
            if ped != me || !want {
                let need_release = !self.rejected || max > base;
                self.forget();
                return need_release.then_some(ReserveAction::Release { ped, base });
            }
            if self.rejected {
                return None;
            }
            if !dead && max >= base + HEALTH_RESERVE && max <= MAX_SANE_HEALTH {
                if self.confirmed || raw > DOWNED_HEALTH_FLOOR {
                    self.confirmed = true;
                    self.rejected = false;
                    return None;
                }
                // The title raised `max` (e.g. 2,200) but clamped `raw` health (e.g. 200 <= floor):
                // never arm `floor` (which would falsely Down a healthy player!), restore `base`
                // max health immediately, and latch `rejected` so in-place death catch handles Downed.
                self.rejected = true;
                self.confirmed = false;
                return Some(ReserveAction::Release { ped, base });
            }
            if !dead && max > 0 && max <= MAX_SANE_HEALTH && max < base + HEALTH_RESERVE {
                if self.confirmed {
                    // The title (a mission, a respawn) put the most health back after accepting the cushion: re-apply once.
                    self.on = Some((me, max));
                    self.confirmed = false;
                    self.rejected = false;
                    return Some(ReserveAction::Apply { ped: me, base: max });
                }
                // The title clamped or rejected raising max health on the tick right after Apply:
                // latch cleanly instead of spin-looping Apply/heal/log at 30 Hz.
                self.rejected = true;
            }
            return None;
        }
        if !want || dead || raw <= 0 || max <= 0 || max > MAX_SANE_HEALTH {
            return None;
        }
        self.on = Some((me, max));
        self.confirmed = false;
        self.rejected = false;
        Some(ReserveAction::Apply { ped: me, base: max })
    }
}

/// Raw health to set when applying the cushion to a ped at `raw` of `base`.
pub fn reserve_applied_health(raw: i32, base: i32) -> i32 {
    (raw.max(1) + HEALTH_RESERVE).min(base + HEALTH_RESERVE)
}

/// Raw health to set when taking the cushion off a ped at `raw` of visible `base`.
pub fn reserve_released_health(raw: i32, base: i32) -> i32 {
    (raw - HEALTH_RESERVE).clamp(1, base.max(1))
}

/// Raw health for a visible percentage of the visible most, with the cushion on.
pub fn raw_for_visible_pct(base: i32, pct: i32, cushioned: bool) -> i32 {
    let visible = (base.max(1) * pct.clamp(1, 100) / 100).max(1);
    if cushioned { visible + HEALTH_RESERVE } else { visible }
}

/// Safe non-lethal 1-hit-remaining Downed floor when the title caps ped health at 200
/// (`10 HP` = 5% of the `0..200` HUD bar, visually a tiny red sliver instead of half-full).
pub fn uncushioned_downed_floor(max: i32) -> i32 {
    if max >= 100 { UNCUSHIONED_DOWNED_HP } else { 2.min(max.max(1)) }
}

/// Respawn spot [`TEAM_WIPE_REJOIN_BESIDE_M`] metres to the right of Primary so Secondary
/// always re-enters the world right beside Primary after a Team Wipe.
pub fn respawn_beside_primary(primary_pos: Vec3, primary_heading: f32) -> Vec3 {
    let (sh, ch) = if primary_heading.is_finite() { primary_heading.sin_cos() } else { (0.0, 1.0) };
    [
        primary_pos[0] + TEAM_WIPE_REJOIN_BESIDE_M * ch,
        primary_pos[1] + TEAM_WIPE_REJOIN_BESIDE_M * sh,
        primary_pos[2] + RESURRECT_Z_OFFSET_M,
    ]
}

/// What the local game says this tick, for [`LocalDowned::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownedInput {
    /// Co-op revive is live (world settled, connected, the server's REVIVE feature).
    pub enabled: bool,
    /// Remote teammates in the session.
    pub partners: usize,
    /// The raw Downed floor ([`HealthReserve::floor`]), when the cushion is on.
    pub floor: Option<i32>,
    /// Raw health now.
    pub raw: i32,
    /// The title says the ped is dead (killed through the hold).
    pub dead: bool,
    /// The server's revive state of the local player.
    pub server: ReviveKind,
    pub now: f64,
}

/// How a Downed player gets back up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GetUp {
    /// Visible health percentage to stand up with.
    pub health_pct: i32,
    /// A teammate's revive (arms the post-revive shield).
    pub revived: bool,
    /// Synchronized team wipe (`ReviveKind::Dead`): arms post-respawn shield and
    /// brings Secondary beside Primary's spawn spot.
    pub team_wipe: bool,
    pub why: &'static str,
}

/// What to do this tick about being Downed (several may be set).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DownedStep {
    /// Just went down: invincible, crouched, the DEAD flag published.
    pub go_down: bool,
    /// Down: clamp health to the floor and disable [`DOWNED_CONTROLS`] this tick.
    pub hold: bool,
    /// Down: crouch again ([`DOWN_DUCK_MS`]).
    pub duck: bool,
    /// Up again.
    pub get_up: Option<GetUp>,
    /// Why, for the log (only on a change).
    pub why: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DownPhase {
    Up,
    Down { since: f64, ducked: f64, acked: bool, dead_seen: Option<f64> },
}

/// The local co-op Downed state: entered before the title's own death (the
/// health floor), so its wasted screen and hospital respawn never run while
/// a teammate can help; left in place by the server's word (a revive, or a
/// bleed-out), never by a fade, a teleport or a hospital.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalDowned {
    phase: DownPhase,
}

impl Default for LocalDowned {
    fn default() -> LocalDowned {
        LocalDowned { phase: DownPhase::Up }
    }
}

impl LocalDowned {
    pub fn is_down(&self) -> bool {
        matches!(self.phase, DownPhase::Down { .. })
    }

    /// Forgets being down without any action (the ped changed or the session ended hard).
    pub fn reset(&mut self) {
        self.phase = DownPhase::Up;
    }

    /// Enters co-op Downed directly after an in-place lethal-hit catch (used even when
    /// the title caps ped health at `200` and rejects the raw `HEALTH_RESERVE` cushion).
    pub fn enter_caught_death(&mut self, now: f64) -> DownedStep {
        self.phase = DownPhase::Down { since: now, ducked: now, acked: false, dead_seen: None };
        DownedStep {
            go_down: true,
            hold: true,
            duck: true,
            get_up: None,
            why: Some("lethal hit caught in place: Downed (waiting for a teammate)"),
        }
    }

    pub fn step(&mut self, i: &DownedInput) -> DownedStep {
        let mut out = DownedStep::default();
        match self.phase {
            DownPhase::Up => {
                let low = i.floor.is_some_and(|f| i.raw <= f);
                if i.enabled && i.partners > 0 && low && !i.dead {
                    self.phase = DownPhase::Down { since: i.now, ducked: i.now, acked: false, dead_seen: None };
                    out.go_down = true;
                    out.hold = true;
                    out.duck = true;
                    out.why = Some("health reached the co-op floor: Downed (waiting for a teammate)");
                }
            }
            DownPhase::Down { since, ducked, acked, dead_seen } => {
                let up = |health_pct: i32, revived: bool, team_wipe: bool, why: &'static str| GetUp { health_pct, revived, team_wipe, why };
                if i.dead {
                    // Killed through the hold (a script): the death fallback takes over.
                    self.phase = DownPhase::Up;
                    out.why = Some("the title killed the Downed player: death fallback takes over");
                    return out;
                }
                let acked = acked || matches!(i.server, ReviveKind::Downed | ReviveKind::Reviving);
                let dead_seen = if i.server == ReviveKind::Dead && acked { Some(dead_seen.unwrap_or(i.now)) } else { None };
                let get_up = if !i.enabled {
                    Some(up(RECOVERED_HEALTH_PCT, false, false, "co-op revive went offline: back up in place"))
                } else if i.partners == 0 {
                    Some(up(RECOVERED_HEALTH_PCT, false, false, "every teammate left: back up in place"))
                } else if acked && i.server == ReviveKind::Alive {
                    Some(up(REVIVED_HEALTH_PCT, true, false, "revived by a teammate: up in place"))
                } else if dead_seen.is_some_and(|t| i.now - t >= RESPAWN_DELAY_MS) {
                    Some(up(REVIVED_HEALTH_PCT, false, true, "team wipe: respawning together"))
                } else if !acked && i.now - since >= DOWNED_ORPHAN_MS {
                    Some(up(RECOVERED_HEALTH_PCT, false, false, "no revive state from the server: back up in place"))
                } else {
                    None
                };
                if let Some(g) = get_up {
                    self.phase = DownPhase::Up;
                    out.get_up = Some(g);
                    out.why = Some(g.why);
                    return out;
                }
                out.hold = true;
                let ducked = if i.now - ducked >= DOWN_DUCK_EVERY_MS {
                    out.duck = true;
                    i.now
                } else {
                    ducked
                };
                self.phase = DownPhase::Down { since, ducked, acked, dead_seen };
            }
        }
        out
    }
}

/// The title's clock is set to the server's this often while held (ms).
pub const CLOCK_SET_MS: f64 = 1_000.0;
/// A bleed-out brings the player back this long after the server said so (ms).
pub const RESPAWN_DELAY_MS: f64 = 500.0;
/// A resurrect that did not take during an engine death-transition frame is retried quickly (ms).
pub const RESURRECT_RETRY_MS: f64 = 1_200.0;
/// Small vertical clearance above ground when placing a resurrected player (m).
pub const RESURRECT_Z_OFFSET_M: f32 = 0.12;
/// Temporary invincibility window after resurrection so lingering hazards cannot re-kill on frame 1 (ms).
pub const POST_REVIVE_SHIELD_MS: f64 = 2_500.0;
/// Dead this long with no word from the server (ms): back anyway, never stuck.
pub const ORPHAN_DEAD_MS: f64 = 60_000.0;
/// The highest level `RAISE_PLAYER_WANTED_LEVEL` takes at once.
pub const MAX_RAISE: u8 = 5;

/// What to do with the title's clock this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClockAction {
    /// `PAUSE_CLOCK(paused, 0)` when `Some`.
    pub pause: Option<bool>,
    /// `SET_CLOCK_TIME(h, m, s, false)` when `Some`.
    pub set: Option<(u8, u8, u8)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClockHold {
    paused: bool,
    set_ms: Option<f64>,
}

impl ClockHold {
    /// `server`: the server clock when held (connected, clock sync on, world valid).
    pub fn step(&mut self, server: Option<(u8, u8, u8)>, now: f64) -> ClockAction {
        match server {
            Some(t) => {
                let pause = (!self.paused).then_some(true);
                self.paused = true;
                let due = pause.is_some() || self.set_ms.is_none_or(|at| now - at >= CLOCK_SET_MS);
                if due {
                    self.set_ms = Some(now);
                }
                ClockAction { pause, set: due.then_some(t) }
            }
            None => {
                let pause = self.paused.then_some(false);
                *self = ClockHold::default();
                ClockAction { pause, set: None }
            }
        }
    }

    pub fn held(&self) -> bool {
        self.paused
    }
}

/// Bring the local player back at `at` facing `heading` (radians).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resurrect {
    pub at: Vec3,
    pub heading: f32,
    pub why: &'static str,
    /// Brought back straight into co-op Downed (health at the floor, no shield).
    pub downed: bool,
}

/// Maximum number of in-place `CATCH_DEATH` resurrections attempted within
/// [`CATCH_DEATH_WINDOW_MS`] so dying inside a burning wreck or continuous lethal hazard
/// cannot spin-loop `ResurrectPed` + `place(..., z+0.12)` and flap `downed <-> alive`.
pub const MAX_CATCH_DEATH_ATTEMPTS: u8 = 2;
/// Rolling window (ms) bounding [`MAX_CATCH_DEATH_ATTEMPTS`].
pub const CATCH_DEATH_WINDOW_MS: f64 = 4_000.0;
/// Continuous alive duration (ms) required to reset the catch-death anti-flap counter.
pub const CATCH_DEATH_STABLE_RESET_MS: f64 = 1_000.0;
/// Maximum duration (ms) to keep publishing `pflag::DEAD` after a title death clears
/// `IsEntityDead` behind a black fade before hospital teleport completes.
pub const RESPAWN_FADE_HOLD_MAX_MS: f64 = 10_000.0;
/// Displacement (m) from the recorded death spot confirming hospital/respawn arrival and
/// releasing [`RespawnFadeLatch`] immediately.
pub const RESPAWN_HOSPITAL_JUMP_M: f32 = 25.0;
/// Horizontal speed ceiling (m/s) below which a crouched, non-ragdolled, non-falling
/// Downed player is treated as involuntary micro-creep rather than explosion knockback.
pub const DOWNED_DRIFT_MAX_SPEED_MS: f32 = 1.2;

/// Returns `true` when horizontal XY velocity should be gently zeroed (preserving live Z
/// gravity) to stop involuntary sliding/crawling while Downed, while leaving legitimate
/// physical impulses (explosion knockback, vehicle hits, ragdoll, falling) untouched.
pub fn should_damp_downed_drift(
    downed: bool,
    in_vehicle: bool,
    ragdoll: bool,
    falling: bool,
    vel_xy: f32,
) -> bool {
    downed
        && !in_vehicle
        && !ragdoll
        && !falling
        && vel_xy.is_finite()
        && vel_xy > 0.05
        && vel_xy < DOWNED_DRIFT_MAX_SPEED_MS
}

/// Keeps `pflag::DEAD` published across the title's hospital-respawn black-fade gap
/// (where the engine clears `IsEntityDead` and restores HP ~1 s BEFORE teleporting the
/// ped to the hospital), preventing false remote `revived in place` followed by a 2 km warp.
///
/// Never arms for healthy players, so legitimate fast-travel, waypoint teleports, and
/// interior fades are completely unaffected.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RespawnFadeLatch {
    dead_seen: bool,
    hold_since_ms: Option<f64>,
    death_pos: Option<Vec3>,
}

impl RespawnFadeLatch {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_holding(&self) -> bool {
        self.hold_since_ms.is_some()
    }

    /// Updates the latch and returns `true` when `pflag::DEAD` (and `health = 0`) should stay
    /// held across an active post-death black fade until hospital arrival or fade-in.
    pub fn step(&mut self, dead: bool, faded_or_loading: bool, pos: Option<Vec3>, now: f64) -> bool {
        let valid_pos = pos.filter(|p| p.iter().all(|c| c.is_finite()));
        if dead {
            self.dead_seen = true;
            self.hold_since_ms = None;
            if valid_pos.is_some() {
                self.death_pos = valid_pos;
            }
            return false;
        }
        if !self.dead_seen {
            return false;
        }
        if let (Some(dp), Some(cur)) = (self.death_pos, valid_pos) {
            let dx = cur[0] - dp[0];
            let dy = cur[1] - dp[1];
            let dz = cur[2] - dp[2];
            if (dx * dx + dy * dy + dz * dz).sqrt() > RESPAWN_HOSPITAL_JUMP_M {
                // Ped arrived at the hospital / distant respawn point: release immediately so
                // remote peers trigger `RecreateFar` cleanly at the new location.
                self.reset();
                return false;
            }
        }
        if !faded_or_loading {
            self.reset();
            return false;
        }
        let since = *self.hold_since_ms.get_or_insert(now);
        if now - since >= RESPAWN_FADE_HOLD_MAX_MS {
            self.reset();
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalRevive {
    server: ReviveKind,
    server_since: f64,
    dead_since: Option<f64>,
    died_at: Option<(Vec3, f32)>,
    tried_ms: Option<f64>,
    shield_until_ms: Option<f64>,
    shield_applied: bool,
    catch_count: u8,
    catch_window_ms: f64,
    alive_since_ms: Option<f64>,
}

impl Default for LocalRevive {
    fn default() -> LocalRevive {
        LocalRevive {
            server: ReviveKind::Alive,
            server_since: 0.0,
            dead_since: None,
            died_at: None,
            tried_ms: None,
            shield_until_ms: None,
            shield_applied: false,
            catch_count: 0,
            catch_window_ms: 0.0,
            alive_since_ms: None,
        }
    }
}

impl LocalRevive {
    /// Whether the 2.5 s post-revive invincibility shield is currently active at `now`.
    pub fn shield_active(&self, now: f64) -> bool {
        self.shield_until_ms.is_some_and(|until| now < until)
    }

    /// Remaining post-revive shield time (ms) at `now`.
    pub fn shield_remaining_ms(&self, now: f64) -> f64 {
        self.shield_until_ms.map_or(0.0, |until| (until - now).max(0.0))
    }

    /// Polls for shield edge transitions (`Some(true)` to enable invincibility,
    /// `Some(false)` when the 2.5 s shield expires and invincibility must be cleared).
    pub fn poll_shield(&mut self, now: f64) -> Option<bool> {
        let want = self.shield_active(now);
        if !want {
            self.shield_until_ms = None;
        }
        if want != self.shield_applied {
            self.shield_applied = want;
            Some(want)
        } else {
            None
        }
    }

    /// Arms the post-revive shield now (a teammate stood the Downed player up in place).
    pub fn arm_shield(&mut self, now: f64) {
        self.shield_until_ms = Some(now + POST_REVIVE_SHIELD_MS);
        self.shield_applied = false;
    }

    /// Resets revive state when revive handling is disabled (e.g. cutscene or disconnect),
    /// returning `true` if an active post-revive shield must be cleared on the ped.
    pub fn disable(&mut self) -> bool {
        let had_shield = self.shield_applied || self.shield_until_ms.is_some();
        *self = LocalRevive::default();
        had_shield
    }

    /// `server`: the server's revive state of the local player; `dead`: the
    /// title says the local ped is dead; `here`: where it is and its heading.
    pub fn step(&mut self, server: ReviveKind, dead: bool, here: Option<(Vec3, f32)>, now: f64) -> Option<Resurrect> {
        self.step_with(server, dead, here, false, now)
    }

    /// As [`LocalRevive::step`]; `catch_death`: a teammate could help, so a
    /// title death is undone within [`CATCH_DEATH_MS`] straight into co-op
    /// Downed (long before the title's own wasted screen and hospital).
    pub fn step_with(&mut self, server: ReviveKind, dead: bool, here: Option<(Vec3, f32)>, catch_death: bool, now: f64) -> Option<Resurrect> {
        let before = self.server;
        if server != self.server {
            self.server = server;
            self.server_since = now;
        }
        if !dead {
            self.dead_since = None;
            self.died_at = None;
            self.tried_ms = None;
            let alive_since = *self.alive_since_ms.get_or_insert(now);
            if now - alive_since >= CATCH_DEATH_STABLE_RESET_MS {
                self.catch_count = 0;
                self.catch_window_ms = 0.0;
            }
            return None;
        }
        self.alive_since_ms = None;
        if self.catch_count > 0 && now - self.catch_window_ms >= CATCH_DEATH_WINDOW_MS {
            self.catch_count = 0;
            self.catch_window_ms = 0.0;
        }
        let since = *self.dead_since.get_or_insert(now);
        if self.died_at.is_none() {
            self.died_at = here;
        }
        if self.tried_ms.is_some_and(|t| now - t < RESURRECT_RETRY_MS) {
            return None;
        }
        let caught = catch_death
            && self.catch_count < MAX_CATCH_DEATH_ATTEMPTS
            && now - since >= CATCH_DEATH_MS;
        let revived = server == ReviveKind::Alive && (matches!(before, ReviveKind::Downed | ReviveKind::Reviving) || self.tried_ms.is_some());
        let bled_out = server == ReviveKind::Dead && now - self.server_since >= RESPAWN_DELAY_MS;
        let orphaned = now - since >= ORPHAN_DEAD_MS;
        let why = if caught {
            "caught a lethal hit: back where they fell, Downed"
        } else if revived {
            "revived by a teammate"
        } else if bled_out {
            "bled out: clean respawn"
        } else if orphaned {
            "no revive state from the server"
        } else {
            return None;
        };
        self.tried_ms = Some(now);
        if caught {
            if self.catch_count == 0 {
                self.catch_window_ms = now;
            }
            self.catch_count = self.catch_count.saturating_add(1);
        } else {
            self.shield_until_ms = Some(now + POST_REVIVE_SHIELD_MS);
            self.shield_applied = false;
        }
        // Revived: right where they lie; a respawn or a caught death: where they died.
        let (at, heading) = if revived && !caught { here.or(self.died_at) } else { self.died_at.or(here) }?;
        Some(Resurrect { at: [at[0], at[1], at[2] + RESURRECT_Z_OFFSET_M], heading, why, downed: caught })
    }
}

/// What to do with the local wanted level for a new party epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WantedAction {
    /// `RAISE_PLAYER_WANTED_LEVEL(ped, level)`.
    Raise(u8),
    /// `CLEAR_PLAYER_WANTED_LEVEL(ped)`.
    Clear,
    /// Lower to a non-zero level: clear, then raise to it.
    Lower(u8),
}

/// Post-clear grace window (ms) during which local wanted level stays cleared
/// even if the engine takes a few frames to finish zeroing `GET_PLAYER_WANTED_LEVEL`.
pub const WANTED_CLEAR_GRACE_MS: f64 = 1_500.0;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WantedSync {
    applied: u16,
    party: Option<u8>,
    clear_until_ms: f64,
}

impl WantedSync {
    /// The party epoch last applied (0: none yet), sent with each report.
    pub fn applied_epoch(&self) -> u16 {
        self.applied
    }

    /// Whether a recent party clear is still settling (keep reporting `0` and
    /// re-clear if the engine has not dropped local stars yet).
    pub fn in_clear_grace(&self, now: f64) -> bool {
        now < self.clear_until_ms
    }

    pub fn reset(&mut self) {
        *self = WantedSync::default();
    }

    /// `party`/`epoch`: the server's word; `local`: the title's level now.
    pub fn step(&mut self, party: u8, epoch: u16, local: u8) -> Option<WantedAction> {
        self.step_at(party, epoch, local, 0.0)
    }

    /// Time-aware step that also arms the post-clear grace window on clear.
    pub fn step_at(&mut self, party: u8, epoch: u16, local: u8, now: f64) -> Option<WantedAction> {
        if epoch == 0 || epoch == self.applied {
            return None;
        }
        self.applied = epoch;
        let before = self.party.replace(party);
        if party > local {
            self.clear_until_ms = 0.0;
            return Some(WantedAction::Raise(party.min(MAX_RAISE)));
        }
        if party == 0 && (before.is_some_and(|b| b > 0) || epoch > 1) {
            self.clear_until_ms = now + WANTED_CLEAR_GRACE_MS;
            if local > 0 {
                return Some(WantedAction::Clear);
            }
            return None;
        }
        let lowered = before.is_some_and(|b| party < b);
        if party < local && lowered {
            return Some(WantedAction::Lower(party.min(MAX_RAISE)));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_is_paused_set_every_second_and_released() {
        let mut c = ClockHold::default();
        assert_eq!(c.step(None, 0.0), ClockAction::default(), "never touched when not held");
        assert_eq!(c.step(Some((14, 30, 0)), 0.0), ClockAction { pause: Some(true), set: Some((14, 30, 0)) });
        assert_eq!(c.step(Some((14, 30, 1)), 500.0), ClockAction::default());
        assert_eq!(c.step(Some((14, 30, 2)), 1_000.0), ClockAction { pause: None, set: Some((14, 30, 2)) });
        assert!(c.held());
        assert_eq!(c.step(None, 1_100.0), ClockAction { pause: Some(false), set: None }, "disconnect: the clock runs again");
        assert_eq!(c.step(None, 1_200.0), ClockAction::default());
        assert!(!c.held());
    }

    #[test]
    fn a_revive_or_a_bleed_out_brings_the_player_back_once_per_try() {
        let here = Some(([1.0, 2.0, 3.0], 0.5));
        let mut r = LocalRevive::default();
        assert_eq!(r.step(ReviveKind::Alive, false, here, 0.0), None);
        // Dies: the server says Downed, then a teammate revives.
        assert_eq!(r.step(ReviveKind::Alive, true, here, 100.0), None);
        assert_eq!(r.step(ReviveKind::Downed, true, here, 200.0), None);
        assert_eq!(r.step(ReviveKind::Reviving, true, here, 1_000.0), None);
        let back = r.step(ReviveKind::Alive, true, Some(([5.0, 5.0, 5.0], 1.0)), 5_000.0).expect("revived");
        assert_eq!((back.at, back.heading), ([5.0, 5.0, 5.0 + RESURRECT_Z_OFFSET_M], 1.0));
        // Still dead during a death-transition frame: retries cleanly at 1,200 ms instead of waiting 5 s.
        assert_eq!(r.step(ReviveKind::Alive, true, here, 6_100.0), None);
        assert_eq!(RESURRECT_RETRY_MS, 1_200.0);
        assert!(r.step(ReviveKind::Alive, true, here, 5_000.0 + RESURRECT_RETRY_MS).is_some(), "tried again at 1.2 s");
        assert_eq!(r.step(ReviveKind::Alive, false, here, 6_500.0), None);

        // Bleeds out: back where they died, RESPAWN_DELAY_MS after the server says Dead.
        let mut r = LocalRevive::default();
        r.step(ReviveKind::Downed, true, Some(([9.0, 9.0, 9.0], 2.0)), 0.0);
        assert_eq!(r.step(ReviveKind::Dead, true, Some(([0.0; 3], 0.0)), 45_000.0), None);
        let back = r.step(ReviveKind::Dead, true, Some(([0.0; 3], 0.0)), 45_000.0 + RESPAWN_DELAY_MS).expect("respawn");
        assert_eq!(back.at, [9.0, 9.0, 9.0 + RESURRECT_Z_OFFSET_M]);

        // The game respawned them itself: nothing to do.
        let mut r = LocalRevive::default();
        r.step(ReviveKind::Downed, true, here, 0.0);
        assert_eq!(r.step(ReviveKind::Downed, false, here, 3_000.0), None);
        assert_eq!(r.step(ReviveKind::Alive, false, here, 3_100.0), None);

        // No word from the server at all: never stuck dead.
        let mut r = LocalRevive::default();
        assert_eq!(r.step(ReviveKind::Alive, true, here, 0.0), None);
        assert!(r.step(ReviveKind::Alive, true, here, ORPHAN_DEAD_MS).is_some());
    }

    #[test]
    fn post_revive_shield_arms_holds_for_two_and_a_half_seconds_and_always_clears() {
        let here = Some(([4.0, 5.0, 6.0], 1.5));
        let mut r = LocalRevive::default();
        assert!(!r.shield_active(0.0));
        assert_eq!(r.poll_shield(0.0), None);

        // Resurrected at t = 2,000 ms: arms 2,500 ms shield.
        r.step(ReviveKind::Downed, true, here, 1_000.0);
        assert!(r.step(ReviveKind::Alive, true, here, 2_000.0).is_some());
        assert!(r.shield_active(2_000.0));
        assert_eq!(r.shield_remaining_ms(2_000.0), POST_REVIVE_SHIELD_MS);
        assert_eq!(r.poll_shield(2_000.0), Some(true));
        // Alive on subsequent ticks while shield holds: stays active without duplicate edges.
        assert_eq!(r.step(ReviveKind::Alive, false, here, 2_100.0), None);
        assert!(r.shield_active(4_499.0));
        assert_eq!(r.poll_shield(3_000.0), None);

        // Expires automatically at t = 2,000 + 2,500 = 4,500 ms.
        assert!(!r.shield_active(2_000.0 + POST_REVIVE_SHIELD_MS));
        assert_eq!(r.poll_shield(2_000.0 + POST_REVIVE_SHIELD_MS), Some(false));
        assert_eq!(r.poll_shield(5_000.0), None);
        assert!(!r.disable(), "already expired: no pending shield cleanup");

        // Disabling mid-shield guarantees an explicit cleanup signal so invincibility never leaks.
        let mut r2 = LocalRevive::default();
        r2.step(ReviveKind::Downed, true, here, 100.0);
        assert!(r2.step(ReviveKind::Alive, true, here, 500.0).is_some());
        assert_eq!(r2.poll_shield(500.0), Some(true));
        assert!(r2.disable(), "active shield must report cleanup required on disable");
        assert!(!r2.shield_active(600.0));
        assert!(!r2.disable());
    }

    #[test]
    fn the_party_wanted_level_is_applied_once_per_epoch() {
        let mut w = WantedSync::default();
        assert_eq!(w.step(0, 0, 2), None, "no word yet");
        // Joining while clean: a party at 0 never clears our own level.
        assert_eq!(w.step(0, 1, 2), None);
        assert_eq!(w.applied_epoch(), 1);
        // The party is raised: so are we (capped at what one raise takes).
        assert_eq!(w.step(3, 2, 0), Some(WantedAction::Raise(3)));
        assert_eq!(w.step(3, 2, 0), None, "once per epoch");
        assert_eq!(w.step(6, 3, 3), Some(WantedAction::Raise(MAX_RAISE)));
        // The party went down (from 6 to 4) while we are higher: lowered with it.
        assert_eq!(w.step(4, 4, 6), Some(WantedAction::Lower(4)));
        // The party cleared: so do we.
        assert_eq!(w.step(0, 5, 2), Some(WantedAction::Clear));
        assert_eq!(w.step(0, 6, 0), None);
        w.reset();
        assert_eq!(w.applied_epoch(), 0);
    }

    #[test]
    fn explicit_clear_wanted_clears_local_stars_and_arms_grace_window() {
        let mut w = WantedSync::default();
        // Server jumps straight to epoch 5, level 0 (explicit Clear Wanted): local 3 stars MUST clear!
        assert_eq!(w.step_at(0, 5, 3, 1_000.0), Some(WantedAction::Clear));
        assert_eq!(w.applied_epoch(), 5);
        assert!(w.in_clear_grace(1_500.0));
        assert!(!w.in_clear_grace(1_000.0 + WANTED_CLEAR_GRACE_MS + 1.0));
        // A later raise clears the grace window immediately.
        assert_eq!(w.step_at(2, 6, 0, 1_200.0), Some(WantedAction::Raise(2)));
        assert!(!w.in_clear_grace(1_250.0));
    }

    const ME: Entity = [7, 1];
    const OTHER: Entity = [9, 2];

    fn downed_in(raw: i32, server: ReviveKind, now: f64) -> DownedInput {
        DownedInput { enabled: true, partners: 1, floor: Some(DOWNED_HEALTH_FLOOR), raw, dead: false, server, now }
    }

    #[test]
    fn the_health_reserve_cushions_the_visible_bar_and_always_comes_off() {
        let mut r = HealthReserve::default();
        assert_eq!(r.step(false, ME, 200, 200, false), None, "solo: no cushion");
        assert_eq!(r.step(true, ME, 0, 200, true), None, "never applied to a dead ped");
        assert_eq!(r.step(true, ME, 150, 200, false), Some(ReserveAction::Apply { ped: ME, base: 200 }));
        assert_eq!(HEALTH_RESERVE, 2_000);
        const { assert!(200 + HEALTH_RESERVE <= MAX_SANE_HEALTH, "a cushioned most health still reads as real") };
        assert_eq!(reserve_applied_health(150, 200), 2_150);
        assert_eq!(reserve_applied_health(200, 200), 200 + HEALTH_RESERVE);
        // Never arms the Downed floor until the next tick confirms `raw > DOWNED_HEALTH_FLOOR`.
        assert_eq!(r.floor(ME), None);
        assert_eq!(r.step(true, ME, 2_150, 2_200, false), None, "confirmed on next tick");
        assert_eq!(r.floor(ME), Some(DOWNED_HEALTH_FLOOR));
        assert_eq!(r.floor(OTHER), None);
        // Visible health maps floor..max onto 0..base (1:1, the HUD and network never see the cushion).
        assert_eq!(r.visible(ME, 2_150, 2_200), (150, 200));
        assert_eq!(r.visible(ME, 2_200, 2_200), (200, 200));
        assert_eq!(r.visible(ME, 60, 2_200), (0, 200), "below the floor still reads 0, never negative");
        // A 1,500 HP burst from full lands inside the cushion: visible 0 (Downed), raw still alive.
        assert_eq!(r.visible(ME, 2_200 - 1_500, 2_200), (0, 200));
        assert_eq!(r.visible(OTHER, 90, 100), (90, 100));
        assert_eq!(r.step(true, ME, 2_150, 2_200, false), None, "steady");
        // The title reset the most health (a mission start): cushion again on top.
        assert_eq!(r.step(true, ME, 180, 180, false), Some(ReserveAction::Apply { ped: ME, base: 180 }));
        // Character switch: the old ped gets its most back, the new one is cushioned next tick.
        assert_eq!(r.step(true, OTHER, 200, 200, false), Some(ReserveAction::Release { ped: ME, base: 180 }));
        assert_eq!(r.applied(), None);
        assert_eq!(r.step(true, OTHER, 200, 200, false), Some(ReserveAction::Apply { ped: OTHER, base: 200 }));
        assert_eq!(r.step(true, OTHER, 2_200, 2_200, false), None, "confirmed cushion");
        assert_eq!(r.step(false, OTHER, 2_200, 2_200, false), Some(ReserveAction::Release { ped: OTHER, base: 200 }));
        assert_eq!(reserve_released_health(2_200, 200), 200);
        assert_eq!(reserve_released_health(100, 200), 1, "released never kills");
        assert_eq!(raw_for_visible_pct(200, 100, true), 200 + HEALTH_RESERVE);
        assert_eq!(raw_for_visible_pct(200, 50, false), 100);
    }

    #[test]
    fn health_reserve_releases_immediately_and_never_false_downs_when_raw_health_is_capped_at_200() {
        let mut r = HealthReserve::default();
        let mut d = LocalDowned::default();
        assert_eq!(r.step(true, ME, 200, 200, false), Some(ReserveAction::Apply { ped: ME, base: 200 }));
        assert_eq!(r.floor(ME), None, "floor must stay None before confirmation");
        // Engine accepts SetPedMaxHealth(2200) but clamps SetEntityHealth(2200) -> raw = 200!
        assert_eq!(r.step(true, ME, 200, 2_200, false), Some(ReserveAction::Release { ped: ME, base: 200 }));
        assert_eq!(r.floor(ME), None);
        assert_eq!(r.applied(), None);
        assert_eq!(r.visible(ME, 200, 200), (200, 200));
        // Healthy player at 200 HP NEVER enters false Downed!
        let step = d.step(&DownedInput {
            enabled: true,
            partners: 1,
            floor: r.floor(ME),
            raw: 200,
            dead: false,
            server: ReviveKind::Alive,
            now: 100.0,
        });
        assert!(!step.go_down && !d.is_down());
        // Steady thereafter with zero spin-looping.
        assert_eq!(r.step(true, ME, 200, 200, false), None);
        // And when a real lethal hit is caught in place, enter_caught_death puts them cleanly into Downed.
        let caught = d.enter_caught_death(250.0);
        assert!(caught.go_down && caught.hold && caught.duck && d.is_down());
    }

    #[test]
    fn health_reserve_never_spin_loops_when_title_clamps_max_health() {
        let mut r = HealthReserve::default();
        assert_eq!(r.step(true, ME, 200, 200, false), Some(ReserveAction::Apply { ped: ME, base: 200 }));
        // If a script clamps max at 200 on the very next tick, latch rejected without re-emitting Apply!
        assert_eq!(r.step(true, ME, 200, 200, false), None);
        assert_eq!(r.step(true, ME, 190, 200, false), None);
        assert_eq!(r.floor(ME), None);
        assert_eq!(r.visible(ME, 190, 200), (190, 200));
        // Releasing a rejected cushion does not subtract the reserve from an uncushioned ped.
        assert_eq!(r.step(false, ME, 190, 200, false), None);
    }

    #[test]
    fn downed_at_the_floor_is_revived_in_place_by_the_servers_word_only() {
        let mut d = LocalDowned::default();
        // Full health with the cushion on: raw base + reserve.
        assert_eq!(d.step(&downed_in(DOWNED_HEALTH_FLOOR + 200, ReviveKind::Alive, 0.0)), DownedStep::default());
        // A lethal hit lands on the cushion: Downed instead of the title's death.
        let s = d.step(&downed_in(DOWNED_HEALTH_FLOOR - 40, ReviveKind::Alive, 100.0));
        assert!(s.go_down && s.hold && s.duck && d.is_down());
        // The server has not heard yet: a stale Alive never stands them up.
        let s = d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Alive, 150.0));
        assert!(s.hold && s.get_up.is_none());
        // Downed, then a teammate kneels: still held, crouch refreshed.
        assert!(d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Downed, 300.0)).get_up.is_none());
        let s = d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Reviving, 100.0 + DOWN_DUCK_EVERY_MS));
        assert!(s.hold && s.duck);
        // 100 %: the server says Alive -> up in place, full health, shield.
        let s = d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Alive, 5_000.0));
        let up = s.get_up.expect("revived");
        assert!(up.revived && up.health_pct == REVIVED_HEALTH_PCT && !d.is_down());
    }

    #[test]
    fn downed_bleeds_out_in_place_and_never_hangs() {
        let mut d = LocalDowned::default();
        d.step(&downed_in(10, ReviveKind::Alive, 0.0));
        d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Downed, 100.0));
        // Once acked by the server, Downed waits indefinitely (even > 5 minutes) while a teammate is alive.
        assert!(d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Downed, 300_000.0)).get_up.is_none());
        assert!(d.is_down());
        // Team wipe (`ReviveKind::Dead`) brings them back together after RESPAWN_DELAY_MS with full health.
        assert!(d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Dead, 305_000.0)).get_up.is_none());
        let up = d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Dead, 305_000.0 + RESPAWN_DELAY_MS)).get_up.expect("team wipe respawn");
        assert!(!up.revived && up.team_wipe && up.health_pct == REVIVED_HEALTH_PCT);

        // Uncushioned 1-hit bar floor is 10 HP (5% of 200-HP bar), never 105 HP (half-full).
        assert_eq!(uncushioned_downed_floor(200), 10);
        assert_eq!(uncushioned_downed_floor(100), 10);
        assert_eq!(uncushioned_downed_floor(50), 2);
        let beside = respawn_beside_primary([10.0, 20.0, 5.0], 0.0);
        assert!((beside[0] - (10.0 + TEAM_WIPE_REJOIN_BESIDE_M)).abs() < 1e-4);
        assert!((beside[1] - 20.0).abs() < 1e-4);

        // A stale Dead from before going down never stands them straight back up.
        let mut d = LocalDowned::default();
        d.step(&downed_in(10, ReviveKind::Dead, 0.0));
        assert!(d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Dead, 2_000.0)).get_up.is_none());

        // The server never answers: up anyway after DOWNED_ORPHAN_MS.
        let mut d = LocalDowned::default();
        d.step(&downed_in(10, ReviveKind::Alive, 0.0));
        assert!(d.step(&downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Alive, DOWNED_ORPHAN_MS)).get_up.is_some());

        // Session lost or every teammate gone while down: up at once.
        let mut d = LocalDowned::default();
        d.step(&downed_in(10, ReviveKind::Alive, 0.0));
        let mut i = downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Downed, 50.0);
        i.enabled = false;
        assert!(d.step(&i).get_up.is_some());
        let mut d = LocalDowned::default();
        d.step(&downed_in(10, ReviveKind::Alive, 0.0));
        let mut i = downed_in(DOWNED_HEALTH_FLOOR, ReviveKind::Downed, 50.0);
        i.partners = 0;
        assert!(d.step(&i).get_up.is_some());

        // Solo, or no cushion: never Downed (the title's own rules).
        let mut d = LocalDowned::default();
        let mut i = downed_in(10, ReviveKind::Alive, 0.0);
        i.partners = 0;
        assert!(!d.step(&i).go_down);
        let mut i = downed_in(10, ReviveKind::Alive, 0.0);
        i.floor = None;
        assert!(!d.step(&i).go_down);
    }

    #[test]
    fn a_title_death_with_a_teammate_around_is_caught_within_400_ms_into_downed() {
        let here = Some(([3.0, 4.0, 5.0], 0.25));
        let mut r = LocalRevive::default();
        // Even in the death camera (no gameplay cam, fading): the catch is not gated on cutscenes.
        assert_eq!(r.step_with(ReviveKind::Alive, true, here, true, 1_000.0), None);
        let back = r.step_with(ReviveKind::Alive, true, here, true, 1_000.0 + CATCH_DEATH_MS).expect("caught");
        assert!(back.downed && CATCH_DEATH_MS <= 400.0);
        assert_eq!(back.at, [3.0, 4.0, 5.0 + RESURRECT_Z_OFFSET_M]);
        assert!(!r.shield_active(1_000.0 + CATCH_DEATH_MS + 100.0), "Downed is invincible itself; no shield edge");
        // Did not take on this frame: tried again quickly, still into Downed.
        assert_eq!(r.step_with(ReviveKind::Downed, true, here, true, 1_000.0 + CATCH_DEATH_MS + 200.0), None);
        assert!(r.step_with(ReviveKind::Downed, true, here, true, 1_000.0 + CATCH_DEATH_MS + RESURRECT_RETRY_MS).is_some_and(|b| b.downed));
        // Without a teammate the old rules hold (the server's word).
        let mut r = LocalRevive::default();
        assert_eq!(r.step_with(ReviveKind::Alive, true, here, false, 1_000.0 + CATCH_DEATH_MS), None);
    }

    #[test]
    fn downed_controls_keep_the_camera_free() {
        assert!(!DOWNED_CONTROLS.contains(&joaat("input_look_lr")));
        assert!(!DOWNED_CONTROLS.contains(&joaat("input_look_ud")));
        assert!(DOWNED_CONTROLS.contains(&joaat("input_move_ud")) && DOWNED_CONTROLS.contains(&joaat("input_attack")));
    }

    #[test]
    fn health_reserve_adopt_keeps_cushion_confirmed_at_downed_floor() {
        let mut r = HealthReserve::default();
        let me: Entity = [0x1111, 1];
        r.adopt(me, 200);
        assert!(r.is_confirmed());
        assert_eq!(r.floor(me), Some(DOWNED_HEALTH_FLOOR));
        // On the very next tick at raw == DOWNED_HEALTH_FLOOR (2000), must NOT falsely reject/release!
        assert_eq!(r.step(true, me, DOWNED_HEALTH_FLOOR, 200 + HEALTH_RESERVE, false), None);
        assert!(r.is_confirmed());
        assert!(!r.is_rejected());
        assert_eq!(r.visible(me, DOWNED_HEALTH_FLOOR, 200 + HEALTH_RESERVE), (0, 200));
    }

    #[test]
    fn catch_death_anti_flap_stops_repeated_resurrects_in_fire_while_allowing_teammate_revive() {
        let here = Some(([10.0, 20.0, 5.0], 0.5));
        let mut r = LocalRevive::default();
        // Attempt 1 at 80 ms succeeds.
        assert!(r.step_with(ReviveKind::Alive, true, here, true, 1_000.0).is_none());
        assert!(r.step_with(ReviveKind::Alive, true, here, true, 1_000.0 + CATCH_DEATH_MS).is_some_and(|b| b.downed));
        // Briefly alive for 50 ms after ResurrectPed, then killed again by burning wreck!
        assert!(r.step_with(ReviveKind::Downed, false, here, true, 1_120.0).is_none());
        assert!(r.step_with(ReviveKind::Downed, true, here, true, 1_150.0).is_none());
        // Attempt 2 succeeds after CATCH_DEATH_MS.
        assert!(r.step_with(ReviveKind::Downed, true, here, true, 1_150.0 + CATCH_DEATH_MS).is_some_and(|b| b.downed));
        // Killed a 3rd time within CATCH_DEATH_WINDOW_MS (4 s): anti-flap halts repeated ResurrectPed nudges!
        assert!(r.step_with(ReviveKind::Downed, false, here, true, 1_260.0).is_none());
        assert!(r.step_with(ReviveKind::Downed, true, here, true, 1_300.0).is_none());
        for step in 0..10 {
            let t = 1_300.0 + CATCH_DEATH_MS + f64::from(step) * 200.0;
            assert_eq!(
                r.step_with(ReviveKind::Downed, true, here, true, t),
                None,
                "fire loop must not flap ResurrectPed beyond MAX_CATCH_DEATH_ATTEMPTS"
            );
        }
        // A real teammate revive (Downed -> Alive) STILL brings the player back cleanly.
        let back = r.step_with(ReviveKind::Alive, true, here, true, 3_500.0).expect("teammate revive still works");
        assert!(!back.downed);
    }

    #[test]
    fn respawn_fade_latch_bridges_hospital_black_screen_without_blocking_healthy_travel() {
        let mut latch = RespawnFadeLatch::default();
        let death_spot = [100.0, 200.0, 15.0];
        let hospital_spot = [100.0 + 2289.2, 200.0, 22.0];

        // 1. Healthy fast-travel / interior black fade NEVER arms the latch.
        assert!(!latch.step(false, true, Some(death_spot), 1_000.0));
        assert!(!latch.is_holding());
        assert!(!latch.step(false, true, Some(hospital_spot), 1_500.0));
        assert!(!latch.is_holding());

        // 2. Real death at +190.723 s, then engine clears IsEntityDead at +194.244 s while screen
        //    is still faded out only 1.4 m from death spot -> latch holds pflag::DEAD!
        assert!(!latch.step(true, false, Some(death_spot), 190_723.0));
        assert!(!latch.step(true, true, Some(death_spot), 193_500.0));
        assert!(
            latch.step(false, true, Some([101.4, 200.0, 15.0]), 194_244.0),
            "must keep DEAD held while black-faded at death spot"
        );
        assert!(latch.is_holding());

        // 3. At +195.343 s engine teleports ped 2289.2 m to hospital -> releases IMMEDIATELY!
        assert!(
            !latch.step(false, true, Some(hospital_spot), 195_343.0),
            "hospital jump > 25 m releases latch immediately for clean RecreateFar"
        );
        assert!(!latch.is_holding());

        // 4. Safety timeout prevents permanent hold if screen stays faded forever.
        assert!(!latch.step(true, true, Some(death_spot), 200_000.0));
        assert!(latch.step(false, true, Some(death_spot), 200_100.0));
        assert!(!latch.step(false, true, Some(death_spot), 200_100.0 + RESPAWN_FADE_HOLD_MAX_MS));
    }

    #[test]
    fn downed_drift_damper_distinguishes_explosion_knockback_from_involuntary_creep() {
        // Involuntary slow creep while Downed on foot -> damp XY!
        assert!(should_damp_downed_drift(true, false, false, false, 0.35));
        assert!(should_damp_downed_drift(true, false, false, false, 0.95));
        // Legitimate explosion knockback / ragdoll / falling / seated -> preserve real physics!
        assert!(!should_damp_downed_drift(true, false, false, false, 4.5));
        assert!(!should_damp_downed_drift(true, false, true, false, 0.5));
        assert!(!should_damp_downed_drift(true, false, false, true, 0.5));
        assert!(!should_damp_downed_drift(true, true, false, false, 0.5));
        // Alive player walking slowly -> untouched!
        assert!(!should_damp_downed_drift(false, false, false, false, 0.5));
        // Practically stopped -> no redundant velocity writes.
        assert!(!should_damp_downed_drift(true, false, false, false, 0.01));
    }

}
