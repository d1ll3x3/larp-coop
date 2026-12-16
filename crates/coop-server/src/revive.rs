//! Server-authoritative 4-state revive with dual-mode activation and hysteresis.
//!
//! ```text
//!   Alive --(DEAD flag)--> Downed --(crouch OR stand still beside)--> Reviving
//!     ^                     |  ^                                         |
//!     |                     |  +----(reviver leaves/dies/disconnects)----+
//!     |      (bleed out)    v                                            |
//!     +----(DEAD cleared)-- Dead               Alive <--(100 %)----------+
//! ```
//!
//! Everything is derived from the players' own `PlayerState`s (the DEAD,
//! CROUCH and IN_VEHICLE flags and positions), so an interrupted revive just
//! falls back to `Downed` (progress pauses briefly, then decays gently while
//! bleeding resumes) and can never soft-lock either player.
//!
//! Two intuitive rescue modes engage automatically:
//! - **Fast revive ([`REVIVE_MS`])**: a living on-foot teammate within
//!   [`REVIVE_RANGE_M`] (sticky up to [`REVIVE_KEEP_RANGE_M`] once active) who
//!   is crouching, with a [`CROUCH_GRACE_MS`] hold so brief crouch-flag
//!   flickers never drop an active rescue.
//! - **Stand-beside auto-revive ([`STAND_REVIVE_MS`])**: a living on-foot
//!   teammate within [`STAND_REVIVE_RANGE_M`] (sticky up to
//!   [`STAND_REVIVE_KEEP_RANGE_M`] once active) who stands nearly still
//!   (`<` [`STAND_STILL_SPEED_MPS`]) beside the downed teammate for at least
//!   [`STAND_STILL_HOLD_MS`]. Crouching at any moment upgrades immediately to
//!   fast-revive speed, and a crouching helper is preferred when two teammates
//!   are nearby.
//!
//! A finished revive holds `Alive` for [`REVIVED_GRACE_MS`] while the target's
//! game resurrects its player (its states still say DEAD for a moment).

use std::collections::BTreeMap;

use coop_proto::ReviveKind;

/// Start range for crouch fast-revive (m).
pub const REVIVE_RANGE_M: f32 = 3.5;
/// Sticky keep range once a crouch fast-revive is active (m), absorbing ragdoll slide.
pub const REVIVE_KEEP_RANGE_M: f32 = 4.5;
/// Start range for stand-beside auto-revive (m).
pub const STAND_REVIVE_RANGE_M: f32 = 2.6;
/// Sticky keep range once a stand-beside auto-revive is active (m).
pub const STAND_REVIVE_KEEP_RANGE_M: f32 = 3.4;
/// Time a crouching teammate needs to bring someone back (ms, 1.0x rate).
pub const REVIVE_MS: f64 = 3_000.0;
/// Time a standing-still teammate needs to bring someone back (ms, ~0.71x rate).
pub const STAND_REVIVE_MS: f64 = 4_200.0;
/// Grace window keeping fast-revive active after a crouch flag flicker (ms).
pub const CROUCH_GRACE_MS: f64 = 650.0;
/// Maximum planar/3D speed counted as standing still beside a downed teammate (m/s).
pub const STAND_STILL_SPEED_MPS: f32 = 0.45;
/// Time a helper must stand nearly still beside a downed teammate to auto-revive (ms).
pub const STAND_STILL_HOLD_MS: f64 = 400.0;
/// Grace delay (ms) after EVERY connected player is downed/dead before triggering
/// a synchronized team wipe (`ReviveKind::Dead` for all players).
pub const TEAM_WIPE_DELAY_MS: f64 = 2_500.0;
/// Brief pause after an interruption before revive progress begins decaying (ms).
pub const DECAY_DELAY_MS: f64 = 350.0;
/// Progress lost per second while nobody revives after [`DECAY_DELAY_MS`] (percent).
pub const DECAY_PCT_PER_S: f64 = 15.0;
/// After a finished revive, DEAD flags are ignored this long (ms).
pub const REVIVED_GRACE_MS: f64 = 3_000.0;
/// Minimum continuous `!dead` duration required in multiplayer before a `Downed` player
/// still at the same spot (`< DOWNED_RESPAWN_JUMP_M`) self-clears back to `Alive` (ms),
/// absorbing transient `ResurrectPed` / explosion-fire flag flickers without flapping.
pub const DOWNED_CLEAR_DEBOUNCE_MS: f64 = 750.0;
/// Longer debounce (ms) while a teammate is actively `Reviving` OR while visible health
/// remains low (`< 50%`), preserving rescue priority over 1-frame engine transitions.
pub const REVIVING_CLEAR_DEBOUNCE_MS: f64 = 1_000.0;
/// Position jump (m) from the downed spot that immediately recognizes a real hospital
/// respawn or legitimate teleport/fast-travel when `!dead` without ever blocking travel.
pub const DOWNED_RESPAWN_JUMP_M: f32 = 15.0;
/// Smooth live progress broadcast step while reviving (percent).
pub const BROADCAST_STEP_PCT: u8 = 2;

/// One connected player as the revive book sees them this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviveInput {
    pub id: u8,
    pub pos: Option<[f32; 3]>,
    pub dead: bool,
    pub crouch: bool,
    pub in_vehicle: bool,
    pub health: u16,
    pub max_health: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviveMode {
    Fast,
    Stand,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Entry {
    state: ReviveKind,
    reviver: u8,
    progress: f64,
    bled_ms: f64,
    grace_ms: f64,
    decay_hold_ms: f64,
    clear_ms: f64,
    downed_pos: Option<[f32; 3]>,
    sent_pct: u8,
}

impl Default for Entry {
    fn default() -> Entry {
        Entry {
            state: ReviveKind::Alive,
            reviver: 0,
            progress: 0.0,
            bled_ms: 0.0,
            grace_ms: 0.0,
            decay_hold_ms: 0.0,
            clear_ms: 0.0,
            downed_pos: None,
            sent_pct: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct HelperTrack {
    last_pos: Option<[f32; 3]>,
    still_ms: f64,
    crouch_grace_ms: f64,
    crouch_active: bool,
}

/// A state change (or a progress step) everyone must hear about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviveUpdate {
    pub player_id: u8,
    pub state: ReviveKind,
    pub reviver_id: u8,
    pub progress_pct: u8,
}

#[derive(Debug, Clone, Default)]
pub struct ReviveBook {
    entries: BTreeMap<u8, Entry>,
    helpers: BTreeMap<u8, HelperTrack>,
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn display_pct(state: ReviveKind, progress: f64) -> u8 {
    let rounded = progress.round().clamp(0.0, 100.0) as u8;
    if state == ReviveKind::Reviving {
        rounded.clamp(1, 99)
    } else {
        rounded
    }
}

impl ReviveBook {
    pub fn state_of(&self, id: u8) -> ReviveKind {
        self.entries.get(&id).map_or(ReviveKind::Alive, |e| e.state)
    }

    /// Every player not alive now, as updates (for a newcomer).
    pub fn snapshot(&self) -> Vec<ReviveUpdate> {
        self.entries
            .iter()
            .filter(|(_, e)| e.state != ReviveKind::Alive)
            .map(|(&id, e)| ReviveUpdate {
                player_id: id,
                state: e.state,
                reviver_id: e.reviver,
                progress_pct: display_pct(e.state, e.progress),
            })
            .collect()
    }

    pub fn forget(&mut self, id: u8) {
        self.entries.remove(&id);
        self.helpers.remove(&id);
    }

    /// One step of `dt_ms` given everyone connected now.
    pub fn step(&mut self, players: &[ReviveInput], dt_ms: f64) -> Vec<ReviveUpdate> {
        let dt_ms = dt_ms.max(0.0);
        self.entries.retain(|id, _| players.iter().any(|p| p.id == *id));
        self.helpers.retain(|id, _| players.iter().any(|p| p.id == *id));
        for p in players {
            self.entries.entry(p.id).or_default();
            self.helpers.entry(p.id).or_default();
        }

        let alive_ids: Vec<u8> = self
            .entries
            .iter()
            .filter(|(_, e)| e.state == ReviveKind::Alive)
            .map(|(id, _)| *id)
            .collect();

        // Pre-pass: update per-helper crouch-grace and stand-still timers deterministically
        // before evaluating targets, independent of input slice ordering.
        for p in players {
            let is_living_on_foot = alive_ids.contains(&p.id) && !p.dead && !p.in_vehicle;
            let (crouch_grace_ms, crouch_active) = if !is_living_on_foot {
                (0.0, false)
            } else if p.crouch {
                (CROUCH_GRACE_MS, true)
            } else {
                let prev_grace = self.helpers.get(&p.id).map_or(0.0, |h| h.crouch_grace_ms);
                let rem = (prev_grace - dt_ms).max(0.0);
                (rem, rem > 0.0)
            };
            let near_downed = is_living_on_foot
                && p.pos.is_some_and(|pos| {
                    players.iter().any(|other| {
                        if other.id == p.id {
                            return false;
                        }
                        let Some(other_entry) = self.entries.get(&other.id) else {
                            return false;
                        };
                        if !matches!(other_entry.state, ReviveKind::Downed | ReviveKind::Reviving) {
                            return false;
                        }
                        let Some(other_pos) = other.pos else {
                            return false;
                        };
                        let active_on_other = other_entry.state == ReviveKind::Reviving && other_entry.reviver == p.id;
                        let limit = if active_on_other {
                            if crouch_active { REVIVE_KEEP_RANGE_M } else { STAND_REVIVE_KEEP_RANGE_M }
                        } else {
                            STAND_REVIVE_RANGE_M
                        };
                        dist(pos, other_pos) <= limit
                    })
                });

            let Some(h) = self.helpers.get_mut(&p.id) else {
                continue;
            };
            if !is_living_on_foot {
                *h = HelperTrack { last_pos: p.pos, ..HelperTrack::default() };
                continue;
            }
            h.crouch_grace_ms = crouch_grace_ms;
            h.crouch_active = crouch_active;
            match (h.last_pos, p.pos) {
                (Some(prev), Some(cur)) => {
                    let speed_mps = if dt_ms > 0.0 {
                        dist(prev, cur) / (dt_ms as f32 / 1000.0)
                    } else {
                        0.0
                    };
                    if near_downed && speed_mps < STAND_STILL_SPEED_MPS {
                        h.still_ms += dt_ms;
                    } else {
                        h.still_ms = 0.0;
                    }
                    h.last_pos = Some(cur);
                }
                (None, Some(cur)) => {
                    h.still_ms = 0.0;
                    h.last_pos = Some(cur);
                }
                (_, None) => {
                    h.still_ms = 0.0;
                    h.last_pos = None;
                }
            }
        }

        let helpers_snap = self.helpers.clone();
        // While ANY connected player is still alive and up, downed teammates wait
        // indefinitely for rescue (never bleed out). Only a full team wipe (zero living
        // players left) transitions everyone to `ReviveKind::Dead` after `TEAM_WIPE_DELAY_MS`.
        let any_living_player = players.iter().any(|p| alive_ids.contains(&p.id) && !p.dead);
        let mut out = Vec::new();
        for p in players {
            let reviver_for = |target: &ReviveInput, current_state: ReviveKind, prefer: u8| -> Option<(u8, ReviveMode)> {
                let target_pos = target.pos?;
                let candidate = |r: &ReviveInput, want_mode: ReviveMode| -> Option<(u8, f32)> {
                    if r.id == target.id || !alive_ids.contains(&r.id) || r.dead || r.in_vehicle {
                        return None;
                    }
                    let r_pos = r.pos?;
                    let h = helpers_snap.get(&r.id)?;
                    let d = dist(r_pos, target_pos);
                    let is_active_reviver = current_state == ReviveKind::Reviving && r.id == prefer;
                    match want_mode {
                        ReviveMode::Fast => {
                            let max_d = if is_active_reviver { REVIVE_KEEP_RANGE_M } else { REVIVE_RANGE_M };
                            (h.crouch_active && d <= max_d).then_some((r.id, d))
                        }
                        ReviveMode::Stand => {
                            let max_d = if is_active_reviver { STAND_REVIVE_KEEP_RANGE_M } else { STAND_REVIVE_RANGE_M };
                            (!h.crouch_active && h.still_ms >= STAND_STILL_HOLD_MS && d <= max_d).then_some((r.id, d))
                        }
                    }
                };
                let pick_tier = |mode: ReviveMode| -> Option<(u8, ReviveMode)> {
                    if prefer != 0
                        && let Some((id, _)) = players.iter().find(|r| r.id == prefer).and_then(|r| candidate(r, mode))
                    {
                        return Some((id, mode));
                    }
                    players
                        .iter()
                        .filter_map(|r| candidate(r, mode))
                        .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
                        .map(|(id, _)| (id, mode))
                };
                // Always prefer a crouching teammate over a standing-still teammate.
                pick_tier(ReviveMode::Fast).or_else(|| pick_tier(ReviveMode::Stand))
            };

            let Some(e) = self.entries.get_mut(&p.id) else {
                continue;
            };
            let before = *e;
            let mut completed_revive = false;
            e.grace_ms = (e.grace_ms - dt_ms).max(0.0);
            match e.state {
                ReviveKind::Alive => {
                    if p.dead && e.grace_ms <= 0.0 {
                        *e = Entry { state: ReviveKind::Downed, downed_pos: p.pos, ..Entry::default() };
                    }
                }
                ReviveKind::Downed | ReviveKind::Reviving => {
                    let respawn_jump = !p.dead
                        && e.downed_pos.zip(p.pos).is_some_and(|(a, b)| dist(a, b) >= DOWNED_RESPAWN_JUMP_M);
                    let solo_clear = !p.dead && players.len() <= 1;
                    let low_health = p.max_health > 0 && u32::from(p.health) * 2 < u32::from(p.max_health);
                    let debounce_ms = if e.state == ReviveKind::Reviving || low_health {
                        REVIVING_CLEAR_DEBOUNCE_MS
                    } else {
                        DOWNED_CLEAR_DEBOUNCE_MS
                    };
                    if !p.dead {
                        e.clear_ms += dt_ms;
                    } else {
                        e.clear_ms = 0.0;
                    }
                    if respawn_jump || solo_clear || (!p.dead && e.clear_ms >= debounce_ms) {
                        // Real hospital respawn/teleport, solo self-recovery, or sustained in-place
                        // recovery: return to Alive honestly at 0% (NEVER fake 100%!).
                        *e = Entry::default();
                    } else {
                        match reviver_for(p, e.state, e.reviver) {
                            Some((r, mode)) => {
                                e.state = ReviveKind::Reviving;
                                e.reviver = r;
                                e.decay_hold_ms = DECAY_DELAY_MS;
                                let duration_ms = match mode {
                                    ReviveMode::Fast => REVIVE_MS,
                                    ReviveMode::Stand => STAND_REVIVE_MS,
                                };
                                e.progress = (e.progress + dt_ms / duration_ms * 100.0).min(100.0);
                                if e.progress + 1e-9 >= 100.0 {
                                    completed_revive = true;
                                    *e = Entry { grace_ms: REVIVED_GRACE_MS, sent_pct: 100, ..Entry::default() };
                                }
                            }
                            None => {
                                e.state = ReviveKind::Downed;
                                e.reviver = 0;
                                let decay_dt_ms = if e.decay_hold_ms >= dt_ms {
                                    e.decay_hold_ms -= dt_ms;
                                    0.0
                                } else {
                                    let rem = dt_ms - e.decay_hold_ms;
                                    e.decay_hold_ms = 0.0;
                                    rem
                                };
                                if decay_dt_ms > 0.0 {
                                    e.progress = (e.progress - decay_dt_ms / 1000.0 * DECAY_PCT_PER_S).max(0.0);
                                }
                                if any_living_player {
                                    // Infinite wait while any teammate is still alive.
                                    e.bled_ms = 0.0;
                                } else {
                                    // Team wipe (or solo player): settle briefly, then mark Dead together.
                                    e.bled_ms += dt_ms;
                                    if e.bled_ms >= TEAM_WIPE_DELAY_MS {
                                        *e = Entry { state: ReviveKind::Dead, ..Entry::default() };
                                    }
                                }
                            }
                        }
                    }
                }
                ReviveKind::Dead => {
                    if !p.dead {
                        *e = Entry::default();
                    }
                }
            }
            let pct = display_pct(e.state, e.progress);
            let changed = e.state != before.state || e.reviver != before.reviver;
            let stepped = e.state == ReviveKind::Reviving && pct.abs_diff(e.sent_pct) >= BROADCAST_STEP_PCT;
            if changed || stepped {
                e.sent_pct = pct;
                let shown = if completed_revive { 100 } else { pct };
                out.push(ReviveUpdate { player_id: p.id, state: e.state, reviver_id: e.reviver, progress_pct: shown });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(id: u8, x: f32, dead: bool, crouch: bool) -> ReviveInput {
        ReviveInput {
            id,
            pos: Some([x, 0.0, 0.0]),
            dead,
            crouch,
            in_vehicle: false,
            health: if dead { 0 } else { 100 },
            max_health: 100,
        }
    }

    fn run(book: &mut ReviveBook, players: &[ReviveInput], ms: f64) -> Vec<ReviveUpdate> {
        let mut all = Vec::new();
        let mut t = 0.0;
        while t < ms {
            all.extend(book.step(players, 100.0));
            t += 100.0;
        }
        all
    }

    #[test]
    fn a_kneeling_teammate_revives_a_downed_player_in_three_seconds_with_smooth_steps() {
        let mut b = ReviveBook::default();
        b.step(&[p(1, 0.0, false, false), p(2, 1.0, false, false)], 100.0);
        let ups = b.step(&[p(1, 0.0, true, false), p(2, 1.0, false, false)], 100.0);
        assert_eq!(ups, vec![ReviveUpdate { player_id: 1, state: ReviveKind::Downed, reviver_id: 0, progress_pct: 0 }]);

        // Frame 1 of crouching immediately emits Reviving with progress >= 1% even on tiny dt.
        let first = b.step(&[p(1, 0.0, true, false), p(2, 1.0, false, true)], 10.0);
        assert_eq!(first, vec![ReviveUpdate { player_id: 1, state: ReviveKind::Reviving, reviver_id: 2, progress_pct: 1 }]);

        let ups = run(&mut b, &[p(1, 0.0, true, false), p(2, 1.0, false, true)], 1_900.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);
        // Smooth 2% broadcasts produce fine-grained updates.
        assert!(ups.len() >= 18, "expected smooth 2% progress updates, got {}", ups.len());
        for pair in ups.windows(2) {
            assert!(pair[1].progress_pct >= pair[0].progress_pct);
            assert!(pair[1].progress_pct - pair[0].progress_pct <= 4);
        }

        let ups = run(&mut b, &[p(1, 0.0, true, false), p(2, 1.0, false, true)], 1_200.0);
        let last = ups.last().unwrap();
        assert_eq!((last.state, last.progress_pct), (ReviveKind::Alive, 100));
        // Still DEAD in its states for a moment: the grace keeps it Alive.
        assert!(run(&mut b, &[p(1, 0.0, true, false), p(2, 1.0, false, false)], 1_000.0).is_empty());
        assert_eq!(b.state_of(1), ReviveKind::Alive);
    }

    #[test]
    fn crouch_grace_absorbs_flag_flickers_without_dropping_fast_revive() {
        let mut b = ReviveBook::default();
        b.step(&[p(1, 0.0, true, false), p(2, 3.0, false, false)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // Start fast revive at 3.0 m (inside 3.5 m crouch range, outside 2.6 m stand range).
        let ups = b.step(&[p(1, 0.0, true, false), p(2, 3.0, false, true)], 100.0);
        assert_eq!(ups[0].state, ReviveKind::Reviving);

        // Crouch flag flickers false for 600 ms (< 650 ms CROUCH_GRACE_MS): never drops to Downed!
        let flicker_ups = run(&mut b, &[p(1, 0.0, true, false), p(2, 3.0, false, false)], 600.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);
        assert!(flicker_ups.iter().all(|u| u.state == ReviveKind::Reviving));

        // Re-assert crouch before 650 ms expires and finish right on the 3,000 ms fast schedule.
        let rest = run(&mut b, &[p(1, 0.0, true, false), p(2, 3.0, false, true)], 2_300.0);
        assert_eq!(rest.last().unwrap().state, ReviveKind::Alive);
        assert_eq!(b.state_of(1), ReviveKind::Alive);
    }

    #[test]
    fn stand_still_beside_downed_teammate_auto_revives_and_upgrades_on_crouch() {
        let mut b = ReviveBook::default();
        // Player 1 goes down while Player 2 is far away.
        b.step(&[p(1, 0.0, true, false), p(2, 10.0, false, false)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // Player 2 runs up to 2.2 m (<= 2.6 m) without crouching: arrival tick is moving fast (80 m/s).
        b.step(&[p(1, 0.0, true, false), p(2, 2.2, false, false)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // Standing still for 300 ms (< 400 ms threshold): not yet reviving.
        assert!(run(&mut b, &[p(1, 0.0, true, false), p(2, 2.2, false, false)], 300.0).is_empty());
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // At 400 ms standing still, auto-revive engages with immediate >= 1% HUD feedback!
        let ups = b.step(&[p(1, 0.0, true, false), p(2, 2.2, false, false)], 100.0);
        assert_eq!(ups.len(), 1);
        assert_eq!(ups[0].state, ReviveKind::Reviving);
        assert_eq!(ups[0].reviver_id, 2);
        assert!(ups[0].progress_pct >= 1);

        // Complete the remaining 4,100 ms at stand-beside pace (4,200 ms total) without ever crouching.
        let ups = run(&mut b, &[p(1, 0.0, true, false), p(2, 2.2, false, false)], 4_100.0);
        assert_eq!(ups.last().unwrap(), &ReviveUpdate { player_id: 1, state: ReviveKind::Alive, reviver_id: 0, progress_pct: 100 });

        // Second scenario: stand-revive prefers a crouching teammate and upgrades speed immediately.
        let mut b2 = ReviveBook::default();
        b2.step(&[p(1, 0.0, true, false), p(2, 2.0, false, false), p(3, 3.2, false, false)], 100.0);
        run(&mut b2, &[p(1, 0.0, true, false), p(2, 2.0, false, false), p(3, 3.2, false, false)], 400.0);
        assert_eq!(b2.state_of(1), ReviveKind::Reviving);
        assert_eq!(b2.snapshot()[0].reviver_id, 2);
        // Player 3 crouches at 3.2 m: immediately preferred over standing Player 2!
        let ups = b2.step(&[p(1, 0.0, true, false), p(2, 2.0, false, false), p(3, 3.2, false, true)], 100.0);
        assert_eq!(ups[0].reviver_id, 3);
        assert_eq!(ups[0].state, ReviveKind::Reviving);
    }

    #[test]
    fn sticky_range_hysteresis_keeps_active_revive_through_ragdoll_slide() {
        let mut b = ReviveBook::default();
        b.step(&[p(1, 0.0, true, false), p(2, 3.8, false, true)], 100.0);
        // 3.8 m > REVIVE_RANGE_M (3.5 m): cannot START a crouch revive from 3.8 m.
        b.step(&[p(1, 0.0, true, false), p(2, 3.8, false, true)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // Step inside 3.4 m (<= 3.5 m): revive starts.
        b.step(&[p(1, 0.0, true, false), p(2, 3.4, false, true)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);

        // Ragdoll slides downed player to -1.0 (distance 4.4 m <= 4.5 m REVIVE_KEEP_RANGE_M): stays Reviving!
        run(&mut b, &[p(1, -1.0, true, false), p(2, 3.4, false, true)], 1_000.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);

        // Beyond 4.5 m (distance 4.7 m): drops cleanly back to Downed.
        let ups = b.step(&[p(1, -1.3, true, false), p(2, 3.4, false, true)], 100.0);
        assert_eq!(ups[0].state, ReviveKind::Downed);

        // Same sticky hysteresis for stand-beside mode (2.6 m start -> 3.4 m keep).
        let mut bs = ReviveBook::default();
        bs.step(&[p(1, 0.0, true, false), p(2, 2.5, false, false)], 100.0);
        run(&mut bs, &[p(1, 0.0, true, false), p(2, 2.5, false, false)], 400.0);
        assert_eq!(bs.state_of(1), ReviveKind::Reviving);
        // Downed ragdoll slides to -0.8 (distance 3.3 m > 2.6 m start, <= 3.4 m keep): stays Reviving!
        run(&mut bs, &[p(1, -0.8, true, false), p(2, 2.5, false, false)], 1_000.0);
        assert_eq!(bs.state_of(1), ReviveKind::Reviving);
    }

    #[test]
    fn interrupted_revive_pauses_decay_for_350ms_then_decays_gently_and_never_soft_locks() {
        let mut b = ReviveBook::default();
        b.step(&[p(1, 0.0, true, false), p(2, 1.0, false, true)], 100.0);
        run(&mut b, &[p(1, 0.0, true, false), p(2, 1.0, false, true)], 1_500.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);
        assert_eq!(b.snapshot()[0].progress_pct, 50);

        // Reviver sprints out of range: falls back to Downed, holding 50% during the 350 ms pause.
        let ups = b.step(&[p(1, 0.0, true, false), p(2, 10.0, false, false)], 300.0);
        assert_eq!(ups[0].state, ReviveKind::Downed);
        assert_eq!(ups[0].progress_pct, 50);

        // After 1,050 ms more (total 1,350 ms away -> 350 ms hold + 1,000 ms decay at 15%/s), progress is 35%.
        b.step(&[p(1, 0.0, true, false), p(2, 10.0, false, false)], 1_050.0);
        assert_eq!(b.snapshot()[0].progress_pct, 35);

        // The reviver disconnects mid-revive: still Downed, never stuck.
        b.step(&[p(1, 0.0, true, false), p(2, 1.0, false, true)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);
        let ups = b.step(&[p(1, 0.0, true, false)], 100.0);
        assert_eq!(ups[0].state, ReviveKind::Downed);
        // The game respawns them itself: Alive.
        let ups = b.step(&[p(1, 0.0, false, false)], 100.0);
        assert_eq!(ups[0].state, ReviveKind::Alive);
        // A dead reviver cannot revive; nor one in a vehicle.
        b.step(&[p(1, 0.0, true, false), p(2, 1.0, true, true)], 100.0);
        b.step(&[p(1, 0.0, true, false), p(2, 1.0, true, true)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);
        let mut seated = p(3, 1.0, false, true);
        seated.in_vehicle = true;
        b.step(&[p(1, 0.0, true, false), seated], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);
    }

    #[test]
    fn downed_player_waits_indefinitely_while_teammate_is_alive_and_wipes_when_all_down() {
        let mut b = ReviveBook::default();
        // Player 1 goes down while Player 2 is alive across the map.
        b.step(&[p(1, 0.0, false, false), p(2, 500.0, false, false)], 100.0);
        b.step(&[p(1, 0.0, true, false), p(2, 500.0, false, false)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // Even after 5 full minutes (300,000 ms >> old 45 s bleed-out), Player 1 stays Downed!
        let wait = run(&mut b, &[p(1, 0.0, true, false), p(2, 500.0, false, false)], 300_000.0);
        assert!(wait.is_empty(), "downed player must never bleed out while a teammate is alive");
        assert_eq!(b.state_of(1), ReviveKind::Downed);

        // Player 2 also goes down -> Team Wipe! Both transition to Dead after TEAM_WIPE_DELAY_MS.
        let down2 = b.step(&[p(1, 0.0, true, false), p(2, 500.0, true, false)], 100.0);
        assert_eq!(down2, vec![ReviveUpdate { player_id: 2, state: ReviveKind::Downed, reviver_id: 0, progress_pct: 0 }]);
        let wipe = run(&mut b, &[p(1, 0.0, true, false), p(2, 500.0, true, false)], TEAM_WIPE_DELAY_MS + 200.0);
        assert!(wipe.iter().any(|u| u.player_id == 1 && u.state == ReviveKind::Dead));
        assert!(wipe.iter().any(|u| u.player_id == 2 && u.state == ReviveKind::Dead));
        assert_eq!((b.state_of(1), b.state_of(2)), (ReviveKind::Dead, ReviveKind::Dead));
    }

    #[test]
    fn bleeding_out_ends_dead_until_the_respawn() {
        let mut b = ReviveBook::default();
        let ups = run(&mut b, &[p(1, 0.0, true, false)], TEAM_WIPE_DELAY_MS + 200.0);
        assert_eq!(ups.last().unwrap().state, ReviveKind::Dead);
        assert_eq!(b.state_of(1), ReviveKind::Dead);
        assert_eq!(b.snapshot().len(), 1);
        // A kneeling teammate cannot bring back the dead.
        b.step(&[p(1, 0.0, true, false), p(2, 1.0, false, true)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Dead);
        let ups = b.step(&[p(1, 0.0, false, false), p(2, 1.0, false, true)], 100.0);
        assert_eq!(ups[0].state, ReviveKind::Alive);
        assert!(b.snapshot().is_empty());
    }

    #[test]
    fn dead_flag_flicker_burst_never_flaps_downed_or_emits_fake_100_while_hospital_jump_clears_immediately() {
        // 1. Reproduces incident-2248 S1940..S1959 & S2233..S2241: 10 rapid `!dead` flickers
        //    (e.g. `ResurrectPed` in fire/blast) while downed at the same spot MUST stay Downed/Reviving
        //    with ZERO spurious `Alive` flips and ZERO fake `100%`!
        let mut b = ReviveBook::default();
        b.step(&[p(1, 0.0, false, false), p(2, 1.4, false, false)], 100.0);
        let init = b.step(&[p(1, 0.0, true, false), p(2, 1.4, false, false)], 100.0);
        assert_eq!(init, vec![ReviveUpdate { player_id: 1, state: ReviveKind::Downed, reviver_id: 0, progress_pct: 0 }]);

        // Teammate #2 crouches at 1.4 m to rescue #1: enters Reviving.
        let start = b.step(&[p(1, 0.0, true, false), p(2, 1.4, false, true)], 100.0);
        assert_eq!(start[0].state, ReviveKind::Reviving);

        // 10 flickers of `!dead` (100 ms each) interleaved with `dead` over 3 s at same spot:
        // rescue priority MUST keep progressing cleanly without ANY fake `Alive(100%)`!
        let mut alive_flips = 0usize;
        for cycle in 0..5 {
            let mut flicker = p(1, 0.2, false, false);
            flicker.health = 10; // still at downed floor
            let u1 = b.step(&[flicker, p(2, 1.4, false, true)], 100.0);
            let u2 = b.step(&[p(1, 0.2, true, false), p(2, 1.4, false, true)], 100.0);
            for u in u1.into_iter().chain(u2) {
                if u.state == ReviveKind::Alive {
                    alive_flips += 1;
                }
            }
            assert_eq!(b.state_of(1), ReviveKind::Reviving, "cycle {cycle}: flicker must never drop Reviving");
        }
        assert_eq!(alive_flips, 0, "flickers must produce 0 premature Alive flips");

        // 2. Real hospital respawn (`2,289.2 m` jump while `!dead`, incident-2248 +195.343s):
        //    clears immediately to Alive with HONEST 0% (never fake 100%, never blocks travel!).
        let hosp = b.step(&[p(1, 2_289.2, false, false), p(2, 1.4, false, true)], 100.0);
        assert_eq!(
            hosp,
            vec![ReviveUpdate { player_id: 1, state: ReviveKind::Alive, reviver_id: 0, progress_pct: 0 }],
            "hospital respawn jump must clear immediately with 0% (never fake 100%)"
        );
        assert_eq!(b.state_of(1), ReviveKind::Alive);

        // 3. Sustained in-place self-recovery (`>= REVIVING_CLEAR_DEBOUNCE_MS`) with restored health
        //    also clears honestly at 0% (never fake 100%).
        b.step(&[p(1, 0.0, true, false), p(2, 1.4, false, true)], 100.0);
        b.step(&[p(1, 0.0, true, false), p(2, 1.4, false, true)], 100.0);
        assert_eq!(b.state_of(1), ReviveKind::Reviving);
        let cleared = run(&mut b, &[p(1, 0.0, false, false), p(2, 10.0, false, false)], REVIVING_CLEAR_DEBOUNCE_MS + 100.0);
        assert_eq!(
            cleared.last().copied(),
            Some(ReviveUpdate { player_id: 1, state: ReviveKind::Alive, reviver_id: 0, progress_pct: 0 })
        );
    }
}
