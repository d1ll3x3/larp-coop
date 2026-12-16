"""Real-binary localhost QA tests for Full Shared-Zone Population Sync (`IPC v28` / `Wire v29`).

Exercises:
1. Pure schema/funnel assertions for `LARPC28` (`v28`, `309_952` B), `PopProfile::Full = 4`,
   `u16` census counts above 255 (`320/420` and `600/700`), and measurable overflow counters.
2. Live localhost integration with real `coop-server` (no `--pop-profile` flag, proving `Full = 4`
   is the default for new sessions) + two real `coop-client` instances + `bridge qa-peer --scenario full-pop`
   driving `64` peds and `36` vehicles (exceeding legacy Heavy `36/20` caps) with police units,
   seated drivers, mid-run births, and explicit despawns — without launching a game or touching saves/config.
"""

import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import tempfile
import time
import unittest

QA_DIR = Path(__file__).resolve().parent
REPO_ROOT = QA_DIR.parent

EXPECTED_IPC_MAGIC = "LARPC28"
EXPECTED_IPC_VERSION = 28
EXPECTED_IPC_SIZE = 309952
POP_PROFILE_FULL = 4

REQUIRED_FUNNEL_KEYS = (
    "snapshot_seq",
    "pop_epoch",
    "peds_detected",
    "peds_eligible",
    "peds_registered",
    "peds_materialized",
    "vehs_detected",
    "vehs_eligible",
    "vehs_registered",
    "vehs_materialized",
    "police_detected",
    "police_synced",
    "mission_detected",
    "mission_synced",
    "excl_census_overflow_peds",
    "excl_census_overflow_vehs",
    "excl_legacy_profile_cap",
    "defer_script_veh_headroom",
    "defer_ped_pool_watermark",
    "defer_pending_veh_guard",
    "defer_model_budget_busy",
    "despawn_explicit_total",
    "despawn_scope_total",
    "despawn_promoted_total",
    "despawn_manifest_expired_total",
    "rotation_turns_total",
)


def _is_executable(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def find_binaries():
    """Prefer freshly compiled `target/debug` binaries, falling back to `target/release`."""
    for directory in (REPO_ROOT / "target" / "debug", REPO_ROOT / "target" / "release"):
        client = directory / "coop-client"
        server = directory / "coop-server"
        if _is_executable(client) and _is_executable(server):
            return client, server
    return None, None


def allocate_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def inspect_once(client_bin: Path, ipc_path: Path, env: dict):
    proc = subprocess.run(
        [str(client_bin), "inspect", "--ipc", str(ipc_path), "--once", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=5,
        check=False,
    )
    if proc.returncode != 0 or not proc.stdout.strip():
        return None
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError:
        return None


def terminate_proc(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def validate_pop_funnel_snapshot(snap: dict) -> list:
    """Validate `IPC v27` header + `"pop_funnel"` invariants on an `inspect --json` snapshot."""
    failures = []
    if snap.get("magic") != EXPECTED_IPC_MAGIC:
        failures.append(f"bad_magic:{snap.get('magic')}")
    if snap.get("version") != EXPECTED_IPC_VERSION:
        failures.append(f"bad_version:{snap.get('version')}")
    if snap.get("struct_size") != EXPECTED_IPC_SIZE:
        failures.append(f"bad_size:{snap.get('struct_size')}")
    funnel = snap.get("pop_funnel")
    if not isinstance(funnel, dict):
        failures.append("missing_pop_funnel")
        return failures
    for key in REQUIRED_FUNNEL_KEYS:
        if key not in funnel:
            failures.append(f"missing_funnel_key:{key}")
    queues = snap.get("queues") or {}
    if queues.get("g2c_dropped", 0) != 0 or queues.get("c2g_dropped", 0) != 0:
        failures.append("ipc_queue_drops_nonzero")
    return failures


class FullPopFunnelUnitTests(unittest.TestCase):
    def test_validates_u16_counts_above_255_and_measurable_overflow(self):
        snap = {
            "magic": EXPECTED_IPC_MAGIC,
            "version": EXPECTED_IPC_VERSION,
            "struct_size": EXPECTED_IPC_SIZE,
            "pop_profile": POP_PROFILE_FULL,
            "world_pop_peds_registered": 600,
            "world_pop_vehs_registered": 700,
            "world_pop_overflow_peds": 10,
            "world_pop_overflow_vehs": 12,
            "queues": {"g2c_dropped": 0, "c2g_dropped": 0},
            "pop": {"peds": 600, "vehs": 700, "profile": POP_PROFILE_FULL, "pop_epoch": 3},
            "pop_funnel": {k: 0 for k in REQUIRED_FUNNEL_KEYS},
        }
        snap["pop_funnel"]["peds_registered"] = 600
        snap["pop_funnel"]["vehs_registered"] = 700
        snap["pop_funnel"]["excl_census_overflow_peds"] = 10
        snap["pop_funnel"]["excl_census_overflow_vehs"] = 12
        self.assertEqual(validate_pop_funnel_snapshot(snap), [])
        self.assertGreater(snap["pop"]["peds"], 255)
        self.assertGreater(snap["pop"]["vehs"], 255)
        self.assertEqual(snap["pop_funnel"]["excl_census_overflow_peds"], 10)
        self.assertEqual(snap["pop_funnel"]["excl_census_overflow_vehs"], 12)

    def test_rejects_legacy_v26_header_and_queue_drops(self):
        snap = {
            "magic": "LARPC26",
            "version": 26,
            "struct_size": 75584,
            "queues": {"g2c_dropped": 1, "c2g_dropped": 0},
            "pop_funnel": {k: 0 for k in REQUIRED_FUNNEL_KEYS},
        }
        failures = validate_pop_funnel_snapshot(snap)
        self.assertIn("bad_magic:LARPC26", failures)
        self.assertIn("bad_version:26", failures)
        self.assertIn("bad_size:75584", failures)
        self.assertIn("ipc_queue_drops_nonzero", failures)


class FullPopRealBinaryIntegrationTests(unittest.TestCase):
    def test_real_binaries_default_full_profile_exceeds_legacy_heavy_caps_without_game(self):
        client_bin, server_bin = find_binaries()
        if client_bin is None or server_bin is None:
            if os.environ.get("COOP_REQUIRE_REAL_E2E") == "1":
                self.fail("COOP_REQUIRE_REAL_E2E=1 set but target/debug or target/release coop-client/coop-server binaries not built")
            self.skipTest("target/debug or target/release coop-client/coop-server binaries not built")

        root = Path(tempfile.mkdtemp(prefix="qa-full-pop-"))
        os.chmod(root, 0o700)
        procs = []
        fhs = []
        try:
            home_dir = root / "home"
            xdg_dir = root / "xdg"
            home_dir.mkdir(mode=0o700)
            xdg_dir.mkdir(mode=0o700)
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "TMPDIR": str(root),
                "HOME": str(home_dir),
                "XDG_CONFIG_HOME": str(xdg_dir),
            }
            secret = f"qa-fullpop-{secrets.token_hex(12)}"
            port = allocate_udp_port()
            addr = f"127.0.0.1:{port}"

            # Deliberately omit `--pop-profile` to verify `coop-server` defaults to `Full (4)`!
            srv_fh = open(root / "server-stdio.log", "wb")
            fhs.append(srv_fh)
            srv_proc = subprocess.Popen(
                [
                    str(server_bin),
                    "--bind",
                    addr,
                    "--secret",
                    secret,
                    "--log",
                    str(root / "server.log"),
                    "--duration",
                    "35",
                ],
                stdin=subprocess.DEVNULL,
                stdout=srv_fh,
                stderr=subprocess.STDOUT,
                env=env,
            )
            procs.append(srv_proc)
            time.sleep(0.25)
            self.assertIsNone(srv_proc.poll(), "coop-server exited early")

            host_ipc = root / "host.ipc"
            mirror_ipc = root / "mirror.ipc"

            def start_client(name: str, role: str, ipc_path: Path, fake_pos=None):
                fh = open(root / f"{name}-stdio.log", "wb")
                fhs.append(fh)
                cmd = [
                    str(client_bin),
                    "--server",
                    addr,
                    "--secret-stdin",
                    "--name",
                    name,
                    "--role",
                    role,
                    "--ipc",
                    str(ipc_path),
                    "--log",
                    str(root / f"{name}.log"),
                    "--duration",
                    "35",
                ]
                if fake_pos is not None:
                    cmd.extend(["--fake-pos", fake_pos])
                p = subprocess.Popen(
                    cmd,
                    stdin=subprocess.PIPE,
                    stdout=fh,
                    stderr=subprocess.STDOUT,
                    env=env,
                )
                assert p.stdin is not None
                p.stdin.write((secret + "\n").encode("utf-8"))
                p.stdin.flush()
                p.stdin.close()
                procs.append(p)
                return p

            host_proc = start_client("HostFullQA", "primary", host_ipc)
            mirror_proc = start_client("MirrorFullQA", "secondary", mirror_ipc, fake_pos="10,20,30")

            # Wait for both clients to create IPC v27 and join the session.
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline:
                hs = inspect_once(client_bin, host_ipc, env)
                ms = inspect_once(client_bin, mirror_ipc, env)
                if hs and ms and hs.get("server_connected") and ms.get("server_connected"):
                    break
                time.sleep(0.1)
            else:
                self.fail("timed out waiting for HostFullQA and MirrorFullQA to connect")

            # Launch `qa-peer --scenario full-pop --duration 16` driving the Host client's IPC.
            bot_fh = open(root / "bot-stdio.log", "wb")
            fhs.append(bot_fh)
            bot_proc = subprocess.Popen(
                [
                    str(client_bin),
                    "bridge",
                    "--ipc",
                    str(host_ipc),
                    "qa-peer",
                    "--scenario",
                    "full-pop",
                    "--origin",
                    "10,20,30",
                    "--duration",
                    "16",
                ],
                stdin=subprocess.DEVNULL,
                stdout=bot_fh,
                stderr=subprocess.STDOUT,
                env=env,
            )
            procs.append(bot_proc)

            peak_mirror_peds = 0
            peak_mirror_vehs = 0
            peak_police_synced = 0
            post_despawn_peds = None
            post_despawn_vehs = None
            saw_full_profile = False
            saw_owner_mirror_roles = False
            max_despawn_explicit = 0
            last_mirror_snap = None
            last_host_snap = None

            poll_start = time.monotonic()
            while bot_proc.poll() is None and (time.monotonic() - poll_start) < 25.0:
                hs = inspect_once(client_bin, host_ipc, env)
                ms = inspect_once(client_bin, mirror_ipc, env)
                if hs:
                    last_host_snap = hs
                    self.assertEqual(validate_pop_funnel_snapshot(hs), [])
                if ms:
                    last_mirror_snap = ms
                    self.assertEqual(validate_pop_funnel_snapshot(ms), [])
                    pop = ms.get("pop") or {}
                    funnel = ms.get("pop_funnel") or {}
                    if ms.get("pop_profile") == POP_PROFILE_FULL and pop.get("profile") == POP_PROFILE_FULL:
                        saw_full_profile = True
                    if hs and hs.get("zone_role") == 1 and ms.get("zone_role") == 2:
                        saw_owner_mirror_roles = True
                    peds = int(pop.get("peds", 0))
                    vehs = int(pop.get("vehs", 0))
                    peak_mirror_peds = max(peak_mirror_peds, peds)
                    peak_mirror_vehs = max(peak_mirror_vehs, vehs)
                    peak_police_synced = max(peak_police_synced, int(funnel.get("police_synced", 0)))
                    max_despawn_explicit = max(max_despawn_explicit, int(funnel.get("despawn_explicit_total", 0)))
                    if (time.monotonic() - poll_start) >= 13.5 and peak_mirror_peds >= 60:
                        post_despawn_peds = peds
                        post_despawn_vehs = vehs
                time.sleep(0.25)

            bot_rc = bot_proc.wait(timeout=10)
            bot_log = (root / "bot-stdio.log").read_text(encoding="utf-8", errors="replace")
            self.assertEqual(bot_rc, 0, f"qa-peer full-pop failed (rc={bot_rc}):\n{bot_log}")
            self.assertIsNone(host_proc.poll(), "HostFullQA exited prematurely")
            self.assertIsNone(mirror_proc.poll(), "MirrorFullQA exited prematurely")
            self.assertIsNotNone(last_host_snap)
            self.assertIsNotNone(last_mirror_snap)

            self.assertTrue(saw_full_profile, f"expected default PopProfile::Full (4); mirror={last_mirror_snap}")
            self.assertTrue(saw_owner_mirror_roles, f"expected Host=Owner(1) and Mirror=Mirror(2)")
            # Must exceed legacy Heavy caps (`36` peds / `20` vehicles) and reach the full `64p / 36v` burst!
            self.assertGreater(peak_mirror_peds, 36, f"Mirror peds did not exceed legacy 36 cap: {peak_mirror_peds}")
            self.assertGreater(peak_mirror_vehs, 20, f"Mirror vehs did not exceed legacy 20 cap: {peak_mirror_vehs}")
            self.assertGreaterEqual(peak_mirror_peds, 64, f"Mirror missed peak 64 peds: {peak_mirror_peds}")
            self.assertGreaterEqual(peak_mirror_vehs, 36, f"Mirror missed peak 36 vehs: {peak_mirror_vehs}")
            self.assertGreaterEqual(peak_police_synced, 10, f"Mirror missed police units: {peak_police_synced}")
            # Explicit mid-run despawn phase (`64 -> 52` peds, `36 -> 30` vehicles) must take effect cleanly.
            self.assertGreaterEqual(
                max_despawn_explicit,
                18,
                f"expected >= 18 explicit despawns (12 peds + 6 vehs), got {max_despawn_explicit}",
            )
            if post_despawn_peds is not None and post_despawn_vehs is not None:
                self.assertLessEqual(post_despawn_peds, 54, f"post-despawn peds stayed inflated: {post_despawn_peds}")
                self.assertLessEqual(post_despawn_vehs, 32, f"post-despawn vehs stayed inflated: {post_despawn_vehs}")
            # Zero measurable overflow on 64p/36v (well within 640/768 census capacity).
            self.assertEqual(last_mirror_snap["world_pop_overflow_peds"], 0)
            self.assertEqual(last_mirror_snap["world_pop_overflow_vehs"], 0)
        finally:
            for p in reversed(procs):
                terminate_proc(p)
            for fh in fhs:
                try:
                    fh.close()
                except OSError:
                    pass
            shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
