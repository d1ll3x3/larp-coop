#!/usr/bin/env python3
"""Unit tests for qa/frame_trace_report.py (formats must match the DLL log lines)."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import frame_trace_report as ftr  # noqa: E402

LOG = """\
[    68.460] sync_hybrid to_physics id=10 min_dist=7.6m ttc=- at=(-411,1258) why=near_remote me=97m
[    69.000] sync_traj stall id=10 moved_1s=0.0m want_1s=13.3m gap=15.0m me=49m driver=0 engine_speed=0.00m/s on_ground=1 n=1
[    70.000] sync_hybrid to_physics id=11 min_dist=3.0m ttc=0.00s at=(-415,1370) why=near_local me=6m
[    73.500] sync_hybrid to_kinematic id=11 min_dist=30.0m ttc=- at=(-415,1400) why=- me=30m
[    74.000] sync_traj stall id=11 moved_1s=0.0m want_1s=5.0m gap=6.0m me=30m driver=1 engine_speed=0.00m/s on_ground=1 n=2
[    75.000] sync_frame dump id=10 gen=2 kind=car band=50-120 dist=97m phase=steady cause=frozen on_screen=1 ctl=phys n=32
[    75.000] sync_frame row id=10 dt=-500ms ctl=phys why=- slot=(1.00,2.00,3.00) act=(1.00,2.00,3.00) err=0.00m dz=+0.00m v=10.0 age=40ms
[    75.100] sync_frame trans id=10 kind=car band=50-120 to=phys excess=0.80m dv=6.0m/s err_before=0.10m err_after=0.90m
[    75.200] sync_frame trans id=12 kind=bike band=lt50 to=coords excess=0.00m dv=0.2m/s err_before=0.10m err_after=0.10m
[    90.000] sync_frame summary secs[car/50-120/steady=12.0] events[frozen/car/50-120/steady=1] trans n=2 hops_gt0.5m=1 excess_p95=0.80m dv_p50=0.2 dv_p95=6.0m/s
[    90.500] sync_audit local_vehicles mirrors=40 local=3 near_mirror_lt14m=2 duplicate_lt3m=1 own=1 protected=0 in_mission=0
[    91.000] sync_seat placed id=40 seat=0 tries=1
[    92.000] sync_seat probe id=40 seat=0 when=after_1500ms posture=vehicle_task
[    93.000] sync_seat probe id=41 seat=1 when=after_1500ms posture=no_vehicle_task
"""


class FrameTraceReportTests(unittest.TestCase):
    def setUp(self) -> None:
        self.r = ftr.report(ftr.parse(LOG.splitlines()))

    def test_handover_chain_uses_logged_distance_and_trigger(self) -> None:
        r = self.r
        self.assertEqual(r["handovers"], 2)
        self.assertEqual(r["handover_dist_source"], "logged")
        self.assertEqual(r["handovers_beyond_40m"], 1)
        self.assertEqual(r["handover_why"], {"near_remote": 1, "near_local": 1})
        # Stall of id 10 follows its handover; id 11 was back in kinematic when it stalled.
        self.assertEqual(r["chain"]["in_hybrid_physics"], 1)
        self.assertAlmostEqual(r["chain"]["since_handover_p50"], 0.54, places=2)
        self.assertEqual(r["stalls_without_driver"], 1)

    def test_reseat_is_not_a_second_posture_probe(self) -> None:
        rows = ["[ 1.0] sync_seat probe id=1 seat=-1 posture=unknown",
                "[ 2.0] sync_seat probe id=2 seat=0 posture=no_vehicle_task",
                "[ 2.1] sync_seat reseat id=2 seat=0 posture=no_vehicle_task"]
        r = ftr.report(ftr.parse(rows))
        self.assertEqual(r["seat_posture"], {"no_vehicle_task": 1, "unknown": 1})
        self.assertEqual(r["passenger_posture"], {"no_vehicle_task": 1})
        self.assertEqual(r["seat_events"]["reseat"], 1)
        self.assertEqual(self.r["chain"]["by_trigger"], {"near_remote": 1})

    def test_dumps_transitions_summary_and_seats(self) -> None:
        r = self.r
        self.assertEqual(r["dumps"], 1)
        self.assertEqual(r["dumps_on_screen"], 1)
        self.assertEqual(r["dumps_by"], {"frozen/car/50-120/steady": 1})
        self.assertEqual(r["trans_phys"]["n"], 1)
        self.assertEqual(r["trans_phys"]["hops_gt_0_5m"], 1)
        self.assertEqual(r["trans_coords"]["n"], 1)
        self.assertIn("frozen/car/50-120/steady=1", r["summary"])
        self.assertEqual(r["seat_posture"], {"vehicle_task": 1, "no_vehicle_task": 1})
        self.assertEqual(r["audit_duplicate_lt3m_max"], 1)
        self.assertEqual(r["audit_near_mirror_lt14m_max"], 2)

    def test_old_logs_fall_back_to_the_capture_spot(self) -> None:
        old = "[    68.460] sync_hybrid to_physics id=1013 min_dist=7.6m ttc=- at=(-411,1258)\n"
        r = ftr.report(ftr.parse(old.splitlines()))
        self.assertEqual(r["handover_dist_source"], "capture_spot_estimate")
        self.assertEqual(r["handover_why"], {"?": 1})
        self.assertGreater(r["handover_dist_p50"], 100)

    def test_markdown_has_no_paths(self) -> None:
        md = ftr.markdown(self.r, "run-x")
        self.assertIn("Handover chain", md)
        self.assertNotIn("/home/", md)


if __name__ == "__main__":
    unittest.main()
