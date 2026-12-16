"""Unit and offline real-binary loopback tests for qa/anim_coverage_qa.py (Option B Wire v29 / IPC v28).

Exercises both pure timeline coverage analysis (Option B + Fallback A) and a real
localhost session (`coop-server` + 2 `coop-client` + `bridge qa-peer --scenario anim-matrix`)
without launching any game, touching saves, or reading user config.
"""

import os
from pathlib import Path
import sys
import unittest

QA_DIR = Path(__file__).resolve().parent
REPO_ROOT = QA_DIR.parent
if str(QA_DIR) not in sys.path:
    sys.path.insert(0, str(QA_DIR))

import anim_coverage_qa as cov


def _act(layer, kind, instance_id, *, phase=1, elapsed_ms=100, param_hash=0, flags=0):
    return {
        "layer": layer,
        "kind": kind,
        "phase": phase,
        "flags": flags,
        "instance_id": instance_id,
        "elapsed_ms": elapsed_ms,
        "param_hash": f"0x{param_hash:x}",
    }


def _make_snap(
    *,
    flags=0,
    move_speed=0.0,
    weapon_hash=0,
    scenario_hash=0,
    vehicle_net_id=0,
    tasks=(),
    anim=None,
    g2c_dropped=0,
    c2g_dropped=0,
    age_ms=10,
    name="AnimBotQA",
    magic=cov.EXPECTED_IPC_MAGIC,
    version=cov.EXPECTED_IPC_VERSION,
    struct_size=cov.EXPECTED_IPC_SIZE,
):
    return {
        "magic": magic,
        "version": version,
        "struct_size": struct_size,
        "server_connected": True,
        "remote_count": 1,
        "rtt_ms": 2,
        "queues": {
            "g2c_len": 0,
            "c2g_len": 0,
            "g2c_dropped": g2c_dropped,
            "c2g_dropped": c2g_dropped,
        },
        "remotes": [
            {
                "player_id": 2,
                "name": name,
                "role": "secondary",
                "age_ms": age_ms,
                "flags": flags,
                "move_speed": move_speed,
                "weapon_hash": f"0x{weapon_hash:x}",
                "scenario_hash": f"0x{scenario_hash:x}",
                "vehicle_net_id": vehicle_net_id,
                "tasks": list(tasks),
                "anim": anim,
            }
        ],
    }


def _make_anim(seq, active, edges=(), *, epoch=1, flags=0):
    return {
        "valid": True,
        "epoch": epoch,
        "seq": seq,
        "age_ms": 8,
        "transit_ms": 20,
        "time_ms": seq * 33,
        "flags": flags,
        "active": list(active),
        "edges": list(edges),
    }


def _build_full_synthetic_timeline(*, include_option_b=True):
    """Minimal synthetic timeline mirroring all 6 `anim-matrix` phases."""
    def opt(seq, active, edges=(), *, flags=0):
        return _make_anim(seq, active, edges, flags=flags) if include_option_b else None

    return [
        # Phase 1: Sprint + two brief jumps separated by running frames (distinct instance_ids 1 and 2).
        (0.5, _make_snap(flags=cov.PFLAG_SPRINT, move_speed=4.0, anim=opt(1, [_act(0, cov.KIND_MOVE, 1, elapsed_ms=200)]))),
        (
            1.05,
            _make_snap(
                flags=cov.PFLAG_SPRINT | cov.PFLAG_JUMPING,
                move_speed=4.0,
                anim=opt(2, [_act(0, cov.KIND_MOVE, 1, elapsed_ms=600), _act(3, cov.KIND_JUMP, 1, elapsed_ms=40)], [_act(3, cov.KIND_JUMP, 1, phase=1, elapsed_ms=0)]),
            ),
        ),
        (
            1.4,
            _make_snap(
                flags=cov.PFLAG_SPRINT,
                move_speed=4.0,
                anim=opt(3, [_act(0, cov.KIND_MOVE, 1, elapsed_ms=900)], [_act(3, cov.KIND_JUMP, 1, phase=2, elapsed_ms=150)]),
            ),
        ),
        (
            1.95,
            _make_snap(
                flags=cov.PFLAG_SPRINT | cov.PFLAG_JUMPING,
                move_speed=4.0,
                anim=opt(4, [_act(0, cov.KIND_MOVE, 1, elapsed_ms=1400), _act(3, cov.KIND_JUMP, 2, elapsed_ms=50)]),
            ),
        ),
        (2.4, _make_snap(flags=cov.PFLAG_SPRINT, move_speed=4.0, anim=opt(5, [_act(0, cov.KIND_MOVE, 1, elapsed_ms=1800)]))),
        # Phase 2: Simultaneous crouch + walk + pistol aim + reload task 0x0154 (3 concurrent active layers!).
        (
            5.5,
            _make_snap(
                flags=cov.PFLAG_CROUCH | cov.PFLAG_AIM,
                move_speed=1.2,
                weapon_hash=cov.WEAPON_PISTOL_HASH,
                tasks=[cov.TASK_AIM_FIRE_ID, cov.TASK_RELOAD_ID],
                anim=opt(
                    6,
                    [
                        _act(0, cov.KIND_MOVE, 1, elapsed_ms=2500),
                        _act(1, cov.KIND_CROUCH, 1, elapsed_ms=2000),
                        _act(2, cov.KIND_RELOAD, 1, elapsed_ms=400, param_hash=cov.WEAPON_PISTOL_HASH),
                    ],
                ),
            ),
        ),
        # Phase 3: Back-to-back unarmed melee re-entry with clear gap (distinct instance_ids 3 and 4).
        (
            8.4,
            _make_snap(
                flags=cov.PFLAG_MELEE,
                scenario_hash=cov.MELEE_UNARMED_HASH,
                tasks=[cov.TASK_MELEE_COMBAT_ID, cov.TASK_MELEE_ACTION_ID],
                anim=opt(7, [_act(3, cov.KIND_MELEE_SWING, 3, elapsed_ms=120, param_hash=cov.MELEE_UNARMED_HASH)]),
            ),
        ),
        (8.85, _make_snap(flags=0, scenario_hash=0, tasks=[], anim=opt(8, [], [_act(3, cov.KIND_MELEE_SWING, 3, phase=2, elapsed_ms=480, param_hash=cov.MELEE_UNARMED_HASH)]))),
        (
            9.2,
            _make_snap(
                flags=cov.PFLAG_MELEE,
                scenario_hash=cov.MELEE_UNARMED_HASH,
                tasks=[cov.TASK_MELEE_COMBAT_ID, cov.TASK_MELEE_ACTION_ID],
                anim=opt(9, [_act(3, cov.KIND_MELEE_SWING, 4, elapsed_ms=150, param_hash=cov.MELEE_UNARMED_HASH)]),
            ),
        ),
        (10.0, _make_snap(flags=0, scenario_hash=0, tasks=[], anim=opt(10, []))),
        # Phase 4: Smoking scenario -> abrupt cancel into aim (zero lingering scenario hash).
        (
            12.2,
            _make_snap(
                flags=cov.PFLAG_SCENARIO,
                scenario_hash=cov.SCENARIO_SMOKING_HASH,
                tasks=[cov.TASK_SCENARIO_ID],
                anim=opt(11, [_act(3, cov.KIND_SCENARIO, 5, elapsed_ms=600, param_hash=cov.SCENARIO_SMOKING_HASH)]),
            ),
        ),
        (
            13.5,
            _make_snap(
                flags=cov.PFLAG_AIM,
                weapon_hash=cov.WEAPON_PISTOL_HASH,
                scenario_hash=0,
                tasks=[cov.TASK_AIM_FIRE_ID],
                anim=opt(
                    12,
                    [_act(2, cov.KIND_AIM, 2, elapsed_ms=200, param_hash=cov.WEAPON_PISTOL_HASH)],
                    [_act(3, cov.KIND_SCENARIO, 5, phase=2, elapsed_ms=1700, param_hash=cov.SCENARIO_SMOKING_HASH)],
                ),
            ),
        ),
        # Phase 5: Pause with crouch (`SNAP_FLAG_PAUSED`) -> unpause preserving crouch.
        (
            15.5,
            _make_snap(
                flags=cov.PFLAG_PAUSED | cov.PFLAG_CROUCH,
                anim=opt(13, [_act(1, cov.KIND_CROUCH, 2, elapsed_ms=300)], flags=cov.SNAP_FLAG_PAUSED),
            ),
        ),
        (
            17.0,
            _make_snap(
                flags=cov.PFLAG_CROUCH,
                anim=opt(14, [_act(1, cov.KIND_CROUCH, 2, elapsed_ms=800)]),
            ),
        ),
        # Phase 6: Shared vehicle + concurrent drive-by aim -> clean exit walk.
        (
            19.5,
            _make_snap(
                flags=cov.PFLAG_IN_VEHICLE | cov.PFLAG_AIM,
                weapon_hash=cov.WEAPON_PISTOL_HASH,
                vehicle_net_id=1,
                tasks=[cov.TASK_AIM_FIRE_ID],
                anim=opt(
                    15,
                    [
                        _act(0, cov.KIND_VEHICLE_SEAT, 2, elapsed_ms=1500),
                        _act(2, cov.KIND_AIM, 3, elapsed_ms=400, param_hash=cov.WEAPON_PISTOL_HASH),
                    ],
                ),
            ),
        ),
        (21.8, _make_snap(flags=0, move_speed=0.0, vehicle_net_id=0, anim=opt(16, []))),
        (22.8, _make_snap(flags=0, move_speed=1.25, vehicle_net_id=0, anim=opt(17, [_act(0, cov.KIND_MOVE, 3, elapsed_ms=500)]))),
    ]


class AnimCoverageAnalyzerTests(unittest.TestCase):
    def test_full_synthetic_option_b_timeline_passes_all_coverage_checks(self):
        report = cov.analyze_timeline(_build_full_synthetic_timeline(include_option_b=True), remote_name="AnimBotQA")
        self.assertTrue(report["passed"], f"unexpected failures: {report['failures']}")
        self.assertEqual(report["honesty_scope"], cov.HONESTY_SCOPE)
        self.assertGreaterEqual(report["layers"]["max_concurrent_layers"], 3)
        self.assertGreaterEqual(report["option_b"]["max_active_layers"], 3)
        self.assertEqual(len(report["option_b"]["distinct_jump_ids"]), 2)
        self.assertEqual(len(report["option_b"]["distinct_melee_ids"]), 2)
        self.assertTrue(report["option_b"]["saw_pause_flag"])
        self.assertTrue(report["option_b"]["seq_monotonic"])
        self.assertEqual(report["task_sig"]["coverage_ratio"], 1.0)
        self.assertEqual(report["queues"]["max_g2c_dropped"], 0)
        self.assertEqual(report["queues"]["max_c2g_dropped"], 0)

    def test_fallback_a_timeline_fails_when_option_b_required_and_passes_when_optional(self):
        tl = _build_full_synthetic_timeline(include_option_b=False)
        strict = cov.analyze_timeline(tl, remote_name="AnimBotQA", require_option_b=True)
        self.assertFalse(strict["passed"])
        self.assertIn("option_b_wire_anim_received", strict["failures"])

        fallback = cov.analyze_timeline(tl, remote_name="AnimBotQA", require_option_b=False)
        self.assertTrue(fallback["passed"], f"Fallback A should pass cleanly: {fallback['failures']}")

    def test_legacy_ipc_v27_header_is_rejected_by_v28_analyzer(self):
        tl = _build_full_synthetic_timeline(include_option_b=True)
        tl[0][1]["magic"] = "LARPC27"
        tl[0][1]["version"] = 27
        tl[0][1]["struct_size"] = 309952
        report = cov.analyze_timeline(tl, remote_name="AnimBotQA")
        self.assertFalse(report["passed"])
        self.assertIn("ipc_v28_header_valid", report["failures"])

    def test_missing_brief_jump_reentry_is_flagged(self):
        timeline = [
            (t, snap)
            for (t, snap) in _build_full_synthetic_timeline(include_option_b=True)
            if abs(t - 1.95) > 1e-6
        ]
        report = cov.analyze_timeline(timeline, remote_name="AnimBotQA")
        self.assertFalse(report["passed"])
        self.assertIn("brief_jump_reentry_ge_2", report["failures"])
        self.assertIn("option_b_distinct_jump_ids_ge_2", report["failures"])

    def test_lingering_scenario_hash_on_cancel_is_flagged(self):
        timeline = _build_full_synthetic_timeline(include_option_b=True)
        for idx, (t, snap) in enumerate(timeline):
            if abs(t - 13.5) < 1e-6:
                snap["remotes"][0]["scenario_hash"] = f"0x{cov.SCENARIO_SMOKING_HASH:x}"
                timeline[idx] = (t, snap)
        report = cov.analyze_timeline(timeline, remote_name="AnimBotQA")
        self.assertFalse(report["passed"])
        self.assertIn("scenario_cancelled_into_aim", report["failures"])

    def test_ipc_queue_drop_fails_coverage(self):
        timeline = _build_full_synthetic_timeline(include_option_b=True)
        timeline[0][1]["queues"]["g2c_dropped"] = 1
        report = cov.analyze_timeline(timeline, remote_name="AnimBotQA")
        self.assertFalse(report["passed"])
        self.assertIn("zero_ipc_queue_drops", report["failures"])

    def test_missing_reload_task_sig_fails_task_and_multilayer_checks(self):
        timeline = _build_full_synthetic_timeline(include_option_b=True)
        for t, snap in timeline:
            if abs(t - 5.5) < 1e-6:
                snap["remotes"][0]["tasks"] = [cov.TASK_AIM_FIRE_ID]
        report = cov.analyze_timeline(timeline, remote_name="AnimBotQA")
        self.assertFalse(report["passed"])
        self.assertIn("all_five_verified_task_sigs_received", report["failures"])
        self.assertIn("simultaneous_crouch_move_aim_reload", report["failures"])


class OfflineBotLoopbackIntegrationTests(unittest.TestCase):
    def test_real_binaries_anim_matrix_end_to_end_option_b_coverage_without_game(self):
        debug_client = REPO_ROOT / "target" / "debug" / "coop-client"
        debug_server = REPO_ROOT / "target" / "debug" / "coop-server"
        if not (debug_client.is_file() and debug_server.is_file()):
            if os.environ.get("COOP_REQUIRE_REAL_E2E") == "1":
                self.fail("COOP_REQUIRE_REAL_E2E=1 set but target/debug/coop-{client,server} not built")
            self.skipTest("target/debug/coop-{client,server} not built yet")

        report = cov.run_offline_anim_qa(
            client_bin=debug_client,
            server_bin=debug_server,
            duration_s=24,
            poll_interval_s=0.030,
        )
        self.assertTrue(
            report["passed"],
            f"offline Option B anim-matrix QA failed ({report['failures']}): {report}",
        )
        self.assertEqual(report["honesty_scope"], cov.HONESTY_SCOPE)
        self.assertEqual(report["bot_driver"]["exit_code"], 0)
        self.assertGreaterEqual(report["option_b"]["max_active_layers"], 3)
        self.assertGreaterEqual(len(report["option_b"]["distinct_jump_ids"]), 2)
        self.assertGreaterEqual(len(report["option_b"]["distinct_melee_ids"]), 2)
        self.assertGreater(report["option_b"]["edge_samples"], 0)
        self.assertTrue(report["option_b"]["saw_pause_flag"])
        self.assertEqual(report["task_sig"]["coverage_ratio"], 1.0)
        self.assertEqual(report["queues"]["max_g2c_dropped"], 0)
        self.assertEqual(report["queues"]["max_c2g_dropped"], 0)
        self.assertEqual(report["bot_driver"]["bot_g2c_dropped"], 0)
        self.assertEqual(report["bot_driver"]["bot_c2g_dropped"], 0)


if __name__ == "__main__":
    unittest.main()
