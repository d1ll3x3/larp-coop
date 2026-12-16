"""Offline unit & real-binary verification tests for `qa/full_pop_replay.py`."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

QA_DIR = Path(__file__).resolve().parent
REPO_ROOT = QA_DIR.parent
if str(QA_DIR) not in sys.path:
    sys.path.insert(0, str(QA_DIR))

import full_pop_replay as fpr  # noqa: E402


class FullPopReplayUnitTests(unittest.TestCase):
    def test_compute_scorecard_tracks_95_100_ids_police_and_drain(self):
        base = {
            "attach_state": "Attached",
            "server_connected": True,
            "game_heartbeat": 10,
            "client_heartbeat": 10,
            "assigned_role": "Secondary",
            "remote_count": 1,
            "zone_role": 2,
            "pop_profile": 4,
            "pop_epoch": 5,
            "pop": {"owner_id": 1, "solo": False},
            "local": {"wanted_level": 0},
            "queues": {"g2c_dropped": 0, "c2g_dropped": 0},
            "world_pop_vehs_registered": 60,
            "world_pop_peds_registered": 100,
            "script_veh_cap": 80,
            "pending_veh_used": 2,
            "ped_pool_pct": 40,
            "veh_pool_pct": 38,
            "alloc_frag_pct": 5,
            "party_wanted": 0,
        }

        def snap(v_live, p_live, s_veh, zrole=2, rem_v=None, rem_p=None, pol_sync=0):
            d = dict(base)
            d["zone_role"] = zrole
            d["world_pop_vehs_live"] = v_live
            d["world_pop_peds_live"] = p_live
            d["script_veh_used"] = s_veh
            d["pop_funnel"] = {
                "vehs_materialized": v_live,
                "peds_materialized": p_live,
                "police_detected": pol_sync,
                "police_synced": pol_sync,
                "defer_spawn_rate_queued": 0,
                "defer_waiting_parent_veh": 0,
                "defer_script_veh_headroom": 0,
                "create_failures_total": 0,
            }
            d["pop_entities"] = {
                "summary": {
                    "remote_moving_vehs": min(14, v_live),
                    "remote_parked_vehs": max(0, v_live - 14),
                    "remote_police_vehs": min(4, pol_sync),
                    "remote_police_peds": pol_sync,
                    "remote_shared_parent_peds": 0,
                },
                "remote_vehs": [{"net_id": i} for i in (rem_v or range(1, v_live + 1))],
                "remote_peds": [{"net_id": i} for i in (rem_p or range(1, p_live + 1))],
            }
            return d

        rows = [
            fpr.extract_sample(snap(0, 0, 6, zrole=2, pol_sync=0), 18.0),
            fpr.extract_sample(snap(12, 30, 18, zrole=2, pol_sync=2), 19.0),
            fpr.extract_sample(snap(57, 95, 62, zrole=2, pol_sync=4), 22.0),  # 95% exact
            fpr.extract_sample(snap(60, 100, 64, zrole=2, pol_sync=4), 23.5),  # 100% exact
            fpr.extract_sample(snap(0, 0, 20, zrole=0, pol_sync=0), 145.0),
            fpr.extract_sample(snap(0, 0, 6, zrole=0, pol_sync=0), 160.0),  # drained cleanly
        ]
        sc = fpr.compute_scorecard(rows)
        self.assertEqual(sc["mirror_first_veh_s"], 1.0)
        self.assertEqual(sc["mirror_95pct_veh_s"], 4.0)
        self.assertEqual(sc["mirror_100pct_veh_s"], 5.5)
        self.assertEqual(sc["mirror_first_ped_s"], 1.0)
        self.assertEqual(sc["mirror_95pct_ped_s"], 4.0)
        self.assertEqual(sc["mirror_100pct_ped_s"], 5.5)
        self.assertEqual(sc["peak_unique_veh_ids"], 60)
        self.assertEqual(sc["peak_unique_ped_ids"], 100)
        self.assertEqual(sc["dup_veh_ids_max"], 0)
        self.assertEqual(sc["dup_ped_ids_max"], 0)
        self.assertEqual(sc["peak_police_sync"], 4)
        self.assertEqual(sc["peak_script_veh_mirror"], 64)
        self.assertEqual(sc["post_exit_script_veh_last"], 6)
        self.assertEqual(sc["post_exit_script_veh_drained"], 58)

    def test_preflight_rejects_unsafe_single_game_states(self):
        good = {
            "attach_state": "Attached",
            "server_connected": True,
            "assigned_role": "Secondary",
            "pop_profile": 4,
            "remote_count": 0,
            "party_wanted": 0,
            "ped_pool_pct": 40,
            "veh_pool_pct": 40,
            "script_veh_used": 10,
            "local": {"valid": True, "in_mission": False, "in_cutscene": False, "paused": False, "wanted_level": 0},
            "story": {"phase": "Idle"},
        }
        self.assertEqual(fpr.validate_single_game_preflight_snapshot(good), [])

        bad_role = dict(good, assigned_role="Primary")
        self.assertTrue(any("assigned_role" in e for e in fpr.validate_single_game_preflight_snapshot(bad_role)))

        bad_remotes = dict(good, remote_count=1)
        self.assertTrue(any("remote_count" in e for e in fpr.validate_single_game_preflight_snapshot(bad_remotes)))

        bad_wanted = dict(good, party_wanted=2)
        self.assertTrue(any("wanted" in e for e in fpr.validate_single_game_preflight_snapshot(bad_wanted)))

        bad_pool = dict(good, ped_pool_pct=78)
        self.assertTrue(any("ped_pool_pct" in e for e in fpr.validate_single_game_preflight_snapshot(bad_pool)))

    def test_secret_redaction_and_live_confirm_guard(self):
        redacted = fpr.redact_secrets("secret=my-top-secret --secret my-top-secret", "my-top-secret")
        self.assertNotIn("my-top-secret", redacted)

        rc = fpr.main(["--mode", "live"])
        self.assertEqual(rc, 1)

    def test_zero_mnt_write_guard_rejects_mnt_targets_and_falls_back_to_local_tmp(self):
        self.assertTrue(fpr.is_under_mnt(Path("/mnt/games/out.json")))
        self.assertFalse(fpr.is_under_mnt(Path("/tmp/beta4_out.json")))
        with self.assertRaises(RuntimeError):
            fpr.assert_not_under_mnt(Path("/mnt/drive/report.json"), "--out-json")
        with self.assertRaises(RuntimeError):
            fpr.resolve_local_temp_root(Path("/mnt/drive/tmp"))

        old_tmpdir = os.environ.get("TMPDIR")
        old_tempdir = fpr.tempfile.tempdir
        try:
            os.environ["TMPDIR"] = "/mnt/readonly/tmp"
            fpr.tempfile.tempdir = None
            resolved = fpr.resolve_local_temp_root(None)
            self.assertFalse(fpr.is_under_mnt(resolved))
        finally:
            fpr.tempfile.tempdir = old_tempdir
            if old_tmpdir is None:
                os.environ.pop("TMPDIR", None)
            else:
                os.environ["TMPDIR"] = old_tmpdir


class FullPopReplayPackageVerificationTests(unittest.TestCase):
    def test_verify_package_against_fresh_beta4_binaries_and_negative_checks(self):
        c_bin, s_bin = fpr.resolve_binaries(package_dir=REPO_ROOT / "target" / "debug")
        if not fpr.is_executable(c_bin) or not fpr.is_executable(s_bin):
            if os.environ.get("COOP_REQUIRE_REAL_E2E") == "1":
                self.fail("COOP_REQUIRE_REAL_E2E=1 set but target/debug coop-client/coop-server not built")
            self.skipTest("target/debug coop-client/coop-server not built")

        ws_ver = fpr.read_workspace_version(REPO_ROOT)
        self.assertIsNotNone(ws_ver)

        tmp = Path(tempfile.mkdtemp(prefix="coop-pkg-verify-"))
        try:
            ini = tmp / "launcher.ini"
            ini.write_text("secret=unit-test-secret\nport=27060\nrole=secondary\n", encoding="utf-8")
            os.chmod(ini, 0o600)

            game_dir = tmp / "game"
            (game_dir / "logs").mkdir(parents=True)
            (game_dir / "logs" / "larp-coop.log").write_text(
                f"[0.001s] larp_coop.dll {ws_ver} loaded in pid 1234\n",
                encoding="utf-8",
            )

            # 1. Positive single-game package verification (zero IPC / zero active port touch).
            res = fpr.verify_package(
                package_dir=REPO_ROOT / "target" / "debug",
                expected_version=ws_ver,
                config_ini=ini,
                game_dir=game_dir,
                check_live_ipc=False,
            )
            self.assertTrue(res["ok"], res)
            self.assertFalse(res["touched_live_ipc"])
            self.assertFalse(res["connected_to_active_port"])
            self.assertTrue(res["checks"]["has_inspect_entities"])
            self.assertTrue(res["checks"]["has_bridge_full_pop_replay"])
            self.assertTrue(res["checks"]["dll_version_matches"])
            self.assertNotIn("unit-test-secret", json.dumps(res))

            # 2. Negative: version mismatch fails closed.
            bad_ver = fpr.verify_package(
                package_dir=REPO_ROOT / "target" / "debug",
                expected_version="9.9.9-wrong",
                config_ini=ini,
                game_dir=game_dir,
            )
            self.assertFalse(bad_ver["ok"])
            self.assertTrue(any("mismatch" in e for e in bad_ver["errors"]))

            # 3. Negative: permissive INI permissions fail closed on POSIX.
            if os.name == "posix":
                os.chmod(ini, 0o644)
                bad_perm = fpr.verify_package(
                    package_dir=REPO_ROOT / "target" / "debug",
                    expected_version=ws_ver,
                    config_ini=ini,
                )
                self.assertFalse(bad_perm["ok"])
                self.assertTrue(any("0600" in e for e in bad_perm["errors"]))
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_cli_verify_package_invocation_never_touches_active_port(self):
        pkg_dir = REPO_ROOT / "target" / "debug"
        if not (pkg_dir / "coop-client").is_file() or not (pkg_dir / "coop-server").is_file():
            if os.environ.get("COOP_REQUIRE_REAL_E2E") == "1":
                self.fail("COOP_REQUIRE_REAL_E2E=1 set but target/debug binaries not built")
            self.skipTest("target/debug binaries not built")
        proc = subprocess.run(
            [sys.executable, str(QA_DIR / "full_pop_replay.py"), "--mode", "verify-package", "--package-dir", str(pkg_dir)],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        parsed = json.loads(proc.stdout)
        self.assertTrue(parsed["ok"])
        self.assertFalse(parsed["touched_live_ipc"])
        self.assertFalse(parsed["connected_to_active_port"])


if __name__ == "__main__":
    unittest.main()
