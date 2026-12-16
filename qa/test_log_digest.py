#!/usr/bin/env python3
"""Unit tests for qa/log_digest.py Zero-Leak scrubbing and Beta.4 digest extraction."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import log_digest  # noqa: E402


class LogDigestTests(unittest.TestCase):
    def test_scrub_strips_unix_windows_paths_ips_and_ansi(self) -> None:
        raw = "\x1b[31m[1700000100] connected from 192.168.1.42 ipc=/home/alice/run.ipc dir=C:\\Users\\Bob\\AppData\\coop\x1b[0m"
        clean = log_digest.scrub_line(raw)
        self.assertNotIn("alice", clean)
        self.assertNotIn("Bob", clean)
        self.assertNotIn("192.168.1.42", clean)
        self.assertNotIn("\x1b[", clean)
        self.assertIn("<ip>", clean)
        self.assertIn("/home/<user>/run.ipc", clean)
        self.assertIn("C:\\Users\\<user>\\AppData\\coop", clean)

    def test_digest_extracts_beta4_health_diag_wanted_and_alerts(self) -> None:
        sample = "\n".join(
            [
                "[1700000000] [coop-server] listening on 127.0.0.1:27060 (v2.0.0-beta.3.1, proto v28)",
                "[1700000005] [coop-server] zone (0,0) owner None -> #1 (Initial, ep=2)",
                "[1700000010] [coop-server] party wanted level -> 2 (epoch 2, after player #2, raiser=Some(2))",
                "[1700000011] [coop-server] zone (0,0) owner Some(1) -> #2 (WantedPriority, ep=3)",
                "[1700000020] [coop-server] party wanted level -> 0 (epoch 3, after player #2, raiser=None)",
                "[1700000030] [coop-server] health [final 0.5m]: players=2 shared_vehs=1 | zone_migrations=1 (wanted=1)",
                "[1700000030] [coop-server] diag [final]: invalid_shared_parent=1 reciprocal_detaches=2 reorder_drops=0 id_resets=0 wanted_flips=1",
                "[1700000030] [coop-client] pop_diag: live_vehs=43 live_peds=2 veh_arrive(n=43 p50=120ms p95=450ms) reorder_drops=0",
            ]
        )
        d = log_digest.digest_text("coop-server.log", sample)
        self.assertEqual(d["duration_s"], 30)
        self.assertEqual(d["zone_events"], 2)
        self.assertEqual(d["wanted_transitions"], 2)
        self.assertEqual(d["alert_count"], 0)
        self.assertIn("invalid_shared_parent=1", d["server_diag"])
        self.assertIn("p95=450ms", d["pop_diag"])
        self.assertNotIn("127.0.0.1", d["version"])

    def test_cli_json_mode_on_directory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "coop-client.log"
            p.write_text(
                "[1700000000] [coop-client] starting v2.0.0 -> server 10.0.0.9:27060 (ipc /home/tester/c.ipc)\n"
                "[1700000010] [coop-client] pop_diag: live_vehs=5 live_peds=4\n",
                encoding="utf-8",
            )
            res = subprocess.run(
                [sys.executable, str(Path(__file__).resolve().parent / "log_digest.py"), tmp, "--json"],
                check=True,
                capture_output=True,
                text=True,
            )
            payload = json.loads(res.stdout)
            self.assertEqual(len(payload["files"]), 1)
            entry = payload["files"][0]
            self.assertEqual(entry["duration_s"], 10)
            self.assertNotIn("tester", json.dumps(payload))
            self.assertNotIn("10.0.0.9", json.dumps(payload))

    def test_digest_extracts_global_active_animal_prewarm_and_dual_mission_signals(self) -> None:
        sample = "\n".join(
            [
                "[1700000100] [larp-coop] full_pop (mirror-qual): mat_dist(<20m=0 20-50m=4 50-100m=9 100m+=3) mat_age(avg=180ms max=420ms n=16) preload(req=7 held=2 foreign=2 warm=12 cold=4) rot(behind=1 far=0 reced=0 wait=0 evict_q_veh=0) guard(face_pop_now=0 face_pop_tot=1 animal_sync=5 animal_keep=1)",
                "[1700000112] [larp-coop] story: dual local mission active (local + player #3) — keeping all local cutscene/mission/wardrobe guards active",
            ]
        )
        d = log_digest.digest_text("larp-coop.log", sample)
        self.assertEqual(d["duration_s"], 12)
        self.assertEqual(d["animal_sync_last"], 5)
        self.assertEqual(d["animal_keep_last"], 1)
        self.assertEqual(d["foreign_prewarm_last"], 2)
        self.assertEqual(d["dual_mission_events"], 1)
        self.assertIn("animal_sync=5", d["mirror_qual"])
        self.assertEqual(d["alert_count"], 0)


if __name__ == "__main__":
    unittest.main()
