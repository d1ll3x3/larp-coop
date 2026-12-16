//! Evidence collected from the client and server, independent of scripted inputs.
use super::*;
use anyhow::ensure;

/// Case-insensitive Jenkins one-at-a-time hash matching the game engine's scenario hashes.
pub(super) const fn joaat(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut h: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// Verified in-place scenario hash (`WORLD_HUMAN_SMOKING`) playable on any open flat ground.
pub(super) const SCENARIO_SMOKING_HASH: u32 = joaat("world_human_smoking");

/// Phase bitmask recorded by `movement-matrix` as each deterministic maneuver runs live.
pub(super) mod matrix_phase {
    pub const SPRINT: u8 = 1 << 0;
    pub const COAST_AND_PAUSE: u8 = 1 << 1;
    pub const SLOW_AND_TURN: u8 = 1 << 2;
    pub const CROUCH: u8 = 1 << 3;
    pub const JUMP: u8 = 1 << 4;
    pub const SCENARIO: u8 = 1 << 5;
    pub const VEHICLE_EXIT: u8 = 1 << 6;
    pub const ALL: u8 = SPRINT | COAST_AND_PAUSE | SLOW_AND_TURN | CROUCH | JUMP | SCENARIO | VEHICLE_EXIT;
}

/// Pure single-tick sample produced for the `movement-matrix` scenario.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MovementSample {
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub move_speed: f32,
    pub heading: f32,
    pub flags: u16,
    pub scenario_hash: u32,
    pub drop_player_state: bool,
    pub want_vehicle_register: bool,
    pub in_vehicle: bool,
    pub car_pos: [f32; 3],
    pub car_heading: f32,
    pub phase_bit: u8,
    pub vehicle_exited: bool,
}

/// Re-anchor `movement-matrix` on the first live `--follow-ipc` sample and whenever the
/// live host relocates more than `12.0 m` away, preserving a rock-steady maneuver frame
/// across small camera turns or sidesteps.
pub(super) fn update_matrix_follow_anchor(
    already_followed: bool,
    origin: &mut [f32; 3],
    fwd: &mut [f32; 2],
    right: &mut [f32; 2],
    host_pos: [f32; 3],
    host_heading: f32,
) -> bool {
    let moved = (host_pos[0] - origin[0]).hypot(host_pos[1] - origin[1]);
    if !already_followed || moved > 12.0 {
        *origin = host_pos;
        if host_heading.is_finite() {
            let (sh, ch) = host_heading.sin_cos();
            *fwd = [-sh, ch];
            *right = [ch, sh];
        }
        return true;
    }
    false
}

fn heading_of(dir: [f32; 2]) -> f32 {
    (-dir[0]).atan2(dir[1]).rem_euclid(std::f32::consts::TAU)
}

fn rel_pos(origin: [f32; 3], fwd: [f32; 2], right: [f32; 2], f: f32, r: f32, dz: f32) -> [f32; 3] {
    [
        origin[0] + fwd[0] * f + right[0] * r,
        origin[1] + fwd[1] * f + right[1] * r,
        origin[2] + dz,
    ]
}

fn rel_vel(fwd: [f32; 2], right: [f32; 2], vf: f32, vr: f32, vz: f32) -> [f32; 3] {
    [fwd[0] * vf + right[0] * vr, fwd[1] * vf + right[1] * vr, vz]
}

/// Deterministic on-foot visual-matrix choreography (`0..34+ s`) using only
/// existing `pflag` bits, verified in-place scenario hash, real `PlayerState`
/// drop windows (`COAST_MS` coast expiry & `> 1.6 m` scenario approach gap),
/// and unarmed parked vehicle exit with zero vertical snap.
///
/// Geometry-dependent actions (physical stairs/railings, physical ladders, open water)
/// are intentionally NOT fabricated on flat ground and must be verified with real world geometry.
pub(super) fn movement_matrix_sample(
    t: f32,
    origin: [f32; 3],
    fwd: [f32; 2],
    right: [f32; 2],
    veh_net_id: u32,
) -> MovementSample {
    let h_right = heading_of(right);
    let h_left = heading_of([-right[0], -right[1]]);
    let h_face_player = heading_of([-fwd[0], -fwd[1]]);
    // Keep parked vehicle on the same flat ground plane (dz = 0.0) so enter/exit has zero vertical snap.
    let car_pos = rel_pos(origin, fwd, right, 6.0, 2.8, 0.0);
    let car_heading = h_left;

    let mut f = 4.5_f32;
    let r: f32;
    let mut vf = 0.0_f32;
    let mut vr = 0.0_f32;
    let mut vz = 0.0_f32;
    let heading: f32;
    let mut flags: u16 = 0;
    let mut scenario_hash: u32 = 0;
    let mut drop_player_state = false;
    let mut want_vehicle_register = false;
    let mut in_vehicle = false;
    let phase_bit: u8;
    let mut vehicle_exited = false;

    if t < 5.0 {
        // Phase 1 (0.00..5.00 s): straight 5 s sprint right across camera frustum at 5.6 m/s (> run_ms 4.2 m/s).
        r = -14.0 + 5.6 * t;
        vr = 5.6;
        heading = h_right;
        flags = pflag::SPRINT;
        phase_bit = matrix_phase::SPRINT;
    } else if t < 6.0 {
        // Phase 2a (5.00..6.00 s): real 1.0 s PlayerState packet-drop outage (`local.valid = 0`).
        // Receiver coasts COAST_MS = 250 ms (+1.40 m -> r ≈ +15.40), then clears vel/move_speed to 0
        // while preserving pflag::SPRINT for ~750 ms (exercises interp.rs + DLL B1-1 end-to-end).
        r = 15.4;
        heading = h_right;
        flags = pflag::SPRINT;
        drop_player_state = true;
        phase_bit = matrix_phase::COAST_AND_PAUSE;
    } else if t < 6.9 {
        // Phase 2b (6.00..6.90 s): resume at exact end-of-coast spot (+15.40) into PAUSED (900 ms).
        r = 15.4;
        heading = h_right;
        flags = pflag::PAUSED;
        phase_bit = matrix_phase::COAST_AND_PAUSE;
    } else if t < 7.8 {
        // Phase 2c (6.90..7.80 s): unpaused resume + clean 90-degree standing turn (900 ms).
        r = 15.4;
        heading = h_face_player;
        phase_bit = matrix_phase::COAST_AND_PAUSE;
    } else if t < 9.8 {
        // Phase 3a (7.80..9.80 s): legitimate slow walk (0.45 m/s, 0.90 m total — must never false-warp).
        r = 15.4 - 0.45 * (t - 7.8);
        vr = -0.45;
        heading = h_left;
        phase_bit = matrix_phase::SLOW_AND_TURN;
    } else if t < 12.6 {
        // Phase 3b (9.80..12.60 s): brisk run back toward center (5.65 m/s: +14.50 -> -1.32).
        r = 14.5 - 5.65 * (t - 9.8);
        vr = -5.65;
        heading = h_left;
        phase_bit = matrix_phase::SLOW_AND_TURN;
    } else if t < 13.0 {
        // Phase 3c (12.60..13.00 s): sharp 180-degree running reversal (+right at 3.30 m/s: -1.32 -> 0.00).
        r = -1.32 + 3.3 * (t - 12.6);
        vr = 3.3;
        heading = h_right;
        phase_bit = matrix_phase::SLOW_AND_TURN;
    } else if t < 13.7 {
        // Phase 4a (13.00..13.70 s): full 0.70 s standstill settled into TaskStandStill(-1).
        r = 0.0;
        heading = h_face_player;
        phase_bit = matrix_phase::SLOW_AND_TURN;
    } else if t < 13.9 {
        // Phase 4b (13.70..13.90 s): fast standing crouch tap ON (200 ms < CROUCH_RETRY_MS = 280 ms).
        r = 0.0;
        heading = h_face_player;
        flags = pflag::CROUCH;
        phase_bit = matrix_phase::CROUCH;
    } else if t < 14.45 {
        // Phase 4c (13.90..14.45 s): fast crouch release OFF (< 280 ms after ON -> exercises DLL B2-4).
        r = 0.0;
        heading = h_face_player;
        phase_bit = matrix_phase::CROUCH;
    } else if t < 15.1 {
        // Phase 4d (14.45..15.10 s): sustained standing crouch ON (650 ms — wide telemetry window).
        r = 0.0;
        heading = h_face_player;
        flags = pflag::CROUCH;
        phase_bit = matrix_phase::CROUCH;
    } else if t < 15.65 {
        // Phase 4e (15.10..15.65 s): sustained standing crouch OFF (550 ms — wide telemetry window).
        r = 0.0;
        heading = h_face_player;
        phase_bit = matrix_phase::CROUCH;
    } else if t < 16.95 {
        // Phase 4f (15.65..16.95 s): crouch-walk (+right at 1.25 m/s: 0.00 -> +1.625).
        r = 1.25 * (t - 15.65);
        vr = 1.25;
        heading = h_right;
        flags = pflag::CROUCH;
        phase_bit = matrix_phase::CROUCH;
    } else if t < 17.65 {
        // Phase 4g (16.95..17.65 s): stand up & settle into standstill (700 ms) before standing jump.
        r = 1.625;
        heading = h_face_player;
        phase_bit = matrix_phase::CROUCH;
    } else if t < 18.25 {
        // Phase 5a (17.65..18.25 s): standing jump rising edge (600 ms — breaks TaskStandStill(-1)).
        r = 1.625;
        vz = 2.2;
        heading = h_face_player;
        flags = pflag::JUMPING;
        phase_bit = matrix_phase::JUMP;
    } else if t < 18.95 {
        // Phase 5b (18.25..18.95 s): land & settle cleanly (700 ms).
        r = 1.625;
        heading = h_face_player;
        phase_bit = matrix_phase::JUMP;
    } else if t < 20.75 {
        // Phase 5c (18.95..20.75 s): jog left (-2.625 m/s: +1.625 -> -3.10) with 600 ms mid-run jump (19.45..20.05 s).
        r = 1.625 - 2.625 * (t - 18.95);
        vr = -2.625;
        heading = h_left;
        if (19.45..20.05).contains(&t) {
            flags = pflag::JUMPING;
            vz = 2.2;
        }
        phase_bit = matrix_phase::JUMP;
    } else if t < 21.15 {
        // Phase 5d (20.75..21.15 s): landing settle at r = -3.10.
        r = -3.1;
        heading = h_right;
        phase_bit = matrix_phase::JUMP;
    } else if t < 21.45 {
        // Phase 6a-gap (21.15..21.45 s): brief 300 ms PlayerState hold keeping stand-in at r = -3.10
        // so resuming with pflag::SCENARIO at r = +1.10 opens a deterministic 4.20 m gap (> START_WITHIN_M = 1.6 m).
        r = -3.1;
        heading = h_right;
        drop_player_state = true;
        phase_bit = matrix_phase::SCENARIO;
    } else if t < 22.05 {
        // Phase 6a (21.45..22.05 s): stationary WORLD_HUMAN_SMOKING 4.20 m ahead of stand-in (600 ms).
        // Stand-in enters ScenarioStep::Approach (gap > 1.6 m, < warp_m 15 m) without starting the scenario.
        r = 1.1;
        heading = h_face_player;
        flags = pflag::SCENARIO;
        scenario_hash = SCENARIO_SMOKING_HASH;
        phase_bit = matrix_phase::SCENARIO;
    } else if t < 23.35 {
        // Phase 6b (22.05..23.35 s): cancel Scenario mid-approach (SCENARIO=0) and walk smoothly to r = +3.05 (1.30 s).
        r = 1.1 + 1.5 * (t - 22.05);
        vr = 1.5;
        heading = h_right;
        phase_bit = matrix_phase::SCENARIO;
    } else if t < 25.85 {
        // Phase 6c (23.35..25.85 s): enter & hold in-place WORLD_HUMAN_SMOKING scenario (2.50 s, gap < 1.6 m).
        r = 3.05;
        heading = h_face_player;
        flags = pflag::SCENARIO;
        scenario_hash = SCENARIO_SMOKING_HASH;
        phase_bit = matrix_phase::SCENARIO;
    } else if t < 26.45 {
        // Phase 6d (25.85..26.45 s): normal scenario exit beat (600 ms — single clean exit, no double-clear).
        r = 3.05;
        heading = h_face_player;
        phase_bit = matrix_phase::SCENARIO;
    } else if t < 27.45 {
        // Phase 6e (26.45..27.45 s): walk cleanly after scenario exit to the parked vehicle door (1.00 s).
        let u = t - 26.45;
        f = 4.5 + 1.5 * u;
        r = 3.05 - 0.25 * u;
        vf = 1.5;
        vr = -0.25;
        let dir = [fwd[0] * vf + right[0] * vr, fwd[1] * vf + right[1] * vr];
        heading = heading_of(dir);
        phase_bit = matrix_phase::SCENARIO;
    } else if t < 30.65 {
        // Phase 7a (27.45..30.65 s): parked shared sedan (unarmed, zero gunfire, dz = 0.0) for calm exit check.
        f = 6.0;
        r = 2.8;
        heading = car_heading;
        want_vehicle_register = true;
        if veh_net_id != 0 {
            in_vehicle = true;
            flags = pflag::IN_VEHICLE;
        }
        phase_bit = matrix_phase::VEHICLE_EXIT;
    } else if t < 31.1 {
        // Phase 7b (30.65..31.10 s): calm door-step-out settle beat (450 ms > EXIT_SETTLE_HOLD_MS = 350 ms).
        f = 6.0;
        r = 2.8;
        heading = car_heading;
        phase_bit = matrix_phase::VEHICLE_EXIT;
        vehicle_exited = veh_net_id != 0;
    } else if t < 33.1 {
        // Phase 7c (31.10..33.10 s): walk smoothly during 1.8 s post-exit grace (2.00 s).
        let u = (t - 31.1) / 2.0;
        f = 6.0 - 1.5 * u;
        r = 2.8 - 2.3 * u;
        vf = -1.5 / 2.0;
        vr = -2.3 / 2.0;
        let dir = [fwd[0] * vf + right[0] * vr, fwd[1] * vf + right[1] * vr];
        heading = heading_of(dir);
        phase_bit = matrix_phase::VEHICLE_EXIT;
        vehicle_exited = veh_net_id != 0;
    } else {
        // Phase 7d (33.10..end): settled on foot beside the parked vehicle facing the player.
        f = 4.5;
        r = 0.5;
        heading = h_face_player;
        phase_bit = matrix_phase::VEHICLE_EXIT;
        vehicle_exited = veh_net_id != 0;
    }

    let pos = if in_vehicle { car_pos } else { rel_pos(origin, fwd, right, f, r, 0.0) };
    let vel = if in_vehicle || drop_player_state { [0.0; 3] } else { rel_vel(fwd, right, vf, vr, vz) };
    let move_speed = vel[0].hypot(vel[1]);

    MovementSample {
        pos,
        vel,
        move_speed,
        heading,
        flags,
        scenario_hash,
        drop_player_state,
        want_vehicle_register,
        in_vehicle,
        car_pos,
        car_heading,
        phase_bit,
        vehicle_exited,
    }
}

pub(super) fn validate(scenario: &str, seconds: u64, follows: bool) -> Result<()> {
    let minimum = match scenario {
        "standin-combat" => 31,
        "mirror-host" => 26,
        "follow-owner" => {
            ensure!(follows, "follow-owner requires --follow-ipc");
            5
        }
        "movement-matrix" => 34,
        _ => bail!("unknown qa-peer scenario '{scenario}'"),
    };
    ensure!(
        seconds >= minimum,
        "{scenario} requires at least {minimum}s"
    );
    Ok(())
}

pub(super) struct Lease<'a>(&'a Ipc);

impl<'a> Lease<'a> {
    pub fn claim(ipc: &'a Ipc) -> Result<Self> {
        let h = ipc.header_raw();
        ensure!(
            matches!(
                ipc.header().attach_state,
                AttachState::None | AttachState::Stopped
            ),
            "QA requires a dedicated client IPC without an attached game"
        );
        h.game_pid
            .compare_exchange(0, std::process::id(), Ordering::AcqRel, Ordering::Acquire)
            .map_err(|pid| anyhow::anyhow!("refusing occupied QA IPC (game PID {pid})"))?;
        Ok(Self(ipc))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let h = self.0.header_raw();
        if h.game_pid.load(Ordering::Acquire) == std::process::id() {
            self.0.write_local(&LocalSnapshot::default());
            self.0.write_pop_local(&LocalPopSnapshot::default());
            h.attach_state
                .store(AttachState::Stopped as u8, Ordering::Release);
            h.game_pid.store(0, Ordering::Release);
        }
    }
}

#[derive(Default)]
pub(super) struct Evidence {
    pub registered: bool,
    pub exited: bool,
    pub followed: bool,
    pub matrix_phases: u8,
    raised: bool,
    cleared: bool,
}

impl Evidence {
    pub fn observe(&mut self, t: f32, wanted: u8) {
        if (14.0..23.0).contains(&t) && wanted == 2 {
            self.raised = true;
        }
        if t >= 23.0 && self.raised && wanted == 0 {
            self.cleared = true;
        }
    }

    pub fn verify(&self, scenario: &str, follows: bool) -> Result<()> {
        match scenario {
            "standin-combat" => {
                ensure!(
                    self.registered,
                    "missing vehicle registration acknowledgement"
                );
                ensure!(self.exited, "vehicle sequence incomplete");
            }
            "mirror-host" => ensure!(self.cleared, "server did not confirm wanted 2 then 0"),
            "follow-owner" => ensure!(self.followed, "no live owner position"),
            "movement-matrix" => {
                if follows {
                    ensure!(self.followed, "no live owner position");
                }
                ensure!(
                    self.matrix_phases == matrix_phase::ALL,
                    "movement-matrix phases incomplete (mask={:#x}, want={:#x})",
                    self.matrix_phases,
                    matrix_phase::ALL
                );
                ensure!(
                    self.registered,
                    "missing parked vehicle registration acknowledgement"
                );
                ensure!(self.exited, "parked vehicle exit phase incomplete");
            }
            _ => bail!("unknown scenario"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_partial_scripts() {
        for (name, seconds) in [
            ("standin-combat", 31),
            ("mirror-host", 26),
            ("follow-owner", 5),
            ("movement-matrix", 34),
        ] {
            assert!(validate(name, seconds - 1, true).is_err());
            assert!(validate(name, seconds, true).is_ok());
            assert!(Evidence::default().verify(name, true).is_err());
        }
        assert!(validate("follow-owner", 30, false).is_err());
        assert!(validate("movement-matrix", 34, false).is_ok());
    }
    #[test]
    fn requires_both_server_transitions_in_order() {
        let mut e = Evidence::default();
        e.observe(10., 2);
        e.observe(24., 0);
        assert!(e.verify("mirror-host", false).is_err());
        e.observe(16., 2);
        e.observe(19., 0);
        assert!(e.verify("mirror-host", false).is_err());
        e.observe(25., 0);
        assert!(e.verify("mirror-host", false).is_ok());
    }
    #[test]
    fn movement_matrix_is_continuous_bounded_and_covers_all_viable_flags() {
        assert_eq!(SCENARIO_SMOKING_HASH, joaat("WORLD_HUMAN_SMOKING"));
        assert_ne!(SCENARIO_SMOKING_HASH, 0);

        let origin = [100.0, 200.0, 30.0];
        let fwd = [0.0, 1.0];
        let right = [1.0, 0.0];
        let mut prev_pos: Option<[f32; 3]> = None;
        let mut prev_dropped = false;
        let mut phases = 0u8;
        let mut saw_sprint_moving = false;
        let mut coast_drop_ticks = 0u32;
        let mut saw_paused = false;
        let mut saw_slow_walk = false;
        let mut saw_sharp_reversal = false;
        let mut fast_crouch_on_ticks = 0u32;
        let mut fast_crouch_off_ticks = 0u32;
        let mut sustained_crouch_on_ticks = 0u32;
        let mut sustained_crouch_off_ticks = 0u32;
        let mut saw_crouch_walk = false;
        let mut stand_jump_ticks = 0u32;
        let mut run_jump_ticks = 0u32;
        let mut scenario_gap_ticks = 0u32;
        let mut scenario_approach_gap_m = 0.0_f32;
        let mut pre_scenario_pos: Option<[f32; 3]> = None;
        let mut scenario_approach_ticks = 0u32;
        let mut scenario_cancel_ticks = 0u32;
        let mut scenario_hold_ticks = 0u32;
        let mut saw_parked_ride = false;
        let mut door_settle_ticks = 0u32;
        let mut saw_vehicle_exit = false;

        // Simulate 30 Hz ticks across 0..35 s.
        for tick in 0..=1050 {
            let t = tick as f32 / 30.0;
            let veh_id = if t >= 27.6 { 42 } else { 0 };
            let s = movement_matrix_sample(t, origin, fwd, right, veh_id);
            phases |= s.phase_bit;
            assert!(s.pos.iter().chain(&s.vel).all(|v| v.is_finite()));
            assert!(
                (s.pos[2] - origin[2]).abs() < 1e-4,
                "zero vertical Z snap allowed on flat ground (including vehicle enter/exit) at t={t}: z={}",
                s.pos[2]
            );
            let dist_origin = ((s.pos[0] - origin[0]).powi(2) + (s.pos[1] - origin[1]).powi(2)).sqrt();
            assert!(
                dist_origin < 17.0,
                "stay within camera frustum and well inside 30 m nearby radius at t={t}: {dist_origin}"
            );
            if let Some(p) = prev_pos
                && !s.drop_player_state
                && !prev_dropped
            {
                let step_xyz = ((s.pos[0] - p[0]).powi(2)
                    + (s.pos[1] - p[1]).powi(2)
                    + (s.pos[2] - p[2]).powi(2))
                .sqrt();
                assert!(step_xyz < 0.25, "non-continuous 3D jump at t={t}: {step_xyz} m");
            }
            if !s.drop_player_state {
                if (21.45..22.05).contains(&t)
                    && scenario_approach_gap_m == 0.0
                    && let Some(prev) = pre_scenario_pos
                {
                    scenario_approach_gap_m = ((s.pos[0] - prev[0]).powi(2)
                        + (s.pos[1] - prev[1]).powi(2)
                        + (s.pos[2] - prev[2]).powi(2))
                    .sqrt();
                }
                if (20.75..21.15).contains(&t) {
                    pre_scenario_pos = Some(s.pos);
                }
                prev_pos = Some(s.pos);
            }
            prev_dropped = s.drop_player_state;

            // Never fabricate geometry-dependent ladder/climb or dry-land swim flags.
            assert_eq!(s.flags & (pflag::CLIMBING | pflag::SWIMMING), 0);

            if s.flags & pflag::SPRINT != 0 && s.move_speed >= 5.5 && !s.drop_player_state {
                saw_sprint_moving = true;
            }
            if (5.0..6.0).contains(&t) && s.drop_player_state {
                coast_drop_ticks += 1;
            }
            if s.flags & pflag::PAUSED != 0 && !s.drop_player_state {
                saw_paused = true;
            }
            if (0.35..0.8).contains(&s.move_speed) && s.flags == 0 && !s.drop_player_state {
                saw_slow_walk = true;
            }
            if (12.6..13.0).contains(&t) && s.vel[0] > 3.0 {
                saw_sharp_reversal = true;
            }
            if (13.7..13.9).contains(&t) && s.flags & pflag::CROUCH != 0 && s.move_speed == 0.0 {
                fast_crouch_on_ticks += 1;
            }
            if (13.9..14.45).contains(&t) && s.flags & pflag::CROUCH == 0 && s.move_speed == 0.0 {
                fast_crouch_off_ticks += 1;
            }
            if (14.45..15.1).contains(&t) && s.flags & pflag::CROUCH != 0 && s.move_speed == 0.0 {
                sustained_crouch_on_ticks += 1;
            }
            if (15.1..15.65).contains(&t) && s.flags & pflag::CROUCH == 0 && s.move_speed == 0.0 {
                sustained_crouch_off_ticks += 1;
            }
            if s.flags & pflag::CROUCH != 0 && s.move_speed >= 1.0 {
                saw_crouch_walk = true;
            }
            if s.flags & pflag::JUMPING != 0 && s.move_speed == 0.0 {
                stand_jump_ticks += 1;
            }
            if s.flags & pflag::JUMPING != 0 && s.move_speed >= 2.0 {
                run_jump_ticks += 1;
            }
            if (21.15..21.45).contains(&t) && s.drop_player_state {
                scenario_gap_ticks += 1;
            }
            if (21.45..22.05).contains(&t)
                && s.flags & pflag::SCENARIO != 0
                && s.scenario_hash == SCENARIO_SMOKING_HASH
                && s.move_speed == 0.0
            {
                scenario_approach_ticks += 1;
            }
            if (22.05..23.35).contains(&t) && s.flags & pflag::SCENARIO == 0 && s.move_speed >= 1.0 {
                scenario_cancel_ticks += 1;
            }
            if (23.35..25.85).contains(&t)
                && s.flags & pflag::SCENARIO != 0
                && s.scenario_hash == SCENARIO_SMOKING_HASH
                && s.move_speed == 0.0
            {
                scenario_hold_ticks += 1;
            }
            if s.in_vehicle && s.flags & pflag::IN_VEHICLE != 0 {
                saw_parked_ride = true;
            }
            if (30.65..31.1).contains(&t) && !s.in_vehicle && s.vehicle_exited && s.move_speed == 0.0 {
                door_settle_ticks += 1;
            }
            if s.vehicle_exited && !s.in_vehicle && s.move_speed >= 1.0 {
                saw_vehicle_exit = true;
            }
        }

        assert_eq!(phases, matrix_phase::ALL);
        assert!(saw_sprint_moving, "must sprint above run_ms (>= 5.5 m/s)");
        assert!(coast_drop_ticks >= 28, "must hold real PlayerState drop >= ~0.95 s for COAST_MS expiry");
        assert!(saw_paused);
        assert!(saw_slow_walk);
        assert!(saw_sharp_reversal);
        // Fast ON -> OFF crouch tap strictly inside CROUCH_RETRY_MS (280 ms): ~200 ms = 6 ticks at 30 Hz.
        assert!((5..=7).contains(&fast_crouch_on_ticks), "fast crouch tap must be < 280 ms, got {fast_crouch_on_ticks} ticks");
        assert!(fast_crouch_off_ticks >= 15, "fast crouch release OFF must be held cleanly >= 500 ms");
        assert!(sustained_crouch_on_ticks >= 18, "sustained standing crouch ON must be >= 600 ms");
        assert!(sustained_crouch_off_ticks >= 15, "sustained standing crouch OFF must be >= 500 ms");
        assert!(saw_crouch_walk);
        assert!(stand_jump_ticks >= 17, "standing jump window must be >= 560 ms");
        assert!(run_jump_ticks >= 17, "running jump window must be >= 560 ms");
        assert!(scenario_gap_ticks >= 8, "scenario approach gap hold must be ~300 ms");
        assert!(
            (3.5..=5.0).contains(&scenario_approach_gap_m),
            "scenario approach gap must exceed START_WITHIN_M (1.6 m) safely below warp_m (15 m), got {scenario_approach_gap_m:.2} m"
        );
        assert!(scenario_approach_ticks >= 17, "scenario approach pulse must be >= 560 ms");
        assert!(scenario_cancel_ticks >= 35, "scenario cancel walk must be >= 1.2 s");
        assert!(scenario_hold_ticks >= 70, "scenario hold must be >= 2.3 s");
        assert!(saw_parked_ride);
        assert!(door_settle_ticks >= 12, "door-step-out settle beat must exceed EXIT_SETTLE_HOLD_MS (350 ms)");
        assert!(saw_vehicle_exit);

        let mut ev = Evidence::default();
        assert!(ev.verify("movement-matrix", false).is_err());
        ev.matrix_phases = matrix_phase::ALL;
        assert!(ev.verify("movement-matrix", false).is_err(), "must require vehicle registration ack");
        ev.registered = true;
        assert!(ev.verify("movement-matrix", false).is_err(), "must require clean vehicle exit");
        ev.exited = true;
        assert!(ev.verify("movement-matrix", false).is_ok());
        assert!(
            ev.verify("movement-matrix", true).is_err(),
            "movement-matrix with --follow-ipc must fail closed when no live owner position arrived"
        );
        ev.followed = true;
        assert!(ev.verify("movement-matrix", true).is_ok());
    }
    #[test]
    fn matrix_follow_anchor_latches_first_sample_and_relocates_over_12m_only() {
        let mut origin = [0.0, 0.0, 0.0];
        let mut fwd = [0.0, 1.0];
        let mut right = [1.0, 0.0];

        // First live host sample anchors immediately even when <= 12 m from CLI --origin.
        assert!(update_matrix_follow_anchor(false, &mut origin, &mut fwd, &mut right, [5.0, 3.0, 10.0], 0.0));
        assert_eq!(origin, [5.0, 3.0, 10.0]);

        // Small sidesteps (<= 12 m) keep the maneuver anchor rock-steady.
        assert!(!update_matrix_follow_anchor(true, &mut origin, &mut fwd, &mut right, [10.0, 6.0, 10.0], 1.57));
        assert_eq!(origin, [5.0, 3.0, 10.0]);
        assert!((fwd[1] - 1.0).abs() < 1e-5);

        // Relocating > 12 m updates both origin and camera-facing basis.
        assert!(update_matrix_follow_anchor(
            true,
            &mut origin,
            &mut fwd,
            &mut right,
            [25.0, 3.0, 12.0],
            std::f32::consts::FRAC_PI_2,
        ));
        assert_eq!(origin, [25.0, 3.0, 12.0]);
        assert!((fwd[0] + 1.0).abs() < 1e-4 && fwd[1].abs() < 1e-4);
    }
    #[test]
    fn lease_is_exclusive_and_released_after_failure() {
        let path = std::env::temp_dir().join(format!("qa-lease-{}.ipc", std::process::id()));
        let ipc = Ipc::open(&path).unwrap();
        let lease = Lease::claim(&ipc).unwrap();
        assert!(Lease::claim(&ipc).is_err());
        drop(lease);
        assert_eq!(ipc.header().game_pid, 0);
        assert_eq!(ipc.header().attach_state, AttachState::Stopped);
        drop(ipc);
        std::fs::remove_file(path).unwrap();
    }
}
