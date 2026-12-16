//! Isolated regression and quantification probes for on-foot player locomotion
//! interpolation, coasting vs. stale velocity, turn/stop divergence, clock-skew
//! adaptation, and partial `PlayerState` loss while the reliable session link
//! remains alive.
//!
//! Uses existing `coop_proto` public APIs only. Converts affected diagnostics
//! into regressions verifying on-foot post-coast velocity/move_speed clearing,
//! duplicate/OOO jitter immunity, and unpaused frozen-timestamp expiry while
//! keeping unaffected audit probes intact.

use std::f32::consts::{FRAC_PI_2, PI, TAU};

use coop_proto::interp::{
    ADAPTIVE_MIN_MS, COAST_MS, DelayMode, FASTEST_WINDOW_MS, LEAD_STOP_SPEED_MS, MAX_LEAD_MS,
    SKEW_STEP_RESET_MS, SNAP_M, STALE_MS, Shown, Track, VEHICLE_ADAPTIVE_MIN_MS, VEHICLE_COAST_MS,
    VehicleTrack, apply_bounded_lead, distance, mix_angle,
};
use coop_proto::{
    Key, PackedBone, Packet, PedPoseState, PlayerState, PoseBuffer, PoseEntityKind,
    ReliableChannel, ReliableMsg, ReplayGuard, TaskSig, UnreliableMsg, VehicleState, WorldTick,
    encode_reliable_payload, mflag, open_packet, pflag, seal_reliable, seal_unreliable,
};

const AUDIT_HORIZONS_MS: [u32; 6] = [0, 100, 250, 500, 1000, 3000];
const RUN_SPEED_MPS: f32 = 4.2;
const SPRINT_SPEED_MPS: f32 = 7.0;
const SEND_STEP_MS: u32 = 20; // Matches coop-client STATE_SEND_MS = 20 ms (50 Hz).
const BASE_ONE_WAY_MS: f64 = 20.0;

fn mk_state(
    seq: u32,
    time_ms: u32,
    pos: [f32; 3],
    vel: [f32; 3],
    heading: f32,
    move_speed: f32,
    flags: u16,
) -> PlayerState {
    PlayerState {
        player_id: 2,
        seq,
        time_ms,
        pos,
        vel,
        heading,
        move_speed,
        flags,
        health: 200,
        max_health: 200,
        ..PlayerState::default()
    }
}

/// Feeds 60 clean 50 Hz (20 ms) samples so adaptive delay settles near its
/// zero-jitter target (`adaptive_target(0.0) = 17.0 ms`), ending at `pos = [0, 0, 1]`.
fn warm_straight_track(mode: DelayMode, speed: f32, flags: u16, vz: f32) -> (Track, PlayerState, f64) {
    let mut tr = Track::with_mode(mode);
    let count = 60u32;
    let start_t = 1_000u32;
    let end_t = start_t + (count - 1) * SEND_STEP_MS;
    let mut last = PlayerState::default();
    let mut last_recv = 0.0;
    for i in 0..count {
        let t = start_t + i * SEND_STEP_MS;
        let dt_to_end = (end_t - t) as f32 / 1000.0;
        let y = -speed * dt_to_end;
        let z = 1.0 - vz * dt_to_end;
        let st = mk_state(i + 1, t, [0.0, y, z], [0.0, speed, vz], 0.0, speed, flags);
        let recv_ms = f64::from(t) + BASE_ONE_WAY_MS;
        tr.push(st, recv_ms);
        last = st;
        last_recv = recv_ms;
    }
    (tr, last, last_recv)
}

fn ang_diff_rad(a: f32, b: f32) -> f32 {
    ((b - a + 3.0 * PI).rem_euclid(TAU) - PI).abs()
}

#[test]
fn probe_run_and_sprint_coast_vs_stale_velocity_matrix() {
    for &(label, speed, flags) in &[
        ("run_4.2", RUN_SPEED_MPS, 0u16),
        ("sprint_7.0", SPRINT_SPEED_MPS, pflag::SPRINT),
    ] {
        let (tr, newest, last_recv) = warm_straight_track(DelayMode::Adaptive, speed, flags, 0.0);
        let delay = tr.delay_ms();
        // Zero-jitter 50 Hz stream converges to adaptive_target(0) = 17.0 ms.
        assert!(
            (delay - 17.0).abs() < 0.25 && delay >= ADAPTIVE_MIN_MS,
            "{label}: unexpected settled adaptive delay {delay:.3} ms"
        );
        let lead_ms = (delay * 0.72).clamp(0.0, MAX_LEAD_MS);
        let max_coast_dist = speed * (COAST_MS as f32 / 1000.0);

        for &dt_ms in &AUDIT_HORIZONS_MS {
            let now = last_recv + f64::from(dt_ms);
            let (s, shown) = tr.sample(now).expect("track alive inside STALE_MS");
            let true_y = speed * (dt_ms as f32 / 1000.0);
            let pos_err = (s.pos[1] - true_y).abs();
            let reported_vel_xy = s.vel[0].hypot(s.vel[1]);

            // Flags are never mutated or inferred; vel/move_speed stay active during live
            // coasting and clear to zero once position extrapolation exhausts COAST_MS.
            assert_eq!(s.flags, flags, "{label} dt={dt_ms}ms: flags mutated unexpectedly");

            match dt_ms {
                0 => {
                    assert_eq!(shown, Shown::Between);
                    assert!((reported_vel_xy - speed).abs() < 1e-4);
                    assert!((s.move_speed - speed).abs() < 1e-4);
                    let expected_lag = speed * ((delay - lead_ms) as f32 / 1000.0);
                    assert!(
                        (pos_err - expected_lag).abs() < 0.005,
                        "{label} dt=0: err={pos_err:.4} expected={expected_lag:.4}"
                    );
                }
                100 => {
                    assert_eq!(shown, Shown::Coasting((100.0 - delay) as u32));
                    assert!((reported_vel_xy - speed).abs() < 1e-4);
                    assert!((s.move_speed - speed).abs() < 1e-4);
                    let expected_lag = speed * ((delay - lead_ms) as f32 / 1000.0);
                    assert!(
                        (pos_err - expected_lag).abs() < 0.005,
                        "{label} dt=100: err={pos_err:.4} expected={expected_lag:.4}"
                    );
                }
                250 => {
                    // At 250 ms silence, raw coast is (250 - 17) = 233 ms, plus 12.24 ms lead = 245.24 ms (< 250 ms cap).
                    assert_eq!(shown, Shown::Coasting((250.0 - delay) as u32));
                    assert!((reported_vel_xy - speed).abs() < 1e-4);
                    assert!((s.move_speed - speed).abs() < 1e-4);
                    assert!(
                        s.pos[1] < max_coast_dist && (max_coast_dist - s.pos[1]) < 0.05,
                        "{label} dt=250: pos_y={:.4} vs cap={max_coast_dist:.4}",
                        s.pos[1]
                    );
                }
                500 | 1000 | 3000 => {
                    // Position freezes hard at COAST_MS (250 ms) and stale on-foot vel/move_speed clear to 0.
                    assert_eq!(shown, Shown::Coasting(COAST_MS as u32));
                    assert_eq!(s.vel, [0.0; 3], "{label} dt={dt_ms}ms: exhausted coast must clear vel");
                    assert_eq!(s.move_speed, 0.0, "{label} dt={dt_ms}ms: exhausted coast must clear move_speed");
                    assert!(
                        (s.pos[1] - max_coast_dist).abs() < 1e-4,
                        "{label} dt={dt_ms}: pos_y={:.4} must clamp at {max_coast_dist:.4}",
                        s.pos[1]
                    );
                    let expected_under = true_y - max_coast_dist;
                    assert!(
                        (pos_err - expected_under).abs() < 1e-3,
                        "{label} dt={dt_ms}: under-prediction={pos_err:.4} vs {expected_under:.4}"
                    );
                }
                _ => unreachable!(),
            }
        }

        // At exact STALE_MS (4500 ms): still returns clamped pos, with zeroed vel/move_speed and untouched flags.
        let (edge_s, edge_shown) = tr.sample(last_recv + STALE_MS).expect("alive at exact STALE_MS");
        assert_eq!(edge_shown, Shown::Coasting(COAST_MS as u32));
        assert!((edge_s.pos[1] - max_coast_dist).abs() < 1e-4);
        assert_eq!(edge_s.vel, [0.0; 3]);
        assert_eq!(edge_s.move_speed, 0.0);
        assert_eq!(edge_s.flags, flags);
        // One millisecond past STALE_MS (4501 ms): abrupt drop to None.
        assert!(tr.sample(last_recv + STALE_MS + 1.0).is_none());

        // Verify resumption after 500/1000/3000 ms restores live velocity and move_speed cleanly.
        for &gap_ms in &[500u32, 1000, 3000] {
            let mut tr_rec = tr.clone();
            let before_now = last_recv + f64::from(gap_ms) - 1.0;
            let (before_s, before_how) = tr_rec.sample(before_now).unwrap();
            assert_eq!(before_how, Shown::Coasting(COAST_MS as u32));
            assert_eq!(before_s.vel, [0.0; 3]);
            assert_eq!(before_s.move_speed, 0.0);

            let resumed_y = speed * (gap_ms as f32 / 1000.0);
            let resumed = mk_state(
                newest.seq + gap_ms / SEND_STEP_MS,
                newest.time_ms + gap_ms,
                [0.0, resumed_y, 1.0],
                [0.0, speed, 0.0],
                0.0,
                speed,
                flags,
            );
            let after_now = last_recv + f64::from(gap_ms);
            tr_rec.push(resumed, after_now);
            let (after_s, after_how) = tr_rec.sample(after_now).unwrap();
            assert_eq!(after_how, Shown::Between, "{label} gap={gap_ms}ms resumes inside SNAP_M");
            assert!((after_s.vel[1] - speed).abs() < 1e-4, "{label} gap={gap_ms}ms must restore live vel");
            assert!((after_s.move_speed - speed).abs() < 1e-4, "{label} gap={gap_ms}ms must restore live move_speed");
            let jump_m = after_s.pos[1] - before_s.pos[1];
            let expected_jump_floor = resumed_y - max_coast_dist - 0.15;
            assert!(
                jump_m > expected_jump_floor,
                "{label} gap={gap_ms}ms: expected recovery jump > {expected_jump_floor:.2} m, got {jump_m:.3} m"
            );
        }
    }

    // Verify Z-axis coasting asymmetry: apply_bounded_lead skips Z, Coasting step() extrapolates Z linearly,
    // and once exhausted at 500 ms all 3 velocity components and move_speed clear to zero.
    let (tr_z, _, last_recv_z) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 2.0);
    let (s_0, _) = tr_z.sample(last_recv_z).unwrap();
    let (s_500, how_500) = tr_z.sample(last_recv_z + 500.0).unwrap();
    assert_eq!(how_500, Shown::Coasting(COAST_MS as u32));
    assert!(s_0.pos[2] < 1.0, "Between interpolates behind newest without Z lead");
    assert!(
        (s_500.pos[2] - 1.5).abs() < 1e-4,
        "Coasting extrapolates Z linearly by vz * 0.25s = +0.50 m, got z={:.4}",
        s_500.pos[2]
    );
    assert_eq!(s_500.vel, [0.0; 3]);
    assert_eq!(s_500.move_speed, 0.0);

    // Verify Fixed(0) and Fixed(100) coast clamping offsets and velocity clearing boundaries.
    let (tr_f0, _, recv_f0) = warm_straight_track(DelayMode::Fixed(0.0), RUN_SPEED_MPS, 0, 0.0);
    let (s_f0_200, how_f0_200) = tr_f0.sample(recv_f0 + 200.0).unwrap();
    assert_eq!(how_f0_200, Shown::Coasting(200));
    assert!((s_f0_200.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);
    let (s_f0_250, how_f0_250) = tr_f0.sample(recv_f0 + 250.0).unwrap();
    assert_eq!(how_f0_250, Shown::Coasting(250));
    assert!((s_f0_250.pos[1] - 1.05).abs() < 1e-4);
    assert_eq!(s_f0_250.vel, [0.0; 3]);
    assert_eq!(s_f0_250.move_speed, 0.0);

    let (tr_f100, _, recv_f100) = warm_straight_track(DelayMode::Fixed(100.0), RUN_SPEED_MPS, 0, 0.0);
    let (s_f100_250, how_f100_250) = tr_f100.sample(recv_f100 + 250.0).unwrap();
    assert_eq!(how_f100_250, Shown::Coasting(150));
    assert!((s_f100_250.pos[1] - 0.63).abs() < 1e-4);
    assert!((s_f100_250.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);
    let (s_f100_500, how_f100_500) = tr_f100.sample(recv_f100 + 500.0).unwrap();
    assert_eq!(how_f100_500, Shown::Coasting(250));
    assert!((s_f100_500.pos[1] - 1.05).abs() < 1e-4);
    assert_eq!(s_f100_500.vel, [0.0; 3]);
    assert_eq!(s_f100_500.move_speed, 0.0);

    // Verify sprint > 3.6 s (> SNAP_M = 25 m) triggers Shown::Snapped on recovery.
    let (mut tr_snap, newest_snap, recv_snap) =
        warm_straight_track(DelayMode::Adaptive, SPRINT_SPEED_MPS, pflag::SPRINT, 0.0);
    let far_gap_ms = 3_600u32;
    let far_y = SPRINT_SPEED_MPS * (far_gap_ms as f32 / 1000.0); // 25.2 m > SNAP_M
    assert!(far_y > SNAP_M);
    tr_snap.push(
        mk_state(
            newest_snap.seq + 180,
            newest_snap.time_ms + far_gap_ms,
            [0.0, far_y, 1.0],
            [0.0, SPRINT_SPEED_MPS, 0.0],
            0.0,
            SPRINT_SPEED_MPS,
            pflag::SPRINT,
        ),
        recv_snap + f64::from(far_gap_ms),
    );
    let (snapped, how_snap) = tr_snap.sample(recv_snap + f64::from(far_gap_ms)).unwrap();
    assert_eq!(how_snap, Shown::Snapped);
    assert!((snapped.pos[1] - far_y).abs() < 1e-4);
}

#[test]
fn probe_stop_overshoot_clean_stop_and_low_speed_tail_matrix() {
    // Case B1: Player running at 4.2 m/s (and 7.0 m/s sprint) stops right at blackout onset (pos_true = 0.0).
    for &(label, speed, flags) in &[
        ("stop_from_run", RUN_SPEED_MPS, 0u16),
        ("stop_from_sprint", SPRINT_SPEED_MPS, pflag::SPRINT),
    ] {
        let (tr, newest, last_recv) = warm_straight_track(DelayMode::Adaptive, speed, flags, 0.0);
        let max_overshoot = speed * (COAST_MS as f32 / 1000.0);

        for &dt_ms in &AUDIT_HORIZONS_MS {
            let (s, shown) = tr.sample(last_recv + f64::from(dt_ms)).unwrap();
            let overshoot = s.pos[1]; // True stopped position is 0.0.
            match dt_ms {
                0 => {
                    assert_eq!(shown, Shown::Between);
                    assert!(overshoot < 0.0 && overshoot.abs() < 0.04, "{label} dt=0: {overshoot}");
                }
                100 => {
                    assert!(matches!(shown, Shown::Coasting(_)));
                    let expected = speed * (100.0 - tr.delay_ms() + tr.delay_ms() * 0.72) as f32 / 1000.0;
                    assert!((overshoot - expected).abs() < 0.01, "{label} dt=100: {overshoot} vs {expected}");
                    assert!((s.vel[1] - speed).abs() < 1e-4);
                    assert!((s.move_speed - speed).abs() < 1e-4);
                }
                250 => {
                    assert!(matches!(shown, Shown::Coasting(_)));
                    assert!(overshoot > max_overshoot - 0.05 && overshoot <= max_overshoot + 1e-4);
                    assert!((s.vel[1] - speed).abs() < 1e-4);
                    assert!((s.move_speed - speed).abs() < 1e-4);
                }
                500 | 1000 | 3000 => {
                    // Track freezes at max_overshoot and clears stale on-foot vel/move_speed so stand-ins stop.
                    assert_eq!(shown, Shown::Coasting(COAST_MS as u32));
                    assert!((overshoot - max_overshoot).abs() < 1e-4);
                    assert_eq!(s.vel, [0.0; 3]);
                    assert_eq!(s.move_speed, 0.0);
                }
                _ => unreachable!(),
            }
        }

        // Recovery with stopped packet at y = 0.0 causes a backward snap from +max_overshoot -> ~0.0.
        let mut tr_rec = tr.clone();
        let gap_ms = 1_000u32;
        let (before_s, _) = tr_rec.sample(last_recv + f64::from(gap_ms) - 1.0).unwrap();
        let stopped_pkt = mk_state(newest.seq + 50, newest.time_ms + gap_ms, [0.0, 0.0, 1.0], [0.0; 3], 0.0, 0.0, 0);
        tr_rec.push(stopped_pkt, last_recv + f64::from(gap_ms));
        let (after_s, after_how) = tr_rec.sample(last_recv + f64::from(gap_ms)).unwrap();
        assert_eq!(after_how, Shown::Between);
        assert!(
            before_s.pos[1] - after_s.pos[1] > max_overshoot - 0.05,
            "{label}: backward recovery snap expected >= {:.2} m, got {:.3} m",
            max_overshoot - 0.05,
            before_s.pos[1] - after_s.pos[1]
        );
        // Because t = (1000 - 17) / 1000 = 0.983, linear vel mix still carries ~1.7% residual velocity.
        assert!(after_s.vel[1] < speed * 0.03);
        assert_eq!(after_s.flags, 0);
    }

    // Case B2: Lossless clean stop cancels bounded lead immediately when b.vel < LEAD_STOP_SPEED_MS (0.20 m/s).
    let a = mk_state(1, 1000, [0.0, 0.0, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0);
    let b = mk_state(2, 1020, [0.0, 0.04, 1.0], [0.0, LEAD_STOP_SPEED_MS - 0.01, 0.0], 0.0, 0.19, 0);
    let mut mid = mk_state(2, 1010, [0.0, 0.02, 1.0], [0.0, 2.2, 0.0], 0.0, 2.2, 0);
    apply_bounded_lead(&a, &b, &mut mid, 120.0);
    assert!((mid.pos[1] - 0.02).abs() < 1e-6, "bounded lead must cancel on stop");

    // Case B3: Already stopped when blackout starts -> zero drift through 3000 ms, stale drop at 4501 ms.
    let (tr_still, _, recv_still) = warm_straight_track(DelayMode::Adaptive, 0.0, 0, 0.0);
    for &dt_ms in &AUDIT_HORIZONS_MS {
        let (s, _) = tr_still.sample(recv_still + f64::from(dt_ms)).unwrap();
        assert_eq!(s.pos, [0.0, 0.0, 1.0], "still player must not drift at dt={dt_ms}ms");
        assert_eq!(s.vel, [0.0, 0.0, 0.0]);
    }
    assert!(tr_still.sample(recv_still + STALE_MS + 1.0).is_none());

    // Case B4: Slow braking tail (0.30 m/s, above FootWalker MOVING_OFF_MPS = 0.25 m/s) clears once coast exhausts.
    let (tr_tail, _, recv_tail) = warm_straight_track(DelayMode::Adaptive, 0.30, 0, 0.0);
    for &dt_ms in &[500u32, 1000, 3000] {
        let (s, how) = tr_tail.sample(recv_tail + f64::from(dt_ms)).unwrap();
        assert_eq!(how, Shown::Coasting(COAST_MS as u32));
        assert!((s.pos[1] - 0.075).abs() < 1e-4);
        assert_eq!(s.vel, [0.0; 3], "exhausted 0.30 m/s braking tail must clear vel at dt={dt_ms}ms");
        assert_eq!(s.move_speed, 0.0, "exhausted 0.30 m/s braking tail must clear move_speed at dt={dt_ms}ms");
    }
}

#[test]
fn probe_turn_tangent_divergence_reversal_and_standing_turn_matrix() {
    // Case C1: Sharp 90 deg left turn (+Y -> -X, heading 0 -> pi/2) at blackout onset.
    for &(label, speed, flags) in &[
        ("turn90_run", RUN_SPEED_MPS, 0u16),
        ("turn90_sprint", SPRINT_SPEED_MPS, pflag::SPRINT),
    ] {
        let (tr, _, last_recv) = warm_straight_track(DelayMode::Adaptive, speed, flags, 0.0);
        let delay = tr.delay_ms();
        let lead_ms = (delay * 0.72).clamp(0.0, MAX_LEAD_MS);

        for &dt_ms in &AUDIT_HORIZONS_MS {
            let (s, _) = tr.sample(last_recv + f64::from(dt_ms)).unwrap();
            let dt_s = dt_ms as f32 / 1000.0;
            let true_pos = [-speed * dt_s, 0.0, 1.0];
            let err_2d = distance([s.pos[0], s.pos[1], 0.0], [true_pos[0], true_pos[1], 0.0]);
            let expected_y = if dt_ms == 0 {
                -speed * ((delay - lead_ms) as f32 / 1000.0)
            } else {
                let over = (f64::from(dt_ms) - delay).max(0.0);
                let total = (over + lead_ms).min(COAST_MS);
                speed * (total as f32 / 1000.0)
            };
            let expected_err = (speed * dt_s).hypot(expected_y);
            assert!(
                (err_2d - expected_err).abs() < 0.01,
                "{label} dt={dt_ms}ms: err_2d={err_2d:.4} vs expected={expected_err:.4}"
            );
            // Heading never extrapolates during coasting: frozen at 0.0 (90 deg behind true pi/2).
            assert!(ang_diff_rad(s.heading, 0.0) < 1e-5);
            if dt_ms == 100 || dt_ms == 250 {
                assert!((ang_diff_rad(s.heading, FRAC_PI_2) - FRAC_PI_2).abs() < 1e-5);
                // Active coasting still carries pre-turn tangent velocity (+Y).
                assert!(s.vel[0].abs() < 1e-5 && (s.vel[1] - speed).abs() < 1e-4);
                assert!((s.move_speed - speed).abs() < 1e-4);
            } else if dt_ms >= 500 {
                assert!((ang_diff_rad(s.heading, FRAC_PI_2) - FRAC_PI_2).abs() < 1e-5);
                // Once extrapolation exhausts, stale tangent (+Y) velocity and move_speed clear to 0.
                assert_eq!(s.vel, [0.0; 3]);
                assert_eq!(s.move_speed, 0.0);
            }
        }
    }

    // Case C2: 180 deg U-turn reversal (+Y -> -Y) at blackout onset -> head-on opposite divergence.
    let (tr_u, _, recv_u) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
    let expected_u_err = [
        (100u32, 0.820f32),
        (250, 2.080),
        (500, 3.150),
        (1000, 5.250),
        (3000, 13.650),
    ];
    for (dt_ms, exp) in expected_u_err {
        let (s, _) = tr_u.sample(recv_u + f64::from(dt_ms)).unwrap();
        let true_y = -RUN_SPEED_MPS * (dt_ms as f32 / 1000.0);
        let err = (s.pos[1] - true_y).abs();
        assert!(
            (err - exp).abs() < 0.03,
            "turn180 dt={dt_ms}ms: err={err:.4} vs expected={exp:.4}"
        );
    }

    // Verify apply_bounded_lead reversal guard: cancels strictly on dot < 0 (180 deg), NOT on dot == 0 (exact 90 deg).
    let a_n = mk_state(1, 1000, [0.0, 0.0, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0);
    let b_s = mk_state(2, 1020, [0.0, 0.0, 1.0], [0.0, -RUN_SPEED_MPS, 0.0], PI, RUN_SPEED_MPS, 0);
    let mut s_rev = mk_state(2, 1010, [0.0, 0.0, 1.0], [0.0, -2.0, 0.0], PI, 2.0, 0);
    apply_bounded_lead(&a_n, &b_s, &mut s_rev, 100.0);
    assert_eq!(s_rev.pos, [0.0, 0.0, 1.0], "180 deg reversal cancels bounded lead");

    let b_w = mk_state(2, 1020, [0.0, 0.0, 1.0], [-RUN_SPEED_MPS, 0.0, 0.0], FRAC_PI_2, RUN_SPEED_MPS, 0);
    let mut s_90 = mk_state(2, 1010, [0.0, 0.0, 1.0], [-2.1, 2.1, 0.0], 0.785, 2.97, 0);
    apply_bounded_lead(&a_n, &b_w, &mut s_90, 100.0);
    assert!(
        s_90.pos[0] < -0.10 && s_90.pos[1] > 0.10,
        "exact 90 deg turn has dot == 0.0 and STILL applies bounded lead: {:?}",
        s_90.pos
    );

    // Case C3: Standing in-place turn across 0/2pi wrap: lossless shortest arc + frozen heading under blackout.
    let mut tr_stand = Track::new(50.0);
    tr_stand.push(mk_state(1, 1000, [5.0, 5.0, 1.0], [0.0; 3], 6.15, 0.0, 0), 1020.0);
    tr_stand.push(mk_state(2, 1100, [5.0, 5.0, 1.0], [0.0; 3], 0.15, 0.0, 0), 1120.0);
    let (mid, how) = tr_stand.sample(1120.0).unwrap(); // when = 1050 ms -> t = 0.5
    assert_eq!(how, Shown::Between);
    let expected_mid = mix_angle(6.15, 0.15, 0.5);
    assert!(ang_diff_rad(mid.heading, expected_mid) < 1e-4);
    assert!(
        !(0.3..5.9).contains(&mid.heading),
        "standing turn must wrap across 0/2pi the short way: {}",
        mid.heading
    );
    // During blackout (100..3000 ms), standing position stays exact and heading freezes at 0.15 rad.
    for &dt_ms in &AUDIT_HORIZONS_MS[1..] {
        let (s, _) = tr_stand.sample(1120.0 + f64::from(dt_ms)).unwrap();
        assert_eq!(s.pos, [5.0, 5.0, 1.0]);
        assert!(ang_diff_rad(s.heading, 0.15) < 1e-5);
    }
}

#[test]
fn probe_partial_player_state_loss_while_link_remains_alive() {
    let key = Key::from_secret("locomotion-audit-secret");
    let srv_run = 0x51a7_0001u32;
    let mut srv_pkt_num = 1u32;
    let mut next_pkt = || {
        let n = srv_pkt_num;
        srv_pkt_num += 1;
        n
    };

    let mut srv_rel = ReliableChannel::new();
    let mut cli_rel = ReliableChannel::new();
    let mut cli_replay = ReplayGuard::default();
    let mut track = Track::adaptive();

    // Warm 50 Hz stream up to t = 2000 ms while sprinting and transiently firing action flags.
    let mut last_state_recv = 0.0f64;
    for i in 0..50u32 {
        let t = 1_000 + i * SEND_STEP_MS;
        let now_ms = f64::from(t) + BASE_ONE_WAY_MS;
        let mut st = mk_state(
            i + 1,
            t,
            [0.0, RUN_SPEED_MPS * (i as f32 * 0.02), 1.0],
            [0.0, RUN_SPEED_MPS, 0.0],
            0.0,
            RUN_SPEED_MPS,
            0,
        );
        if i == 49 {
            // Last packet delivered before selective PlayerState blackout carries transient combat/climb bits.
            st.flags = pflag::AIM | pflag::MELEE | pflag::CLIMBING;
            st.move_sub = mflag::LADDER;
            st.tasks = TaskSig::from_ids([0x010, 0x089, 0x152, 0x154]);
            st.shots = 10;
        }
        let wire = seal_unreliable(&key, 0, srv_run, next_pkt(), &UnreliableMsg::PlayerState(st));
        let (hdr, pkt) = open_packet(&key, &wire).unwrap();
        assert!(cli_replay.take(&hdr));
        let Packet::Unreliable(UnreliableMsg::PlayerState(decoded)) = pkt else {
            panic!("expected PlayerState");
        };
        track.push(decoded, now_ms);
        last_state_recv = now_ms;
    }

    // Now drop 100% of PlayerState packets for 4600 ms while Pong (1 Hz) and WorldTick (2 Hz)
    // keep the UDP session completely healthy and alive.
    let mut last_link_heard_ms = last_state_recv as u64;
    let mut world_ticks_ok = 0u32;
    let mut pongs_ok = 0u32;
    let start_ms = last_state_recv as u64;

    for offset_ms in (50u64..=4_600).step_by(50) {
        let now_u64 = start_ms + offset_ms;
        if offset_ms.is_multiple_of(500) {
            let wt = UnreliableMsg::WorldTick(WorldTick {
                server_tick: (offset_ms / 33) as u32,
                clock_hour: 12,
                clock_min: 0,
                clock_sec: (offset_ms / 1000) as u8,
                ..WorldTick::default()
            });
            let wire = seal_unreliable(&key, 0, srv_run, next_pkt(), &wt);
            let (hdr, pkt) = open_packet(&key, &wire).unwrap();
            assert!(cli_replay.take(&hdr));
            assert!(matches!(pkt, Packet::Unreliable(UnreliableMsg::WorldTick(_))));
            last_link_heard_ms = now_u64;
            world_ticks_ok += 1;
        }
        if offset_ms.is_multiple_of(1_000) {
            let pong = ReliableMsg::Pong { sent_ms: now_u64 - 20, server_ms: now_u64 };
            srv_rel.enqueue(pong.kind(), encode_reliable_payload(&pong));
            for frame in srv_rel.poll_sends(now_u64) {
                let wire = seal_reliable(&key, 0, srv_run, next_pkt(), &frame);
                let (hdr, pkt) = open_packet(&key, &wire).unwrap();
                assert!(cli_replay.take(&hdr));
                let Packet::Reliable { rel_seq, .. } = pkt else {
                    panic!("expected Reliable Pong");
                };
                assert!(cli_rel.on_receive(rel_seq));
                let (ack, bits) = cli_rel.take_immediate_ack(now_u64).unwrap();
                srv_rel.on_ack(ack, bits);
                last_link_heard_ms = now_u64;
                pongs_ok += 1;
            }
        }

        if matches!(offset_ms, 100 | 250 | 500 | 1_000 | 3_000) {
            let (s, how) = track.sample(now_u64 as f64).expect("still sampled before STALE_MS");
            assert!(matches!(how, Shown::Coasting(_)));
            // Action flags, move_sub, and TaskSig stay intact (no state inference), while
            // stale on-foot velocity/move_speed clear once coasting exhausts past COAST_MS.
            assert!(s.has(pflag::AIM) && s.has(pflag::MELEE) && s.has(pflag::CLIMBING));
            assert_eq!(s.move_sub, mflag::LADDER);
            assert!(s.tasks.contains(0x154));
            if offset_ms <= 250 {
                assert!((s.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);
                assert!((s.move_speed - RUN_SPEED_MPS).abs() < 1e-4);
            } else {
                assert_eq!(s.vel, [0.0; 3]);
                assert_eq!(s.move_speed, 0.0);
            }
        }
    }

    assert!(!srv_rel.has_failed() && !cli_rel.has_failed());
    assert_eq!(srv_rel.pending_len(), 0);
    assert!(world_ticks_ok >= 9 && pongs_ok >= 4);
    assert!(
        (start_ms + 4_600) - last_link_heard_ms <= 500,
        "link remained continuously alive (<= 500 ms since last server packet)"
    );
    // Yet at 4600 ms (> STALE_MS = 4500 ms), Track returns None -> coop-client writes age_ms = u32::MAX
    // -> DLL drops the peer from active_slots and destroys the stand-in while connected!
    assert!(track.sample((start_ms + 4_600) as f64).is_none());

    // Wrapping shot counter survives a 500 ms partial loss, whereas a transient JUMPING pulse is lost.
    let mut tr_pulse = Track::adaptive();
    let s0 = PlayerState { shots: 10, flags: 0, ..mk_state(1, 1000, [0.0; 3], [0.0; 3], 0.0, 0.0, 0) };
    // Dropped at t = 1200 ms: flags = pflag::JUMPING, shots = 12.
    let s2 = PlayerState { shots: 13, flags: 0, ..mk_state(26, 1500, [0.0; 3], [0.0; 3], 0.0, 0.0, 0) };
    tr_pulse.push(s0, 1020.0);
    tr_pulse.push(s2, 1520.0);
    let sampled = tr_pulse.at(1520.0).unwrap();
    assert_eq!(sampled.shots.wrapping_sub(s0.shots), 3, "wrapping shot counter preserves missed shots");
    assert!(!sampled.has(pflag::JUMPING), "transient jump pulse inside dropout is never observed");
}

#[test]
fn probe_duplicate_timestamp_and_out_of_order_inflate_delay_and_bypass_stale() {
    // 1. Sender at 25 FPS (40 ms game ticks) while coop-client sends at 50 Hz (20 ms):
    //    duplicate unpaused time_ms packets must NOT inject fake lateness or inflate delay_ms.
    let mut tr_dup = Track::adaptive();
    let mut seq = 1u32;
    let mut last_fresh_recv = 0.0;
    for tick in 0..50u32 {
        let game_t = 1_000 + tick * 40;
        let y = RUN_SPEED_MPS * (tick as f32 * 0.04);
        let st = mk_state(seq, game_t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0);
        let fresh_recv = f64::from(game_t) + BASE_ONE_WAY_MS;
        tr_dup.push(st, fresh_recv);
        last_fresh_recv = fresh_recv;
        seq += 1;
        // Second 50 Hz send 20 ms later with unchanged game_t (no PAUSED flag):
        let st_dup = PlayerState { seq, ..st };
        tr_dup.push(st_dup, fresh_recv + 20.0);
        assert_eq!(tr_dup.heard_ms(), fresh_recv, "unpaused duplicate time_ms must not bump heard_ms");
        seq += 1;
    }
    assert!(
        (tr_dup.delay_ms() - 17.0).abs() < 0.25,
        "duplicate time_ms on 0-jitter link must keep adaptive delay near 17.0 ms, got {:.2} ms",
        tr_dup.delay_ms()
    );
    let (live_25fps, how_25fps) = tr_dup.sample(last_fresh_recv).expect("25 FPS stream stays alive");
    assert_eq!(how_25fps, Shown::Between);
    assert!((live_25fps.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);

    // 2. Frozen game time_ms WITHOUT pflag::PAUSED resending every 20 ms must NOT refresh heard_ms
    //    forever: it clears stale velocity after COAST_MS and expires past STALE_MS.
    let (mut tr_freeze, newest, last_recv) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
    let clean_freeze_delay = tr_freeze.delay_ms();
    for step in 1..=500u32 {
        let now = last_recv + f64::from(step * 20);
        let dup = PlayerState { seq: newest.seq + step, ..newest };
        tr_freeze.push(dup, now);
    }
    assert_eq!(tr_freeze.heard_ms(), last_recv, "unpaused frozen time_ms must not refresh heard_ms");
    assert!(
        (tr_freeze.delay_ms() - clean_freeze_delay).abs() < 1e-6,
        "unpaused frozen time_ms must not inflate delay_ms: {:.2} vs {:.2}",
        tr_freeze.delay_ms(),
        clean_freeze_delay
    );
    let (clamped_s, clamped_how) = tr_freeze.sample(last_recv + 1_000.0).expect("still inside STALE_MS at 1 s");
    assert_eq!(clamped_how, Shown::Coasting(COAST_MS as u32));
    assert!((clamped_s.pos[1] - 1.05).abs() < 1e-4);
    assert_eq!(clamped_s.vel, [0.0; 3]);
    assert_eq!(clamped_s.move_speed, 0.0);
    assert!(
        tr_freeze.sample(last_recv + STALE_MS + 1.0).is_none(),
        "unpaused frozen time_ms must expire past STALE_MS"
    );
    let far_now = last_recv + 10_000.0;
    assert!(far_now - last_recv > 2.0 * STALE_MS);
    assert!(
        tr_freeze.sample(far_now).is_none(),
        "unpaused frozen time_ms must never bypass STALE_MS at 10 s"
    );

    // 3. Out-of-order late packets (time_ms < last.time_ms) are dropped BEFORE measure(),
    //    keeping adaptive delay clean and newest timestamp monotonic.
    let (mut tr_ooo, newest_ooo, last_recv_ooo) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
    let clean_delay = tr_ooo.delay_ms();
    for i in 1..=20u32 {
        let t_new = newest_ooo.time_ms + i * 20;
        let now_new = last_recv_ooo + f64::from(i * 20);
        tr_ooo.push(
            mk_state(newest_ooo.seq + i * 2, t_new, [0.0, i as f32 * 0.084, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
            now_new,
        );
        if i >= 3 {
            let late_t = t_new - 40; // Older than last.time_ms -> dropped before measure().
            tr_ooo.push(
                mk_state(newest_ooo.seq + i * 2 - 1, late_t, [0.0, 0.0, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
                now_new + 1.0,
            );
            assert_eq!(tr_ooo.newest().unwrap().time_ms, t_new);
            assert_eq!(tr_ooo.heard_ms(), now_new);
        }
    }
    assert!(
        (tr_ooo.delay_ms() - clean_delay).abs() < 0.25,
        "discarded OOO packets must not inflate adaptive delay: {clean_delay:.2} -> {:.2} ms",
        tr_ooo.delay_ms()
    );
}

#[test]
fn probe_sub_threshold_latency_step_causes_prolonged_coasting_without_loss() {
    // 1. At 50 Hz (20 ms), a +120 ms one-way latency step (< SKEW_STEP_RESET_MS = 250 ms)
    //    forces > 1.5 s of continuous Shown::Coasting despite 0% packet loss because
    //    smooth_skew only advances by SKEW_MAX_UP_MS = 0.35 ms/pkt (17.5 ms/s).
    let step_50hz_ms = 120.0;
    assert!(step_50hz_ms < SKEW_STEP_RESET_MS);
    let (mut tr50, newest50, last_recv50) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);

    let mut initial_coast_50 = 0u32;
    let mut recovered_50 = false;
    for i in 1..=200u32 {
        let t = newest50.time_ms + i * SEND_STEP_MS;
        let y = RUN_SPEED_MPS * (i as f32 * 0.02);
        let recv_ms = last_recv50 + f64::from(i * SEND_STEP_MS) + step_50hz_ms;
        tr50.push(
            mk_state(newest50.seq + i, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
            recv_ms,
        );
        let (_, how) = tr50.sample(recv_ms).unwrap();
        if !recovered_50 {
            if matches!(how, Shown::Coasting(_)) {
                initial_coast_50 += 1;
            } else {
                recovered_50 = true;
            }
        }
    }
    assert!(
        initial_coast_50 >= 75 && recovered_50,
        "50 Hz +120 ms step: expected >= 75 coast ticks (1.5 s) before recovery, got {initial_coast_50} (recovered={recovered_50})"
    );

    // 2. At 30 Hz (33 ms, matching documented 30 Hz stream / slower hosts), a +180 ms latency step
    //    (< SKEW_STEP_RESET_MS = 250 ms) exceeds what delay_ms + slow skew (10.6 ms/s) can absorb
    //    before FASTEST_WINDOW_MS (2500 ms) expires and collapses delay_ms back toward 17 ms.
    //    Result: continuous Shown::Coasting for > 10 seconds with ZERO packet loss!
    let step_30hz_ms = 180.0;
    assert!(step_30hz_ms < SKEW_STEP_RESET_MS);
    let mut tr30 = Track::adaptive();
    let mut last_t = 1_000u32;
    let mut last_r = 1_020.0f64;
    for i in 0..60u32 {
        last_t = 1_000 + i * 33;
        last_r = f64::from(last_t) + BASE_ONE_WAY_MS;
        let y = RUN_SPEED_MPS * (f64::from(i * 33) as f32 / 1000.0);
        tr30.push(mk_state(i + 1, last_t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0), last_r);
    }

    let mut coast_ticks_30 = 0u32;
    let total_ticks_30 = 330u32; // ~10.89 seconds at 30 Hz.
    for i in 1..=total_ticks_30 {
        let t = last_t + i * 33;
        let y = RUN_SPEED_MPS * (f64::from((60 + i) * 33) as f32 / 1000.0);
        let recv_ms = last_r + f64::from(i * 33) + step_30hz_ms;
        tr30.push(mk_state(60 + i, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0), recv_ms);
        let (_, how) = tr30.sample(recv_ms).unwrap();
        if matches!(how, Shown::Coasting(_)) {
            coast_ticks_30 += 1;
        }
    }
    assert!(
        coast_ticks_30 >= 300,
        "30 Hz +180 ms step (< {SKEW_STEP_RESET_MS} ms) with FASTEST_WINDOW_MS={FASTEST_WINDOW_MS}: expected >= 300 coast ticks (~10 s) with 0% loss, got {coast_ticks_30}/{total_ticks_30}"
    );
}

#[test]
fn probe_shared_replay_window_drops_reordered_player_state_under_mixed_traffic() {
    let key = Key::from_secret("replay-window-audit");
    let srv_run = 42u32;
    let mut guard = ReplayGuard::default();

    // Packet #100 is a PlayerState delayed in flight while packets #101..=#164 (64 mixed
    // WorldTick / PopPedBatch / VehicleState / PedPose / PlayerState datagrams) arrive first.
    let delayed_st = mk_state(100, 3_000, [0.0, 12.6, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0);
    let delayed_wire = seal_unreliable(&key, 0, srv_run, 100, &UnreliableMsg::PlayerState(delayed_st));

    for num in 101..=164u32 {
        let wt = UnreliableMsg::WorldTick(WorldTick { server_tick: num, ..WorldTick::default() });
        let wire = seal_unreliable(&key, 0, srv_run, num, &wt);
        let (hdr, _) = open_packet(&key, &wire).unwrap();
        assert!(guard.take(&hdr));
    }

    // Packet #100 is now exactly 64 behind #164 -> silently rejected by ReplayWindow.
    let (delayed_hdr, _) = open_packet(&key, &delayed_wire).unwrap();
    assert!(
        !guard.take(&delayed_hdr),
        "PlayerState reordered 64 datagrams behind mixed traffic is rejected by shared ReplayGuard"
    );

    // Packet #101's neighbor #102 arriving 62 behind #164 would still be accepted if unseen.
    let mut guard2 = ReplayGuard::default();
    let wt_head = seal_unreliable(&key, 0, srv_run, 164, &UnreliableMsg::WorldTick(WorldTick::default()));
    assert!(guard2.take(&open_packet(&key, &wt_head).unwrap().0));
    let near_wire = seal_unreliable(&key, 0, srv_run, 101, &UnreliableMsg::PlayerState(delayed_st));
    assert!(guard2.take(&open_packet(&key, &near_wire).unwrap().0), "63 behind is accepted");
    assert!(!guard2.take(&delayed_hdr), "64 behind is rejected");
}

#[test]
fn probe_pose_buffer_age_visibility_vs_track_coasting_cap() {
    let mut pose_buf = PoseBuffer::default();
    let p0 = PedPoseState {
        entity_kind: PoseEntityKind::Player,
        net_id: 2,
        seq: 1,
        time_ms: 1_000,
        bones: vec![PackedBone { bone_id: 1, quat: 0 }],
        ..PedPoseState::default()
    };
    let p1 = PedPoseState { seq: 2, time_ms: 1_020, ..p0.clone() };
    pose_buf.push(1_020, p0);
    pose_buf.push(1_040, p1);

    // PoseBuffer never extrapolates and reports exact unbounded age_ms across 0..=3000 ms (and > STALE_MS).
    for &dt_ms in &AUDIT_HORIZONS_MS {
        let (_, age_ms) = pose_buf.sample(1_040 + u64::from(dt_ms), 20).unwrap();
        assert_eq!(age_ms, dt_ms);
    }
    let (_, age_5s) = pose_buf.sample(1_040 + 5_000, 20).unwrap();
    assert_eq!(age_5s, 5_000);

    // Contrast with Track: Shown::Coasting caps its reported ms at 250 for 500/1000/3000 ms,
    // hides silence duration inside Shown, and returns None past STALE_MS (4500 ms).
    let (tr, _, last_recv) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
    for &dt_ms in &[500u32, 1000, 3000] {
        let (_, how) = tr.sample(last_recv + f64::from(dt_ms)).unwrap();
        assert_eq!(how, Shown::Coasting(COAST_MS as u32));
    }
    assert!(tr.sample(last_recv + 5_000.0).is_none());
}

#[test]
fn probe_packet_loss_without_jitter_never_raises_adaptive_delay() {
    // Under zero-jitter partial PlayerState loss (50% = 40 ms spacing, 80% = 100 ms spacing),
    // surviving packets all share identical skew -> p90 lateness stays 0.0 ms -> adaptive_target
    // stays pinned at 17.0 ms, so the buffer repeatedly starves into Shown::Coasting instead of
    // widening delay_ms to bridge packet loss.
    for &(label, keep_every, min_coast_pct) in &[
        ("loss_50pct_40ms_gap", 2u32, 40.0f64),
        ("loss_80pct_100ms_gap", 5u32, 75.0f64),
    ] {
        let (mut tr, newest, last_recv) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
        let mut total_samples = 0u32;
        let mut coast_samples = 0u32;

        // Run 3000 ms of steady 50 Hz motion with deterministic partial loss (0 ms arrival jitter),
        // sampling every 10 ms (matching the DLL's 100 Hz tick rate).
        let mut next_pkt = 1u32;
        for step in 1..=300u32 {
            let elapsed_ms = step * 10;
            let now = last_recv + f64::from(elapsed_ms);
            while next_pkt * SEND_STEP_MS <= elapsed_ms {
                if next_pkt.is_multiple_of(keep_every) {
                    let t = newest.time_ms + next_pkt * SEND_STEP_MS;
                    let y = RUN_SPEED_MPS * (f64::from(next_pkt * SEND_STEP_MS) as f32 / 1000.0);
                    tr.push(
                        mk_state(newest.seq + next_pkt, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
                        last_recv + f64::from(next_pkt * SEND_STEP_MS),
                    );
                }
                next_pkt += 1;
            }
            let (_, how) = tr.sample(now).unwrap();
            total_samples += 1;
            if matches!(how, Shown::Coasting(_)) {
                coast_samples += 1;
            }
        }

        let coast_pct = (f64::from(coast_samples) / f64::from(total_samples)) * 100.0;
        assert!(
            (tr.delay_ms() - 17.0).abs() < 0.25,
            "{label}: adaptive delay stayed pinned at {:.2} ms despite heavy loss",
            tr.delay_ms()
        );
        assert!(
            coast_pct >= min_coast_pct,
            "{label}: expected >= {min_coast_pct:.0}% coasting ticks, got {coast_pct:.1}% ({coast_samples}/{total_samples})"
        );
    }
}

#[test]
fn regression_preserves_genuine_pause_restarts_vehicle_swim_jump_and_pose_coexistence() {
    // 1. Genuine PAUSED player with frozen time_ms stays alive past 2 * STALE_MS,
    //    never drifts, never inflates adaptive delay, and resumes cleanly on unpause.
    let (mut tr_pause, newest, last_recv) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
    let delay_before_pause = tr_pause.delay_ms();
    let paused = PlayerState {
        seq: newest.seq + 1,
        flags: pflag::PAUSED,
        vel: [0.0; 3],
        move_speed: 0.0,
        ..newest
    };
    for step in 1..=20u32 {
        let now = last_recv + f64::from(step * 500);
        tr_pause.push(PlayerState { seq: newest.seq + step, ..paused }, now);
    }
    let after_10s = last_recv + 10_000.0;
    let (ps, _) = tr_pause.sample(after_10s).expect("genuinely paused player must stay alive");
    assert!(ps.has(pflag::PAUSED));
    assert_eq!(ps.pos, newest.pos, "paused player must not coast away");
    assert_eq!(ps.vel, [0.0; 3]);
    assert_eq!(ps.move_speed, 0.0);
    assert!(
        (tr_pause.delay_ms() - delay_before_pause).abs() < 1e-6,
        "paused keepalives must not inflate adaptive delay"
    );
    // Unpause with advancing game time_ms: resumes smooth Between walking without fake jitter.
    for i in 1..=15u32 {
        let t = newest.time_ms + i * SEND_STEP_MS;
        let now = after_10s + f64::from(i * SEND_STEP_MS);
        let y = RUN_SPEED_MPS * (i as f32 * 0.02);
        tr_pause.push(mk_state(newest.seq + 20 + i, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0), now);
    }
    let (resumed, how) = tr_pause.sample(after_10s + 300.0).unwrap();
    assert_eq!(how, Shown::Between);
    assert!(!resumed.has(pflag::PAUSED));
    assert!((resumed.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);
    assert!((tr_pause.delay_ms() - delay_before_pause).abs() < 0.5);

    // 2. Remote clock restart (time_ms jumps back >= 10 s) resets cleanly after exhausted coasting.
    let mut tr_restart = Track::adaptive();
    for i in 0..30u32 {
        let t = 20_000 + i * SEND_STEP_MS;
        let y = RUN_SPEED_MPS * (i as f32 * 0.02);
        tr_restart.push(mk_state(i + 1, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0), f64::from(t) + 20.0);
    }
    let pre_restart_now = 20_000.0 + 29.0 * 20.0 + 20.0 + 600.0;
    let (exhausted, _) = tr_restart.sample(pre_restart_now).unwrap();
    assert_eq!(exhausted.vel, [0.0; 3]);
    assert_eq!(exhausted.move_speed, 0.0);
    for i in 0..5u32 {
        let t = 100 + i * SEND_STEP_MS;
        let now = pre_restart_now + 100.0 + f64::from(i * SEND_STEP_MS);
        tr_restart.push(mk_state(100 + i, t, [10.0, i as f32 * 0.084, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0), now);
    }
    let (restarted, how_r) = tr_restart.sample(pre_restart_now + 180.0).unwrap();
    assert_eq!(how_r, Shown::Between);
    assert!((restarted.pos[0] - 10.0).abs() < 1e-4);
    assert!((restarted.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);
    assert!((restarted.move_speed - RUN_SPEED_MPS).abs() < 1e-4);

    // 3. Non-ground locomotion flags (vehicle, on-deck, swimming, jumping, falling) keep their vel/move_speed past COAST_MS.
    for &(label, flag) in &[
        ("in_vehicle", pflag::IN_VEHICLE),
        ("on_deck", pflag::ON_DECK),
        ("swimming", pflag::SWIMMING),
        ("jumping", pflag::JUMPING),
        ("falling", pflag::FALLING),
    ] {
        let (tr_mode, _, recv_mode) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, flag, 1.5);
        for &dt_ms in &[500u32, 1000] {
            let (s, how) = tr_mode.sample(recv_mode + f64::from(dt_ms)).unwrap();
            assert_eq!(how, Shown::Coasting(COAST_MS as u32), "{label} dt={dt_ms}");
            assert!(s.has(flag), "{label} dt={dt_ms} preserves flag");
            assert!((s.vel[1] - RUN_SPEED_MPS).abs() < 1e-4, "{label} dt={dt_ms} preserves vy: {:?}", s.vel);
            assert!((s.vel[2] - 1.5).abs() < 1e-4, "{label} dt={dt_ms} preserves vz: {:?}", s.vel);
            assert!((s.move_speed - RUN_SPEED_MPS).abs() < 1e-4, "{label} dt={dt_ms} preserves move_speed");
        }
    }

    // 4. Shared VehicleTrack preserves vehicle coasting and keepalive liveness while ignoring duplicate/OOO jitter.
    let mut vt = VehicleTrack::adaptive();
    for i in 0..50u32 {
        let t = 1_000 + i * SEND_STEP_MS;
        let v = VehicleState {
            net_id: 1,
            owner_id: 1,
            time_ms: t,
            pos: [0.0, 15.0 * (i as f32 * 0.02), 1.0],
            vel: [0.0, 15.0, 0.0],
            ..VehicleState::default()
        };
        vt.push(v, f64::from(t) + 20.0);
    }
    let clean_v_delay = vt.delay_ms();
    assert!((VEHICLE_ADAPTIVE_MIN_MS..32.0).contains(&clean_v_delay));
    let last_v = *vt.newest().unwrap();
    let last_v_recv = f64::from(last_v.time_ms) + 20.0;
    // Duplicate keepalive + older OOO sample must not inflate VehicleTrack delay_ms.
    vt.push(VehicleState { time_ms: last_v.time_ms - 40, ..last_v }, last_v_recv + 25.0);
    vt.push(last_v, last_v_recv + 500.0);
    assert!((vt.delay_ms() - clean_v_delay).abs() < 1e-6, "duplicate/OOO VehicleState must not inflate delay");
    let (v_coast, v_how) = vt.sample(last_v_recv + 500.0).expect("vehicle keepalive keeps track alive");
    assert_eq!(v_how, Shown::Coasting(VEHICLE_COAST_MS as u32));
    assert!((v_coast.vel[1] - 15.0).abs() < 1e-4, "VehicleTrack velocity preserved");

    // 5. Coexistence with PedPose (PoseBuffer): Track clears stale velocity past COAST_MS while PoseBuffer
    //    stays live with exact age_ms and clean pose_delay_ms, and both recover smoothly on resumption.
    let (mut tr_pose, newest_p, recv_p) = warm_straight_track(DelayMode::Adaptive, RUN_SPEED_MPS, 0, 0.0);
    let mut pose_buf = PoseBuffer::default();
    let base_pose = PedPoseState {
        entity_kind: PoseEntityKind::Player,
        net_id: 2,
        seq: 1,
        time_ms: newest_p.time_ms,
        bones: vec![PackedBone { bone_id: 1, quat: 0 }],
        ..PedPoseState::default()
    };
    pose_buf.push(recv_p as u64, base_pose.clone());
    // During a 500 ms PlayerState outage where pose packets still arrive, Track zeroes vel/move_speed while Pose stays fresh.
    pose_buf.push(recv_p as u64 + 480, PedPoseState { seq: 2, time_ms: newest_p.time_ms + 480, ..base_pose.clone() });
    let pose_delay = tr_pose.delay_ms().round().clamp(20.0, 250.0) as u64;
    let (st_500, _) = tr_pose.sample(recv_p + 500.0).unwrap();
    let (sampled_pose, pose_age) = pose_buf.sample(recv_p as u64 + 500, pose_delay).unwrap();
    assert_eq!(st_500.vel, [0.0; 3]);
    assert_eq!(st_500.move_speed, 0.0);
    assert_eq!(sampled_pose.bones.len(), 1);
    assert_eq!(pose_age, 20);
    // Resumption restores live Track velocity alongside PoseBuffer.
    tr_pose.push(
        mk_state(newest_p.seq + 26, newest_p.time_ms + 520, [0.0, 2.184, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
        recv_p + 520.0,
    );
    let (st_res, how_res) = tr_pose.sample(recv_p + 520.0).unwrap();
    assert_eq!(how_res, Shown::Between);
    assert!((st_res.vel[1] - RUN_SPEED_MPS).abs() < 1e-4);
}

#[test]
fn regression_adaptive_delay_and_out_of_order_session_stream() {
    // 1. Genuine network jitter on monotonic packets MUST still raise adaptive delay,
    //    and clean packets afterward must allow it to slew back down.
    let mut tr_jit = Track::adaptive();
    for i in 0..80u32 {
        let t = 1_000 + i * SEND_STEP_MS;
        let jitter = if i % 4 == 3 { 45.0 } else { 0.0 };
        let y = RUN_SPEED_MPS * (i as f32 * 0.02);
        tr_jit.push(
            mk_state(i + 1, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
            f64::from(t) + BASE_ONE_WAY_MS + jitter,
        );
    }
    let jittered_delay = tr_jit.delay_ms();
    assert!(
        jittered_delay > 45.0,
        "genuine jitter on monotonic packets must raise adaptive delay, got {jittered_delay:.2} ms"
    );
    for i in 80..360u32 {
        let t = 1_000 + i * SEND_STEP_MS;
        let y = RUN_SPEED_MPS * (i as f32 * 0.02);
        tr_jit.push(
            mk_state(i + 1, t, [0.0, y, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0),
            f64::from(t) + BASE_ONE_WAY_MS,
        );
    }
    assert!(
        tr_jit.delay_ms() < jittered_delay - 20.0 && (tr_jit.delay_ms() - 17.0).abs() < 1.0,
        "adaptive delay must recover on clean packets: {jittered_delay:.2} -> {:.2} ms",
        tr_jit.delay_ms()
    );

    // 2. Sealed-packet session with out-of-order delivery across walk, 90 deg turn, stop,
    //    partial outage, and resumption (with delayed pre-outage packets arriving after resume).
    let key = Key::from_secret("loco-ooo-session");
    let srv_run = 0x7711_0001u32;
    let mut replay = ReplayGuard::default();
    let mut track = Track::adaptive();
    let mut pkt_num = 1u32;
    let mut seal_msg = |msg: &UnreliableMsg| {
        let n = pkt_num;
        pkt_num += 1;
        seal_unreliable(&key, 0, srv_run, n, msg)
    };
    let mut deliver = |wire: &[u8], now_ms: f64, tr: &mut Track| {
        let (hdr, pkt) = open_packet(&key, wire).unwrap();
        assert!(replay.take(&hdr), "fresh unseen packet must pass ReplayGuard");
        if let Packet::Unreliable(UnreliableMsg::PlayerState(st)) = pkt {
            tr.push(st, now_ms);
        }
    };

    // Phase A: Walk straight (+Y) with alternating pairs reordered (N+1 arrives before N).
    let mut t = 1_000u32;
    let mut pos = [0.0f32, 0.0, 1.0];
    let mut seq = 1u32;
    for pair in 0..25u32 {
        let t0 = t;
        let t1 = t + SEND_STEP_MS;
        let y0 = pos[1] + RUN_SPEED_MPS * 0.02;
        let y1 = y0 + RUN_SPEED_MPS * 0.02;
        let w0 = seal_msg(&UnreliableMsg::PlayerState(mk_state(seq, t0, [0.0, y0, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0)));
        let w1 = seal_msg(&UnreliableMsg::PlayerState(mk_state(seq + 1, t1, [0.0, y1, 1.0], [0.0, RUN_SPEED_MPS, 0.0], 0.0, RUN_SPEED_MPS, 0)));
        seq += 2;
        t += 2 * SEND_STEP_MS;
        pos[1] = y1;
        if pair >= 10 && pair % 2 == 1 {
            // Reordered: newer packet w1 arrives first, older w0 arrives 2 ms later.
            deliver(&w1, f64::from(t1) + BASE_ONE_WAY_MS, &mut track);
            deliver(&w0, f64::from(t1) + BASE_ONE_WAY_MS + 2.0, &mut track);
        } else {
            deliver(&w0, f64::from(t0) + BASE_ONE_WAY_MS, &mut track);
            deliver(&w1, f64::from(t1) + BASE_ONE_WAY_MS, &mut track);
        }
    }
    assert!(
        (track.delay_ms() - 17.0).abs() < 0.5,
        "reordered sealed session packets must not inflate adaptive delay: {:.2} ms",
        track.delay_ms()
    );

    // Phase B: 90 deg left turn (-X, heading FRAC_PI_2), then crisp stop.
    for _ in 0..10u32 {
        pos[0] -= RUN_SPEED_MPS * 0.02;
        let w = seal_msg(&UnreliableMsg::PlayerState(mk_state(seq, t, pos, [-RUN_SPEED_MPS, 0.0, 0.0], FRAC_PI_2, RUN_SPEED_MPS, 0)));
        deliver(&w, f64::from(t) + BASE_ONE_WAY_MS, &mut track);
        seq += 1;
        t += SEND_STEP_MS;
    }
    let (turned, how_turn) = track.sample(f64::from(t - SEND_STEP_MS) + BASE_ONE_WAY_MS).unwrap();
    assert_eq!(how_turn, Shown::Between);
    assert!(ang_diff_rad(turned.heading, FRAC_PI_2) < 0.05);
    assert!(turned.vel[0] < -3.5);

    // Stop cleanly (2 packets at vel = 0) and confirm zero drift.
    let stop_pos = pos;
    for _ in 0..3u32 {
        let w = seal_msg(&UnreliableMsg::PlayerState(mk_state(seq, t, stop_pos, [0.0; 3], FRAC_PI_2, 0.0, 0)));
        deliver(&w, f64::from(t) + BASE_ONE_WAY_MS, &mut track);
        seq += 1;
        t += SEND_STEP_MS;
    }
    let (stopped, _) = track.sample(f64::from(t - SEND_STEP_MS) + BASE_ONE_WAY_MS).unwrap();
    assert_eq!(stopped.vel, [0.0; 3]);
    assert_eq!(stopped.move_speed, 0.0);
    assert!((stopped.pos[0] - stop_pos[0]).abs() < 0.02);

    // Phase C: Start running again, hold one pre-outage packet in flight, suffer a 600 ms
    // partial PlayerState outage while WorldTick keeps flowing, then resume + deliver the late packet.
    let mut delayed_pre_outage = Vec::new();
    let mut last_before_outage_t = t;
    for step in 0..5u32 {
        pos[0] -= RUN_SPEED_MPS * 0.02;
        let st = mk_state(seq, t, pos, [-RUN_SPEED_MPS, 0.0, 0.0], FRAC_PI_2, RUN_SPEED_MPS, 0);
        let w = seal_msg(&UnreliableMsg::PlayerState(st));
        if step == 3 {
            delayed_pre_outage = w;
        } else {
            deliver(&w, f64::from(t) + BASE_ONE_WAY_MS, &mut track);
            last_before_outage_t = t;
        }
        seq += 1;
        t += SEND_STEP_MS;
    }
    let outage_start_recv = f64::from(last_before_outage_t) + BASE_ONE_WAY_MS;
    // WorldTick keeps the link alive during the 600 ms PlayerState blackout.
    let wt_wire = seal_msg(&UnreliableMsg::WorldTick(WorldTick { server_tick: 50, ..WorldTick::default() }));
    deliver(&wt_wire, outage_start_recv + 500.0, &mut track);
    let (during_500, how_500) = track.sample(outage_start_recv + 500.0).unwrap();
    assert_eq!(how_500, Shown::Coasting(COAST_MS as u32));
    assert_eq!(during_500.vel, [0.0; 3], "stale velocity must clear during 600 ms partial outage");
    assert_eq!(during_500.move_speed, 0.0);

    // Resume after 600 ms, then deliver the delayed pre-outage packet: must not rewind or inflate delay.
    let resume_t = last_before_outage_t + 600;
    let resume_pos = [pos[0] - RUN_SPEED_MPS * 0.6, pos[1], pos[2]];
    let w_resume = seal_msg(&UnreliableMsg::PlayerState(mk_state(seq + 30, resume_t, resume_pos, [-RUN_SPEED_MPS, 0.0, 0.0], FRAC_PI_2, RUN_SPEED_MPS, 0)));
    let resume_recv = f64::from(resume_t) + BASE_ONE_WAY_MS;
    let delay_before_late = track.delay_ms();
    deliver(&w_resume, resume_recv, &mut track);
    deliver(&delayed_pre_outage, resume_recv + 3.0, &mut track);
    assert_eq!(track.newest().unwrap().time_ms, resume_t, "delayed pre-outage packet must not rewind track");
    assert!(
        (track.delay_ms() - delay_before_late).abs() < 0.5,
        "delayed pre-outage packet must not inflate adaptive delay"
    );
    let (after_resume, how_resume) = track.sample(resume_recv).unwrap();
    assert_eq!(how_resume, Shown::Between);
    assert!((after_resume.vel[0] + RUN_SPEED_MPS).abs() < 1e-4, "resumption restores live velocity");
    assert!((after_resume.move_speed - RUN_SPEED_MPS).abs() < 1e-4);
}
