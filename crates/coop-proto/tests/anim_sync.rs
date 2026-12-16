//! Deterministic Beta.2 animation synchronization test suite across 20 / 120 / 250 ms
//! RTT, jitter, packet loss, reordering, pauses, reconnects, brief & simultaneous
//! activations, re-entry, explicit cancellation without duplicates, and strict
//! security / Beta.1 fallback boundaries.

use std::collections::VecDeque;

use coop_proto::anim::{
    ActionKind, ActionPhase, ActionRecord, AnimCoverageMeter, AnimLayer, AnimLayerSnapshot,
    IngestOutcome, LayerCommand, LocalAnimObservation, MAX_ANIM_WIRE_BYTES,
    ReceiverAnimReconciler, SenderAnimTracker, TASK_AIM_FIRE_ID, TASK_MELEE_ACTION_ID,
    TASK_MELEE_COMBAT_ID, TASK_RELOAD_ID, anim_flag, decode_anim_snapshot, encode_anim_snapshot,
    snap_flag,
};
use coop_proto::interp::{DelayMode, Track};
use coop_proto::{DecodeError, PlayerState, TaskSig, mflag, pflag};

const VERIFIED_PISTOL: u32 = 0x362c_337e;
const VERIFIED_MELEE_ACTION: u32 = 0x1368_4847;
const VERIFIED_SCENARIO_SMOKING: u32 = 0xe6b7_7638;
const SYNTHETIC_TEST_CLIPSET: u32 = 0x1122_3344;

struct NetProfile {
    name: &'static str,
    one_way_ms: u64,
    jitter_span_ms: u64,
    drop_mod: u32,
    burst_at_tick: u32,
    burst_len: u32,
}

struct InFlight {
    deliver_ms: u64,
    pkt_num: u32,
    bytes: Vec<u8>,
}

/// Runs a deterministic 50 Hz (20 ms step) sender -> encoded wire -> lossy/jittered/reordered
/// channel -> decoder -> receiver -> coverage meter simulation.
fn run_wan_profile(profile: &NetProfile) -> AnimCoverageMeter {
    let mut tx = SenderAnimTracker::new(42);
    let mut rx = ReceiverAnimReconciler::new();
    let mut meter = AnimCoverageMeter::default();
    let mut wire: VecDeque<InFlight> = VecDeque::new();
    let mut pkt_num = 0u32;

    // 0..=4000 ms at 20 ms step (201 ticks), plus 600 ms tail drain at end.
    for tick in 0..=230u32 {
        let now_ms = u64::from(tick) * 20;

        if tick <= 200 {
            let obs = match now_ms {
                // 0..200: steady ground sprint
                0..=199 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    ..LocalAnimObservation::default()
                },
                // 200..260 (60 ms brief jump #1 — right across burst loss!)
                200..=259 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    full_kind: ActionKind::Jump,
                    ..LocalAnimObservation::default()
                },
                // 260..320 (60 ms ground gap)
                260..=319 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    ..LocalAnimObservation::default()
                },
                // 320..400 (80 ms brief jump #2 — rapid re-entry!)
                320..=399 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    full_kind: ActionKind::Jump,
                    ..LocalAnimObservation::default()
                },
                // 400..900: 3 simultaneous orthogonal layers: Move + Clipset + Aim
                400..=899 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    stance_kind: ActionKind::Clipset,
                    stance_hash: SYNTHETIC_TEST_CLIPSET,
                    upper_kind: ActionKind::Aim,
                    upper_hash: VERIFIED_PISTOL,
                    ..LocalAnimObservation::default()
                },
                // 900..1500: 3 simultaneous layers: Move + Clipset + Reload (handover from Aim)
                900..=1499 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    stance_kind: ActionKind::Clipset,
                    stance_hash: SYNTHETIC_TEST_CLIPSET,
                    upper_kind: ActionKind::Reload,
                    upper_hash: VERIFIED_PISTOL,
                    ..LocalAnimObservation::default()
                },
                // 1500..1620: Melee swing #1 WITH Clipset still active (no hash collision!)
                1500..=1619 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    stance_kind: ActionKind::Clipset,
                    stance_hash: SYNTHETIC_TEST_CLIPSET,
                    full_kind: ActionKind::MeleeSwing,
                    full_hash: VERIFIED_MELEE_ACTION,
                    ..LocalAnimObservation::default()
                },
                // 1620..1660: 40 ms brief idle between swings
                1620..=1659 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    stance_kind: ActionKind::Clipset,
                    stance_hash: SYNTHETIC_TEST_CLIPSET,
                    ..LocalAnimObservation::default()
                },
                // 1660..1780: Melee swing #2 (rapid re-entry!)
                1660..=1779 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    stance_kind: ActionKind::Clipset,
                    stance_hash: SYNTHETIC_TEST_CLIPSET,
                    full_kind: ActionKind::MeleeSwing,
                    full_hash: VERIFIED_MELEE_ACTION,
                    ..LocalAnimObservation::default()
                },
                // 1780..2200: Scenario start & hold
                1780..=2199 => LocalAnimObservation {
                    full_kind: ActionKind::Scenario,
                    full_hash: VERIFIED_SCENARIO_SMOKING,
                    ..LocalAnimObservation::default()
                },
                // 2200..2500: Abrupt interruption by Ragdoll (cancels Scenario cleanly)
                2200..=2499 => LocalAnimObservation {
                    base_kind: ActionKind::Ragdoll,
                    full_abrupt_cancel: true,
                    ..LocalAnimObservation::default()
                },
                // 2500..2600: Brief 100 ms Vault impulse
                2500..=2599 => LocalAnimObservation {
                    base_kind: ActionKind::Move,
                    full_kind: ActionKind::Vault,
                    ..LocalAnimObservation::default()
                },
                // 2600..3100: Shared vehicle seat + concurrent drive-by Aim + FireBurst
                2600..=2799 => LocalAnimObservation {
                    base_kind: ActionKind::VehicleSeat,
                    base_hash: 0xff,
                    upper_kind: ActionKind::Aim,
                    upper_hash: VERIFIED_PISTOL,
                    ..LocalAnimObservation::default()
                },
                2800..=2879 => LocalAnimObservation {
                    base_kind: ActionKind::VehicleSeat,
                    base_hash: 0xff,
                    upper_kind: ActionKind::FireBurst,
                    upper_hash: VERIFIED_PISTOL,
                    upper_retrigger: now_ms == 2840,
                    ..LocalAnimObservation::default()
                },
                2880..=3099 => LocalAnimObservation {
                    base_kind: ActionKind::VehicleSeat,
                    base_hash: 0xff,
                    upper_kind: ActionKind::Aim,
                    upper_hash: VERIFIED_PISTOL,
                    ..LocalAnimObservation::default()
                },
                // 3100..3500: Abruptly aborted 40 ms scenario (should cancel cleanly without duplicate)
                3100..=3139 => LocalAnimObservation {
                    full_kind: ActionKind::Scenario,
                    full_hash: VERIFIED_SCENARIO_SMOKING,
                    ..LocalAnimObservation::default()
                },
                3140..=3299 => LocalAnimObservation {
                    full_abrupt_cancel: true,
                    ..LocalAnimObservation::default()
                },
                // 3300..4000: Clean idle settle
                _ => LocalAnimObservation::default(),
            };

            let snap = tx.step(now_ms, &obs);
            assert!(snap.is_well_formed(), "{}: invalid sender snapshot at t={now_ms}", profile.name);
            meter.record_sender(now_ms, &snap);

            let bytes = encode_anim_snapshot(&snap).expect("encode compact anim snapshot");
            assert!(
                bytes.len() <= MAX_ANIM_WIRE_BYTES,
                "{}: encoded {} B > cap {MAX_ANIM_WIRE_BYTES}",
                profile.name,
                bytes.len()
            );

            pkt_num += 1;
            let in_burst = tick >= profile.burst_at_tick && tick < profile.burst_at_tick + profile.burst_len;
            let periodic_drop = profile.drop_mod > 0 && pkt_num.is_multiple_of(profile.drop_mod);
            if !in_burst && !periodic_drop {
                // Deterministic pseudo-jitter causing genuine out-of-order arrivals on 120/250 ms links.
                let jitter = if profile.jitter_span_ms == 0 {
                    0
                } else {
                    (u64::from(pkt_num) * 37) % (profile.jitter_span_ms + 1)
                };
                wire.push_back(InFlight {
                    deliver_ms: now_ms + profile.one_way_ms + jitter,
                    pkt_num,
                    bytes,
                });
            }
        }

        // Deliver all packets due by now_ms (may arrive out of order due to jitter!).
        let mut due = Vec::new();
        let mut keep = VecDeque::new();
        while let Some(p) = wire.pop_front() {
            if p.deliver_ms <= now_ms {
                due.push(p);
            } else {
                keep.push_back(p);
            }
        }
        wire = keep;

        let est_one_way = (profile.one_way_ms + profile.jitter_span_ms / 2).min(u64::from(u16::MAX)) as u16;
        for p in due {
            let decoded = decode_anim_snapshot(&p.bytes).expect("decode wire anim snapshot");
            let outcome = rx.ingest(Some(p.pkt_num), now_ms, est_one_way, &decoded);
            assert!(
                matches!(outcome, IngestOutcome::Accepted | IngestOutcome::DroppedOutOfOrder),
                "{}: unexpected ingest outcome {outcome:?}",
                profile.name
            );
        }

        let dirs = rx.step(now_ms);
        meter.record_receiver(now_ms, 42, &dirs);
    }

    meter
}

#[test]
fn wan_matrix_20_120_250ms_with_jitter_loss_and_reordering_preserves_brief_simultaneous_and_reentry_with_zero_duplicates() {
    let profiles = [
        NetProfile {
            name: "LAN_20ms",
            one_way_ms: 10,
            jitter_span_ms: 4,
            drop_mod: 37,
            burst_at_tick: 10, // drops 200..220 ms (onset of Jump #1)
            burst_len: 2,
        },
        NetProfile {
            name: "WAN_120ms",
            one_way_ms: 60,
            jitter_span_ms: 26,
            drop_mod: 13,
            burst_at_tick: 10, // drops 200..240 ms (entire onset of 60 ms Jump #1)
            burst_len: 3,
        },
        NetProfile {
            name: "WAN_250ms",
            one_way_ms: 125,
            jitter_span_ms: 44,
            drop_mod: 9,       // ~11% random loss + reordering
            burst_at_tick: 10, // drops 200..260 ms (ALL 3 active packets of 60 ms Jump #1!)
            burst_len: 3,
        },
    ];

    for p in &profiles {
        let meter = run_wan_profile(p);

        assert_eq!(meter.duplicate_starts(), 0, "{}: zero duplicate Start emissions allowed", p.name);
        assert_eq!(meter.duplicate_closes(), 0, "{}: zero duplicate End/Cancel emissions allowed", p.name);
        assert_eq!(meter.stale_latches, 0, "{}: zero stale finite latches allowed", p.name);

        // Both brief jumps (including 60 ms Jump #1 across a 3-packet burst drop!) must be delivered.
        let jumps = meter.per_kind.get(&ActionKind::Jump).copied().unwrap_or_default();
        assert_eq!(jumps.sent_episodes, 2, "{}: expected 2 jump episodes", p.name);
        assert_eq!(
            jumps.delivered_episodes, 2,
            "{}: both brief jumps must survive via redundant edge trail, got {jumps:?}",
            p.name
        );

        // Back-to-back melee re-entry (2 swings separated by 40 ms) must deliver both distinct episodes.
        let melee = meter.per_kind.get(&ActionKind::MeleeSwing).copied().unwrap_or_default();
        assert_eq!(melee.sent_episodes, 2, "{}: expected 2 melee episodes", p.name);
        assert_eq!(melee.delivered_episodes, 2, "{}: both melee swings must arrive cleanly", p.name);

        // Concurrent clipset + reload + aim + vault + vehicle seat must all be delivered.
        for kind in [
            ActionKind::Move,
            ActionKind::Clipset,
            ActionKind::Aim,
            ActionKind::Reload,
            ActionKind::Vault,
            ActionKind::Ragdoll,
            ActionKind::VehicleSeat,
            ActionKind::FireBurst,
        ] {
            let kc = meter.per_kind.get(&kind).copied().unwrap_or_default();
            assert!(
                kc.delivered_episodes >= 1,
                "{}: expected {kind:?} to be delivered, got {kc:?}",
                p.name
            );
        }

        // Simultaneous multi-layer execution must be verified on receiver.
        assert!(meter.concurrent_ticks_sent >= 40, "{}: sender concurrent ticks", p.name);
        assert!(
            meter.concurrent_ticks_matched >= 30,
            "{}: receiver must preserve concurrent multi-layer overlap, got {}/{}",
            p.name,
            meter.concurrent_ticks_matched,
            meter.concurrent_ticks_sent
        );
    }
}

#[test]
fn pause_and_unpause_freeze_elapsed_and_expiry_without_duplicate_starts_or_false_cancels() {
    let mut tx = SenderAnimTracker::new(7);
    let mut rx = ReceiverAnimReconciler::new();
    let mut pkt = 0u32;

    // Start simultaneous Crouch + Reload + Scenario before pause.
    let pre_pause = LocalAnimObservation {
        stance_kind: ActionKind::Crouch,
        upper_kind: ActionKind::Reload,
        upper_hash: VERIFIED_PISTOL,
        paused: false,
        ..LocalAnimObservation::default()
    };
    let s0 = tx.step(1_000, &pre_pause);
    pkt += 1;
    assert_eq!(rx.ingest(Some(pkt), 1_060, 60, &s0), IngestOutcome::Accepted);
    let d0 = rx.step(1_060);
    let crouch_id = match d0.stance {
        LayerCommand::Start(r) => r.instance_id,
        other => panic!("expected Start(Crouch), got {other:?}"),
    };
    let reload_id = match d0.upper {
        LayerCommand::Start(r) => r.instance_id,
        other => panic!("expected Start(Reload), got {other:?}"),
    };

    // Advance 100 ms normally, then PAUSE for 4_000 ms (far exceeding Reload's 600 ms coast / 3_500 ms cap!).
    let s1 = tx.step(1_100, &pre_pause);
    pkt += 1;
    rx.ingest(Some(pkt), 1_160, 60, &s1);
    let _ = rx.step(1_160);

    let paused_obs = LocalAnimObservation { paused: true, ..pre_pause };
    let mut paused_start_count = 0u32;
    let mut paused_cancel_count = 0u32;
    let mut frozen_elapsed = None;
    for step in 1..=12u64 {
        // Paused keepalives arrive every 333 ms (matching PAUSED_SEND_MS).
        let now_tx = 1_100 + step * 333;
        let now_rx = now_tx + 60;
        let sp = tx.step(now_tx, &paused_obs);
        assert!(sp.is_paused());
        let reload_rec = sp.active[AnimLayer::UpperBodyAction.index()].expect("reload stays active during pause");
        if let Some(prev_e) = frozen_elapsed {
            assert_eq!(reload_rec.elapsed_ms, prev_e, "sender elapsed_ms must stay frozen during PAUSED");
        } else {
            frozen_elapsed = Some(reload_rec.elapsed_ms);
        }
        pkt += 1;
        rx.ingest(Some(pkt), now_rx, 60, &sp);
        let dp = rx.step(now_rx);
        assert!(dp.paused);
        if matches!(dp.stance, LayerCommand::Start(_)) || matches!(dp.upper, LayerCommand::Start(_)) {
            paused_start_count += 1;
        }
        if matches!(dp.stance, LayerCommand::Cancel(_)) || matches!(dp.upper, LayerCommand::Cancel(_)) {
            paused_cancel_count += 1;
        }
        assert!(matches!(dp.stance, LayerCommand::Keep(r) if r.instance_id == crouch_id && r.flags & anim_flag::PAUSED_FROZEN != 0));
        assert!(matches!(dp.upper, LayerCommand::Keep(r) if r.instance_id == reload_id && r.flags & anim_flag::PAUSED_FROZEN != 0));
    }
    assert_eq!(paused_start_count, 0, "pause must never re-emit Start");
    assert_eq!(paused_cancel_count, 0, "pause must never expire active layers");

    // Unpause cleanly at t = 5_400 ms -> resumes existing instance IDs in Keep (zero duplicate Start!).
    let su = tx.step(5_400, &pre_pause);
    assert!(!su.is_paused());
    pkt += 1;
    rx.ingest(Some(pkt), 5_460, 60, &su);
    let du = rx.step(5_460);
    assert!(!du.paused);
    assert!(matches!(du.stance, LayerCommand::Keep(r) if r.instance_id == crouch_id));
    assert!(matches!(du.upper, LayerCommand::Keep(r) if r.instance_id == reload_id));

    // Normal exit emits End strictly once even across repeated idle packets.
    let idle = LocalAnimObservation::default();
    let se1 = tx.step(5_500, &idle);
    let se2 = tx.step(5_520, &idle);
    pkt += 1;
    rx.ingest(Some(pkt), 5_560, 60, &se1);
    let de1 = rx.step(5_560);
    assert!(matches!(de1.stance, LayerCommand::End(r) if r.instance_id == crouch_id));
    assert!(matches!(de1.upper, LayerCommand::End(r) if r.instance_id == reload_id));

    pkt += 1;
    rx.ingest(Some(pkt), 5_580, 60, &se2);
    let de2 = rx.step(5_580);
    assert_eq!(de2.stance, LayerCommand::Idle, "no duplicate End on subsequent packets");
    assert_eq!(de2.upper, LayerCommand::Idle, "no duplicate End on subsequent packets");
}

#[test]
fn reconnect_and_late_join_snapshot_adopts_sustained_and_suppresses_stale_impulses() {
    // 1. Late-joining receiver adopts sustained states via AdoptHold and ignores stale Jump.
    let cached = AnimLayerSnapshot {
        epoch: 100,
        flags: 0,
        active: [
            None,
            Some(ActionRecord {
                layer: AnimLayer::StanceModifier,
                kind: ActionKind::Crouch,
                instance_id: 3,
                phase: ActionPhase::Active,
                elapsed_ms: 4_000,
                param_hash: 0,
                flags: 0,
            }),
            None,
            Some(ActionRecord {
                layer: AnimLayer::FullBodyAction,
                kind: ActionKind::Jump,
                instance_id: 9,
                phase: ActionPhase::Active,
                elapsed_ms: 100,
                param_hash: 0,
                flags: 0,
            }),
        ],
        recent_edges: Vec::new(),
    };

    // After 800 ms server residence, Jump (100+800=900 > 450 ms) is stripped; Crouch stays (4800 ms).
    let aged = cached.aged_for_initial_snapshot(800);
    assert!(aged.is_initial_snapshot());
    assert!(aged.active[AnimLayer::FullBodyAction.index()].is_none(), "expired finite impulse stripped on snapshot");
    let crouch = aged.active[AnimLayer::StanceModifier.index()].expect("sustained crouch preserved");
    assert_eq!(crouch.elapsed_ms, 4_800);

    let mut rx = ReceiverAnimReconciler::new();
    assert_eq!(rx.ingest(Some(1), 5_000, 120, &aged), IngestOutcome::Accepted);
    let d_join = rx.step(5_000);
    assert!(
        matches!(d_join.stance, LayerCommand::AdoptHold(r) if r.instance_id == 3 && r.elapsed_ms == 4_920),
        "late join must AdoptHold sustained stance, got {:?}",
        d_join.stance
    );
    assert_eq!(d_join.full, LayerCommand::Idle);

    // Subsequent live packets for instance 3 keep it smoothly without emitting Start.
    let live_same = AnimLayerSnapshot {
        epoch: 100,
        flags: 0,
        active: [None, Some(ActionRecord { elapsed_ms: 4_960, ..crouch }), None, None],
        recent_edges: Vec::new(),
    };
    rx.ingest(Some(2), 5_040, 120, &live_same);
    assert!(matches!(rx.step(5_040).stance, LayerCommand::Keep(r) if r.instance_id == 3));

    // 2. Sender reconnects with new epoch 101 and instance_id restarted at 1.
    let mut tx_new = SenderAnimTracker::new(101);
    let snap_new = tx_new.step(
        6_000,
        &LocalAnimObservation {
            stance_kind: ActionKind::Crouch,
            upper_kind: ActionKind::Aim,
            upper_hash: VERIFIED_PISTOL,
            ..LocalAnimObservation::default()
        },
    );
    assert_eq!(rx.ingest(Some(1), 6_060, 60, &snap_new), IngestOutcome::EpochReset);

    // Tick 1 after epoch reset drains clean Cancel of old epoch's Crouch (id=3) and starts new Aim.
    let d_r1 = rx.step(6_060);
    assert!(matches!(d_r1.stance, LayerCommand::Cancel(r) if r.instance_id == 3));
    assert!(matches!(d_r1.upper, LayerCommand::Start(r) if r.kind == ActionKind::Aim));

    // Tick 2 starts new epoch's Crouch (id=1) cleanly with zero stale old-epoch bleed.
    let d_r2 = rx.step(6_080);
    assert!(matches!(d_r2.stance, LayerCommand::Start(r) if r.instance_id == 1));
    assert!(matches!(d_r2.upper, LayerCommand::Keep(r) if r.kind == ActionKind::Aim));
}

#[test]
fn blackout_coast_expiry_clears_finite_impulses_bounded_and_blocks_delayed_resurrection() {
    let mut tx = SenderAnimTracker::new(15);
    let mut rx = ReceiverAnimReconciler::new();

    let s1 = tx.step(
        1_000,
        &LocalAnimObservation {
            stance_kind: ActionKind::Crouch,
            upper_kind: ActionKind::Reload,
            upper_hash: VERIFIED_PISTOL,
            full_kind: ActionKind::Jump,
            ..LocalAnimObservation::default()
        },
    );
    assert_eq!(rx.ingest(Some(10), 1_050, 50, &s1), IngestOutcome::Accepted);
    let d0 = rx.step(1_050);
    let jump_id = d0.full.record().unwrap().instance_id;
    let reload_id = d0.upper.record().unwrap().instance_id;
    let crouch_id = d0.stance.record().unwrap().instance_id;

    // Packet blackout starts at t=1_050 ms.
    // At t=1_400 ms (350 ms silence): Jump expires into Cancel ONCE!
    let d_350 = rx.step(1_400);
    assert!(matches!(d_350.full, LayerCommand::Cancel(r) if r.instance_id == jump_id));
    assert!(matches!(d_350.upper, LayerCommand::Keep(r) if r.instance_id == reload_id));
    assert!(matches!(d_350.stance, LayerCommand::Keep(r) if r.instance_id == crouch_id));

    // At t=1_420 ms: Jump stays Idle (zero duplicate Cancel!).
    assert_eq!(rx.step(1_420).full, LayerCommand::Idle);

    // At t=1_650 ms (600 ms silence): Reload expires into Cancel ONCE, while sustained Crouch still holds!
    let d_600 = rx.step(1_650);
    assert!(matches!(d_600.upper, LayerCommand::Cancel(r) if r.instance_id == reload_id));
    assert!(matches!(d_600.stance, LayerCommand::Keep(r) if r.instance_id == crouch_id));
    assert_eq!(rx.step(1_670).upper, LayerCommand::Idle);

    // Delayed packet carrying the already-expired Jump instance_id must NEVER resurrect Jump.
    assert_eq!(rx.ingest(Some(11), 1_700, 50, &s1), IngestOutcome::Accepted);
    assert_eq!(rx.step(1_700).full, LayerCommand::Idle, "expired jump must not resurrect");

    // Sustained Crouch was refreshed at t = 1_700 ms, so at 6_199 ms (4_499 ms silence) it still holds,
    // and at 6_200 ms (4_500 ms silence) it expires cleanly once!
    assert!(matches!(rx.step(6_199).stance, LayerCommand::Keep(r) if r.instance_id == crouch_id));
    let d_stale = rx.step(6_200);
    assert!(matches!(d_stale.stance, LayerCommand::Cancel(r) if r.instance_id == crouch_id));
    assert_eq!(rx.step(6_220).stance, LayerCommand::Idle);
}

#[test]
fn beta1_adapter_and_security_boundaries_forbid_arbitrary_tasks_and_false_clips() {
    let mut tx = SenderAnimTracker::new(5);
    let mut rx = ReceiverAnimReconciler::new();

    // Arbitrary unmapped peer task IDs (e.g. 0x052 arrest, 0x19e vehicle chase, 0x7fe max)
    // must NEVER cause execution of any action; only verified TASK_RELOAD_ID maps to Reload.
    let malicious = PlayerState {
        player_id: 2,
        seq: 1,
        time_ms: 100,
        flags: 0,
        tasks: TaskSig::from_ids([0x0052, 0x019e, 0x07fe, 0x0007]),
        ..PlayerState::default()
    };
    let snap = tx.step_from_beta1(100, &malicious, None);
    assert!(snap.is_beta1_fallback());
    assert_eq!(snap.active_count(), 0, "arbitrary TaskSig IDs must never trigger actions");

    // Verified Beta.1 reload task + crouch + move produces honest Beta.1-derived concurrent layers with zero fake clips.
    let beta1_reload = PlayerState {
        player_id: 2,
        seq: 2,
        time_ms: 140,
        vel: [1.5, 0.0, 0.0],
        move_speed: 1.5,
        flags: pflag::CROUCH | pflag::AIM,
        weapon_hash: VERIFIED_PISTOL,
        tasks: TaskSig::from_ids([TASK_AIM_FIRE_ID, TASK_RELOAD_ID, TASK_MELEE_COMBAT_ID, TASK_MELEE_ACTION_ID]),
        ..PlayerState::default()
    };
    let snap2 = tx.step_from_beta1(140, &beta1_reload, Some(0));
    assert!(snap2.is_beta1_fallback());
    rx.ingest(Some(2), 200, 60, &snap2);
    let dirs = rx.step(200);
    assert!(dirs.beta1_fallback_active);
    assert!(matches!(dirs.base, LayerCommand::Start(r) if r.kind == ActionKind::Move && r.param_hash == 0));
    assert!(matches!(dirs.stance, LayerCommand::Start(r) if r.kind == ActionKind::Crouch && r.param_hash == 0));
    assert!(matches!(dirs.upper, LayerCommand::Start(r) if r.kind == ActionKind::Reload && r.param_hash == VERIFIED_PISTOL));
    assert_eq!(dirs.full, LayerCommand::Idle, "melee TaskSig without pflag::MELEE must not invent melee");

    // Malformed / oversized / unknown-flag wire buffers are rejected fail-closed.
    assert_eq!(decode_anim_snapshot(&[]), Err(DecodeError::Truncated));
    assert_eq!(decode_anim_snapshot(&[0; MAX_ANIM_WIRE_BYTES + 1]), Err(DecodeError::InvalidValue));
    assert_eq!(decode_anim_snapshot(&[0x80, 0, 1, 0, 0, 0]), Err(DecodeError::InvalidValue));
    assert_eq!(decode_anim_snapshot(&[0, 5, 1, 0, 0, 0]), Err(DecodeError::InvalidValue));
    assert_eq!(decode_anim_snapshot(&[0, 5 << 4, 1, 0, 0, 0]), Err(DecodeError::InvalidValue));
    assert_eq!(decode_anim_snapshot(&[0, 0, 0, 0, 0, 0]), Err(DecodeError::InvalidValue));
    assert_eq!(decode_anim_snapshot(&[0, 0, 1, 0, 0, 0, 0xff]), Err(DecodeError::Trailing));
    assert_eq!(rx.ingest(Some(3), 220, 60, &AnimLayerSnapshot { flags: snap_flag::KNOWN + 1, ..Default::default() }), IngestOutcome::DroppedInvalid);
}

#[test]
fn paused_track_refresh_updates_tasks_move_sub_and_scenario_hash_without_drifting() {
    let mut tr = Track::with_mode(DelayMode::Fixed(60.0));
    let p1 = PlayerState {
        player_id: 2,
        seq: 1,
        time_ms: 2_000,
        pos: [10.0, 20.0, 5.0],
        flags: pflag::PAUSED | pflag::CROUCH,
        weapon_hash: VERIFIED_PISTOL,
        tasks: TaskSig::from_ids([TASK_AIM_FIRE_ID]),
        ..PlayerState::default()
    };
    tr.push(p1, 2_100.0);

    // Same frozen time_ms while paused, but updated move_sub, scenario_hash, shots, and tasks.
    let p2 = PlayerState {
        flags: pflag::PAUSED | pflag::SCENARIO,
        move_sub: mflag::IN_COVER,
        scenario_hash: VERIFIED_SCENARIO_SMOKING,
        shots: 4,
        tasks: TaskSig::from_ids([TASK_AIM_FIRE_ID, TASK_RELOAD_ID]),
        ..p1
    };
    tr.push(p2, 2_500.0);

    let (sampled, _) = tr.sample(2_600.0).expect("paused track alive");
    assert_eq!(sampled.pos, [10.0, 20.0, 5.0], "paused position never drifts");
    assert_eq!(sampled.flags, pflag::PAUSED | pflag::SCENARIO);
    assert_eq!(sampled.move_sub, mflag::IN_COVER);
    assert_eq!(sampled.scenario_hash, VERIFIED_SCENARIO_SMOKING);
    assert_eq!(sampled.shots, 4);
    assert_eq!(sampled.tasks.as_slice(), &[TASK_AIM_FIRE_ID, TASK_RELOAD_ID]);
}

#[test]
fn pause_never_replays_pre_pause_brief_impulses_late_or_on_late_join() {
    let mut tx = SenderAnimTracker::new(19);
    let mut rx_missed = ReceiverAnimReconciler::new();
    let mut pkt = 0u32;

    // 1. Pre-pause: Clipset + brief 60 ms Jump that finishes right before pause.
    let jump_obs = LocalAnimObservation {
        stance_kind: ActionKind::Clipset,
        stance_hash: SYNTHETIC_TEST_CLIPSET,
        full_kind: ActionKind::Jump,
        ..LocalAnimObservation::default()
    };
    let clip_obs = LocalAnimObservation {
        stance_kind: ActionKind::Clipset,
        stance_hash: SYNTHETIC_TEST_CLIPSET,
        ..LocalAnimObservation::default()
    };
    let _lost_1 = tx.step(100, &jump_obs);
    let _lost_2 = tx.step(120, &jump_obs);
    let pre_pause_end = tx.step(160, &clip_obs);
    assert!(
        !pre_pause_end.recent_edges.is_empty(),
        "pre-pause unpaused snapshot should carry Jump edge in redundancy trail"
    );

    // 2. Sender pauses for 10 seconds at t=180..10_180 ms.
    let paused_obs = LocalAnimObservation { paused: true, ..clip_obs };
    let mut jump_starts_rx = 0u32;
    for step in 0..=30u64 {
        let now_tx = 180 + step * 333;
        let sp = tx.step(now_tx, &paused_obs);
        assert!(sp.is_paused());
        assert!(
            sp.recent_edges.is_empty(),
            "paused snapshot must clear pre-pause transient edges so frozen time never replays them late"
        );
        pkt += 1;
        rx_missed.ingest(Some(pkt), now_tx + 50, 50, &sp);
        let dirs = rx_missed.step(now_tx + 50);
        if matches!(dirs.full, LayerCommand::Start(r) if r.kind == ActionKind::Jump) {
            jump_starts_rx += 1;
        }
    }

    // 3. Sender unpauses at t=10_500 ms -> pre-pause Jump must NEVER fire late!
    for step in 0..10u64 {
        let now_tx = 10_500 + step * 20;
        let su = tx.step(now_tx, &clip_obs);
        assert!(!su.is_paused());
        pkt += 1;
        rx_missed.ingest(Some(pkt), now_tx + 50, 50, &su);
        let dirs = rx_missed.step(now_tx + 50);
        if matches!(dirs.full, LayerCommand::Start(r) if r.kind == ActionKind::Jump) {
            jump_starts_rx += 1;
        }
    }
    assert_eq!(jump_starts_rx, 0, "pre-pause brief Jump must never replay late during or after pause");

    // 4. Even if a paused snapshot arrived carrying an unseen finite Jump in active[],
    //    both aged_for_initial_snapshot AND ReceiverAnimReconciler must suppress it cleanly!
    let mut tx_mid_jump = SenderAnimTracker::new(20);
    let mid_jump_paused = tx_mid_jump.step(500, &LocalAnimObservation { paused: true, ..jump_obs });
    assert!(mid_jump_paused.is_paused());

    let aged_late_join = mid_jump_paused.aged_for_initial_snapshot(5_000);
    assert!(
        aged_late_join.active[AnimLayer::FullBodyAction.index()].is_none(),
        "late-join paused snapshot must strip non-sustained finite impulses"
    );
    assert!(
        aged_late_join.active[AnimLayer::StanceModifier.index()].is_some(),
        "late-join paused snapshot must keep sustained Clipset"
    );

    let mut rx_paused_direct = ReceiverAnimReconciler::new();
    rx_paused_direct.ingest(Some(1), 600, 50, &mid_jump_paused);
    let d_direct = rx_paused_direct.step(600);
    assert_eq!(d_direct.full, LayerCommand::Idle, "unseen finite Jump must never start while paused");
    assert!(
        matches!(d_direct.stance, LayerCommand::AdoptHold(r) if r.kind == ActionKind::Clipset),
        "unseen sustained Clipset arriving while paused must enter AdoptHold, got {:?}",
        d_direct.stance
    );
}

#[test]
fn two_rapid_same_action_events_under_loss_neither_lost_nor_duplicated() {
    let mut tx = SenderAnimTracker::new(31);
    let mut rx = ReceiverAnimReconciler::new();
    let mut meter = AnimCoverageMeter::default();
    let mut pkt_num = 0u32;

    // Emit 2 rapid Jump impulses (separated by 20 ms) AND 2 rapid identical-hash MeleeSwing impulses
    // (separated by 20 ms), dropping the onset packet of event #1 and duplicating/reordering packets.
    let mut held: Option<(u32, AnimLayerSnapshot)> = None;
    for tick in 0..=60u32 {
        let now_ms = u64::from(tick) * 20;
        let obs = match now_ms {
            // Jump #1: 100..140 ms (onset packet at 100 ms dropped!)
            100..=139 => LocalAnimObservation { full_kind: ActionKind::Jump, ..LocalAnimObservation::default() },
            // 140..160 ms: 1-tick idle gap
            // Jump #2: 160..200 ms (onset packet at 160 ms dropped!)
            160..=199 => LocalAnimObservation { full_kind: ActionKind::Jump, ..LocalAnimObservation::default() },
            // Melee #1: 400..440 ms (identical hash, onset packet dropped!)
            400..=439 => LocalAnimObservation {
                full_kind: ActionKind::MeleeSwing,
                full_hash: VERIFIED_MELEE_ACTION,
                ..LocalAnimObservation::default()
            },
            // 440..460 ms: 1-tick idle gap
            // Melee #2: 460..500 ms (identical hash, onset packet dropped!)
            460..=499 => LocalAnimObservation {
                full_kind: ActionKind::MeleeSwing,
                full_hash: VERIFIED_MELEE_ACTION,
                ..LocalAnimObservation::default()
            },
            _ => LocalAnimObservation::default(),
        };
        let snap = tx.step(now_ms, &obs);
        meter.record_sender(now_ms, &snap);
        pkt_num += 1;

        // Drop onset packets of BOTH jumps and BOTH melee swings!
        if matches!(now_ms, 100 | 160 | 400 | 460) {
            continue;
        }
        // Delay one packet by 1 tick to exercise genuine out-of-order rejection, and deliver duplicates.
        if now_ms == 120 || now_ms == 420 {
            held = Some((pkt_num, snap));
            continue;
        }
        rx.ingest(Some(pkt_num), now_ms + 40, 40, &snap);
        // Duplicate delivery of same pkt_num must be rejected cleanly.
        assert_eq!(rx.ingest(Some(pkt_num), now_ms + 40, 40, &snap), IngestOutcome::DroppedOutOfOrder);
        if let Some((old_pkt, old_snap)) = held.take() {
            assert_eq!(
                rx.ingest(Some(old_pkt), now_ms + 40, 40, &old_snap),
                IngestOutcome::DroppedOutOfOrder
            );
        }
        let dirs = rx.step(now_ms + 40);
        meter.record_receiver(now_ms + 40, 31, &dirs);
    }

    let jumps = meter.per_kind.get(&ActionKind::Jump).copied().unwrap_or_default();
    let melees = meter.per_kind.get(&ActionKind::MeleeSwing).copied().unwrap_or_default();
    assert_eq!(jumps.sent_episodes, 2, "expected 2 Jump episodes sent");
    assert_eq!(jumps.delivered_episodes, 2, "both Jump events must arrive despite dropped onsets: {jumps:?}");
    assert_eq!(melees.sent_episodes, 2, "expected 2 MeleeSwing episodes sent");
    assert_eq!(melees.delivered_episodes, 2, "both MeleeSwing events must arrive despite dropped onsets: {melees:?}");
    assert_eq!(meter.duplicate_starts(), 0, "zero duplicate Start emissions allowed");
    assert_eq!(meter.duplicate_closes(), 0, "zero duplicate End/Cancel emissions allowed");
}
