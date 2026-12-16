"""Real-binary localhost integration tests for qa/run_free_roam_bot.py.

Exercises the supported Linux launcher, observer, client, and server interfaces
against an ephemeral private loopback session without launching a game, reading
user configuration/credentials, modifying saves/installs, or simulating
rendered/game-attached evidence.
"""
import contextlib
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
import unittest

QA_DIR = Path(__file__).resolve().parent
REPO_ROOT = QA_DIR.parent
if str(QA_DIR) not in sys.path:
    sys.path.insert(0, str(QA_DIR))

import one_game
import run_free_roam_bot as bot_launcher


LAUNCHER_SCRIPT = QA_DIR / "run_free_roam_bot.py"
OBSERVER_SCRIPT = QA_DIR / "one_game.py"
SESSION_SAFETY_DURATION_S = 45


def _is_executable_file(path):
    return path.is_file() and os.access(path, os.X_OK)


def find_real_binaries():
    """Locate freshly compiled Linux coop-client and coop-server binaries without building.

    Prefers `target/debug` then `target/release` so tests never silently exercise a stale
    pre-packaged `dist/linux/` build; set `COOP_QA_USE_DIST=1` to target `dist/linux/` explicitly.
    """
    if os.environ.get("COOP_QA_USE_DIST") == "1":
        candidate_dirs = [REPO_ROOT / "dist" / "linux"]
    else:
        candidate_dirs = [
            REPO_ROOT / "target" / "debug",
            REPO_ROOT / "target" / "release",
        ]
    for directory in candidate_dirs:
        client = directory / "coop-client"
        server = directory / "coop-server"
        if _is_executable_file(client) and _is_executable_file(server):
            return client, server
    return None, None


def find_target_debug_binaries():
    """Locate freshly compiled target/debug Linux coop-client and coop-server binaries."""
    debug_dir = REPO_ROOT / "target" / "debug"
    client = debug_dir / "coop-client"
    server = debug_dir / "coop-server"
    if _is_executable_file(client) and _is_executable_file(server):
        return client, server
    return None, None


def find_dist_linux_binaries():
    """Locate prebuilt dist/linux binaries separately from target/debug."""
    dist_dir = REPO_ROOT / "dist" / "linux"
    client = dist_dir / "coop-client"
    server = dist_dir / "coop-server"
    if _is_executable_file(client) and _is_executable_file(server):
        return client, server
    return None, None


def allocate_loopback_udp_port():
    """Reserve an unused ephemeral UDP port on 127.0.0.1."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def write_private_file(path, text):
    """Create a 0600 file containing `text`."""
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)


def open_private_binary_log(path):
    """Open a 0600 binary log file for child process stdio capture."""
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    return os.fdopen(fd, "wb")


@contextlib.contextmanager
def scoped_tmpdir(target_dir):
    """Direct Python's tempfile module in the current process to `target_dir`."""
    prev_env = os.environ.get("TMPDIR")
    prev_cached = tempfile.tempdir
    os.environ["TMPDIR"] = str(target_dir)
    tempfile.tempdir = str(target_dir)
    try:
        yield
    finally:
        tempfile.tempdir = prev_cached
        if prev_env is None:
            os.environ.pop("TMPDIR", None)
        else:
            os.environ["TMPDIR"] = prev_env


class EphemeralLocalSession:
    """Private localhost coop-server + unattached game coop-client (primary or secondary) for QA."""

    def __init__(
        self,
        client_bin,
        server_bin,
        *,
        start_processes=True,
        game_role="primary",
        duration_s=SESSION_SAFETY_DURATION_S,
        fake_pos=None,
    ):
        self.client_bin = Path(client_bin).resolve()
        self.server_bin = Path(server_bin).resolve()
        self.start_processes = start_processes
        self.game_role = game_role
        self.duration_s = int(duration_s)
        self.fake_pos = fake_pos
        self.secret = f"qa-ephem-{secrets.token_hex(12)}"
        self.root = None
        self.bot_tmp = None
        self.empty_config = None
        self.secret_file = None
        self.primary_ipc = None
        self.game_ipc = None
        self.server_addr = None
        self.env = None
        self.primary_snapshot = None
        self.game_snapshot = None
        self.server_pid = None
        self.primary_pid = None
        self.game_pid = None
        self._server_proc = None
        self._primary_proc = None
        self._server_fh = None
        self._primary_fh = None

    def __enter__(self):
        self.root = Path(tempfile.mkdtemp(prefix="qa-free-roam-int-"))
        os.chmod(self.root, 0o700)
        self.bot_tmp = self.root / "bot_tmp"
        self.bot_tmp.mkdir(mode=0o700)
        home_dir = self.root / "home"
        home_dir.mkdir(mode=0o700)
        xdg_dir = self.root / "xdg"
        xdg_dir.mkdir(mode=0o700)

        self.empty_config = self.root / "empty-launcher.ini"
        write_private_file(self.empty_config, "# isolated ephemeral QA config\n")

        self.secret_file = self.root / "ephemeral-secret.txt"
        write_private_file(self.secret_file, self.secret + "\n")

        self.game_ipc = self.root / f"{self.game_role}.ipc"
        self.primary_ipc = self.game_ipc
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "TMPDIR": str(self.bot_tmp),
            "HOME": str(home_dir),
            "XDG_CONFIG_HOME": str(xdg_dir),
        }

        if not self.start_processes:
            self.server_addr = f"127.0.0.1:{allocate_loopback_udp_port()}"
            return self

        try:
            self._start_server_with_retry()
            self._start_game_client()
            return self
        except Exception:
            self.close()
            raise

    def _start_server_with_retry(self):
        last_err = None
        for _ in range(3):
            port = allocate_loopback_udp_port()
            addr = f"127.0.0.1:{port}"
            server_log = self.root / "server.log"
            stdio_log = self.root / "server-stdio.log"
            fh = open_private_binary_log(stdio_log)
            proc = subprocess.Popen(
                [
                    str(self.server_bin),
                    "--bind",
                    addr,
                    "--secret",
                    self.secret,
                    "--pop-profile",
                    "off",
                    "--log",
                    str(server_log),
                    "--duration",
                    str(self.duration_s),
                ],
                stdin=subprocess.DEVNULL,
                stdout=fh,
                stderr=subprocess.STDOUT,
                env=self.env,
            )
            time.sleep(0.25)
            if proc.poll() is None:
                self.server_addr = addr
                self.server_pid = proc.pid
                self._server_proc = proc
                self._server_fh = fh
                return
            last_err = f"coop-server exited early (rc={proc.returncode})"
            fh.close()
        raise RuntimeError(last_err or "failed to start temporary coop-server")

    def _start_game_client(self):
        client_log = self.root / f"{self.game_role}-client.log"
        stdio_log = self.root / f"{self.game_role}-stdio.log"
        self._primary_fh = open_private_binary_log(stdio_log)
        cmd = [
            str(self.client_bin),
            "--server",
            self.server_addr,
            "--secret-stdin",
            "--name",
            f"{self.game_role.capitalize()}QA",
            "--role",
            self.game_role,
            "--ipc",
            str(self.game_ipc),
            "--log",
            str(client_log),
            "--duration",
            str(self.duration_s),
        ]
        if self.fake_pos is not None:
            cmd.extend(["--fake-pos", str(self.fake_pos)])
        self._primary_proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=self._primary_fh,
            stderr=subprocess.STDOUT,
            env=self.env,
        )
        self.game_pid = self._primary_proc.pid
        self.primary_pid = self.game_pid
        bot_launcher.deliver_secret_stdin(self._primary_proc, self.secret)

        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            if self._primary_proc.poll() is not None:
                raise RuntimeError(
                    f"temporary {self.game_role} coop-client exited early (rc={self._primary_proc.returncode})"
                )
            if self.game_ipc.is_file():
                try:
                    snap = bot_launcher.inspect_ipc(
                        self.client_bin, self.game_ipc, env=self.env
                    )
                except (OSError, ValueError, subprocess.SubprocessError):
                    snap = None
                if (
                    snap is not None
                    and snap.get("server_connected")
                    and int(snap.get("local_player_id") or 0) > 0
                ):
                    self.game_snapshot = snap
                    self.primary_snapshot = snap
                    return
            time.sleep(0.1)
        raise RuntimeError(
            f"timed out waiting for temporary {self.game_role} coop-client to connect"
        )

    def inspect_game(self):
        return bot_launcher.inspect_ipc(self.client_bin, self.game_ipc, env=self.env)

    def inspect_primary(self):
        return self.inspect_game()

    def wait_game_remote_count(self, expected, *, timeout_s=5.0):
        deadline = time.monotonic() + float(timeout_s)
        last = None
        while time.monotonic() < deadline:
            last = self.inspect_game()
            if int(last.get("remote_count") or 0) == expected:
                return last
            time.sleep(0.1)
        raise AssertionError(
            f"{self.game_role} remote_count did not reach {expected} within {timeout_s}s "
            f"(last={None if last is None else last.get('remote_count')})"
        )

    def wait_primary_remote_count(self, expected, *, timeout_s=5.0):
        return self.wait_game_remote_count(expected, timeout_s=timeout_s)

    def leftover_bot_tmp_entries(self):
        return sorted(p.name for p in self.bot_tmp.iterdir())

    def close(self):
        bot_launcher.stop_process(self._primary_proc, grace_s=3.0)
        bot_launcher.stop_process(self._server_proc, grace_s=3.0)
        for fh in (self._primary_fh, self._server_fh):
            if fh is not None:
                try:
                    fh.close()
                except OSError:
                    pass
        self._primary_proc = None
        self._server_proc = None
        self._primary_fh = None
        self._server_fh = None
        if self.root is not None and self.root.exists():
            shutil.rmtree(self.root, ignore_errors=True)

    def __exit__(self, _exc_type, _exc, _tb):
        self.close()
        return False


def _assert_pid_not_running(test_case, pid):
    """Assert that a specific child PID spawned by the test has fully exited."""
    with test_case.assertRaises(ProcessLookupError):
        os.kill(pid, 0)


@unittest.skipUnless(
    sys.platform.startswith("linux"),
    "qa/run_free_roam_bot.py real-binary integration tests are Linux-only",
)
class FreeRoamLauncherIntegrationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.client_bin, cls.server_bin = find_real_binaries()
        if cls.client_bin is None or cls.server_bin is None:
            raise unittest.SkipTest(
                "real Linux coop-client and coop-server binaries not found "
                "(expected in target/debug or target/release; set COOP_QA_USE_DIST=1 for dist/linux)"
            )

    def _run_launcher_cli(self, session, extra_args, *, env_override=None):
        env = dict(session.env)
        if env_override:
            env.update(env_override)
        cmd = [
            sys.executable,
            "-I",
            str(LAUNCHER_SCRIPT),
            "--client",
            str(self.client_bin),
            "--observer",
            str(OBSERVER_SCRIPT),
            "--config",
            str(session.empty_config),
            *extra_args,
        ]
        return subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=15,
            env=env,
        )

    def test_cli_rejects_session_without_attached_game_and_leaves_no_artifacts(self):
        with EphemeralLocalSession(self.client_bin, self.server_bin) as session:
            primary = session.primary_snapshot
            self.assertTrue(primary["server_connected"])
            self.assertEqual(primary["assigned_role"], "primary")
            self.assertEqual(primary["attach_state"], "None")
            self.assertFalse(primary["local"]["valid"])
            self.assertEqual(primary["remote_count"], 0)

            common_args = [
                "--game-ipc",
                str(session.primary_ipc),
                "--server",
                session.server_addr,
                "--secret-file",
                str(session.secret_file),
                "--scenario",
                "follow-owner",
                "--duration",
                "5",
            ]

            # Full CLI invocation fails closed at preflight before spawning any bot.
            res = self._run_launcher_cli(session, common_args)
            self.assertEqual(res.returncode, 1)
            self.assertIn("primary game is not attached (attach_state='None')", res.stderr)
            self.assertNotIn(session.secret, res.stdout)
            self.assertNotIn(session.secret, res.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            self.assertEqual(session.inspect_primary()["remote_count"], 0)

            # Live --dry-run (without --skip-preflight) rejects the same unattached session.
            dry_live = self._run_launcher_cli(session, [*common_args, "--dry-run"])
            self.assertEqual(dry_live.returncode, 1)
            self.assertIn("primary game is not attached (attach_state='None')", dry_live.stderr)
            self.assertNotIn(session.secret, dry_live.stdout)
            self.assertNotIn(session.secret, dry_live.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # Missing primary IPC path also fails closed cleanly.
            missing_ipc = session.root / "nonexistent-game.ipc"
            missing_res = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(missing_ipc),
                    "--server",
                    session.server_addr,
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "follow-owner",
                    "--duration",
                    "5",
                ],
            )
            self.assertEqual(missing_res.returncode, 1)
            self.assertIn("primary game IPC file not found", missing_res.stderr)
            self.assertNotIn(session.secret, missing_res.stdout)
            self.assertNotIn(session.secret, missing_res.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

        _assert_pid_not_running(self, session.primary_pid)
        _assert_pid_not_running(self, session.server_pid)
        self.assertFalse(session.root.exists())

    def test_cli_dry_run_skip_preflight_and_guardrails_with_real_binary(self):
        with EphemeralLocalSession(
            self.client_bin, self.server_bin, start_processes=False
        ) as session:
            # 1) --dry-run --skip-preflight with --secret-file
            res = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.primary_ipc),
                    "--server",
                    session.server_addr,
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "standin-combat",
                    "--duration",
                    "36",
                    "--dry-run",
                    "--skip-preflight",
                ],
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertNotIn(session.secret, res.stdout)
            self.assertNotIn(session.secret, res.stderr)
            plan = json.loads(res.stdout)
            self.assertTrue(plan["dry_run"])
            self.assertEqual(plan["config_path"], str(session.empty_config))
            self.assertEqual(plan["server"], session.server_addr)
            self.assertEqual(plan["secret_source"], "secret-file")
            self.assertEqual(plan["secret_delivery"], "stdin-pipe")
            self.assertEqual(plan["game_role"], "primary")
            self.assertEqual(plan["bot_role"], "secondary")
            self.assertIn("--secret-stdin", plan["bot_command_preview"])
            self.assertNotIn("--secret", plan["bot_command_preview"])
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # 2) --dry-run --skip-preflight with COOP_QA_SECRET env var
            env_res = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.primary_ipc),
                    "--server",
                    session.server_addr,
                    "--scenario",
                    "follow-owner",
                    "--duration",
                    "5",
                    "--dry-run",
                    "--skip-preflight",
                ],
                env_override={"COOP_QA_SECRET": session.secret},
            )
            self.assertEqual(env_res.returncode, 0, env_res.stderr)
            self.assertNotIn(session.secret, env_res.stdout)
            self.assertNotIn(session.secret, env_res.stderr)
            env_plan = json.loads(env_res.stdout)
            self.assertEqual(env_plan["secret_source"], "env:COOP_QA_SECRET")
            self.assertEqual(env_plan["secret_delivery"], "stdin-pipe")
            self.assertEqual(env_plan["game_role"], "primary")
            self.assertEqual(env_plan["bot_role"], "secondary")

            # 3) --dry-run --skip-preflight for mirror-host plans a primary bot for a secondary game
            mirror_plan_res = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.primary_ipc),
                    "--server",
                    session.server_addr,
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "mirror-host",
                    "--duration",
                    "26",
                    "--dry-run",
                    "--skip-preflight",
                ],
            )
            self.assertEqual(mirror_plan_res.returncode, 0, mirror_plan_res.stderr)
            self.assertNotIn(session.secret, mirror_plan_res.stdout)
            self.assertNotIn(session.secret, mirror_plan_res.stderr)
            mirror_plan = json.loads(mirror_plan_res.stdout)
            self.assertEqual(mirror_plan["scenario"], "mirror-host")
            self.assertEqual(mirror_plan["game_role"], "secondary")
            self.assertEqual(mirror_plan["bot_role"], "primary")
            preview = mirror_plan["bot_command_preview"]
            self.assertEqual(preview[preview.index("--role") + 1], "primary")
            self.assertIn("--secret-stdin", preview)
            self.assertNotIn("--secret", preview)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # 4) Short mirror-host duration and unknown scenario rejected before touching temp IPC
            short_mirror = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.primary_ipc),
                    "--server",
                    session.server_addr,
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "mirror-host",
                    "--duration",
                    "25",
                ],
            )
            self.assertEqual(short_mirror.returncode, 1)
            self.assertIn(">= 26s", short_mirror.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            bad_scenario = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.primary_ipc),
                    "--server",
                    session.server_addr,
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "invalid-scenario",
                    "--duration",
                    "36",
                ],
            )
            self.assertEqual(bad_scenario.returncode, 1)
            self.assertIn("unsupported scenario", bad_scenario.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # 5) Non-loopback server rejected before touching network or temp IPC
            remote_res = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.primary_ipc),
                    "--server",
                    "192.0.2.10:27060",
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "follow-owner",
                    "--duration",
                    "5",
                ],
            )
            self.assertEqual(remote_res.returncode, 1)
            self.assertIn("non-local server", remote_res.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

        self.assertIsNone(session.primary_pid)
        self.assertIsNone(session.server_pid)
        self.assertFalse(session.root.exists())

    def test_real_secondary_bot_connect_secret_hygiene_observer_guard_and_cleanup(self):
        with EphemeralLocalSession(self.client_bin, self.server_bin) as session:
            primary = session.primary_snapshot
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = (
                    bot_launcher.create_temp_bot_workspace(session.primary_ipc)
                )

            self.assertEqual(bot_dir.parent.resolve(), session.bot_tmp.resolve())
            self.assertEqual(stat.S_IMODE(bot_dir.stat().st_mode), 0o700)
            self.assertNotEqual(peer_ipc.resolve(), session.primary_ipc.resolve())

            dirty_env = dict(session.env)
            dirty_env["COOP_QA_SECRET"] = session.secret
            dirty_env["EXTRA_SECRET_TOKEN"] = "ShouldNotInherit"
            dirty_env["OPAQUE_SECRET_COPY"] = session.secret
            child_env = bot_launcher.build_child_env(dirty_env, secret=session.secret)
            self.assertNotIn("COOP_QA_SECRET", child_env)
            self.assertNotIn("EXTRA_SECRET_TOKEN", child_env)
            self.assertNotIn("OPAQUE_SECRET_COPY", child_env)

            bot_cmd = bot_launcher.build_bot_client_command(
                self.client_bin,
                server=session.server_addr,
                bot_name="QABot",
                peer_ipc=peer_ipc,
                bot_log=bot_log,
                features=primary.get("feature_flags"),
            )
            self.assertIn("--secret-stdin", bot_cmd)
            self.assertNotIn("--secret", bot_cmd)
            self.assertNotIn(session.secret, " ".join(bot_cmd))

            bot_proc = None
            bot_pid = None
            try:
                with open_private_binary_log(stdio_log) as stdio_fh:
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=child_env,
                    )
                    bot_pid = bot_proc.pid
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)

                    peer = bot_launcher.wait_for_bot_ready(
                        bot_proc,
                        self.client_bin,
                        peer_ipc,
                        primary["local_player_id"],
                        timeout_s=8.0,
                        inspect_fn=lambda c, p: bot_launcher.inspect_ipc(
                            c, p, env=child_env
                        ),
                        stdio_log=stdio_log,
                        secret=session.secret,
                    )

                self.assertTrue(peer["server_connected"])
                self.assertEqual(peer["assigned_role"], "secondary")
                self.assertNotEqual(peer["local_player_id"], primary["local_player_id"])
                self.assertIn(peer["attach_state"], ("None", "Stopped"))

                # Verify live Linux process argv and environ do not expose the secret.
                secret_bytes = session.secret.encode("utf-8")
                cmdline_bytes = Path(f"/proc/{bot_pid}/cmdline").read_bytes()
                environ_bytes = Path(f"/proc/{bot_pid}/environ").read_bytes()
                self.assertIn(b"--secret-stdin", cmdline_bytes)
                self.assertNotIn(secret_bytes, cmdline_bytes)
                self.assertNotIn(secret_bytes, environ_bytes)
                self.assertNotIn(b"COOP_QA_SECRET", environ_bytes)
                self.assertNotIn(b"EXTRA_SECRET_TOKEN", environ_bytes)

                # Primary client observes the connected secondary bot.
                pri_with_bot = session.wait_primary_remote_count(1, timeout_s=5.0)
                remote_ids = [r.get("id") for r in pri_with_bot.get("remotes", [])]
                self.assertIn(peer["local_player_id"], remote_ids)

                # qa/one_game.py independently rejects an unattached primary game.
                observer_cmd = bot_launcher.build_observer_command(
                    OBSERVER_SCRIPT,
                    game_ipc=session.primary_ipc,
                    peer_ipc=peer_ipc,
                    scenario="follow-owner",
                    duration=5,
                    client_bin=self.client_bin,
                )
                obs_res = subprocess.run(
                    observer_cmd,
                    capture_output=True,
                    text=True,
                    timeout=10,
                    env=child_env,
                )
                self.assertEqual(obs_res.returncode, 1)
                self.assertIn("game not ready", obs_res.stderr)
                self.assertNotIn(session.secret, obs_res.stdout)
                self.assertNotIn(session.secret, obs_res.stderr)
            finally:
                bot_launcher.stop_process(bot_proc, grace_s=5.0)
                for log_file in (bot_log, stdio_log):
                    if log_file.is_file():
                        self.assertNotIn(
                            session.secret,
                            log_file.read_text(encoding="utf-8", errors="replace"),
                        )
                if bot_dir.exists():
                    shutil.rmtree(bot_dir, ignore_errors=False)

            # Secondary bot exits cleanly on SIGTERM (sends Goodbye) and leaves zero artifacts.
            self.assertEqual(bot_proc.poll(), 0)
            _assert_pid_not_running(self, bot_pid)
            self.assertFalse(bot_dir.exists())
            self.assertFalse(peer_ipc.exists())
            self.assertFalse(Path(f"{peer_ipc}.lock").exists())
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            session.wait_primary_remote_count(0, timeout_s=5.0)

        _assert_pid_not_running(self, session.primary_pid)
        _assert_pid_not_running(self, session.server_pid)
        self.assertFalse(session.root.exists())

    def test_real_secondary_bot_wrong_secret_fails_closed_and_cleans_up(self):
        with EphemeralLocalSession(self.client_bin, self.server_bin) as session:
            primary = session.primary_snapshot
            wrong_secret = f"qa-wrong-{secrets.token_hex(12)}"
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = (
                    bot_launcher.create_temp_bot_workspace(session.primary_ipc)
                )

            child_env = bot_launcher.build_child_env(session.env, secret=wrong_secret)
            bot_cmd = bot_launcher.build_bot_client_command(
                self.client_bin,
                server=session.server_addr,
                bot_name="QABotWrongKey",
                peer_ipc=peer_ipc,
                bot_log=bot_log,
                features=primary.get("feature_flags"),
            )

            bot_proc = None
            bot_pid = None
            try:
                with open_private_binary_log(stdio_log) as stdio_fh:
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=child_env,
                    )
                    bot_pid = bot_proc.pid
                    bot_launcher.deliver_secret_stdin(bot_proc, wrong_secret)

                    with self.assertRaises(RuntimeError) as cm:
                        bot_launcher.wait_for_bot_ready(
                            bot_proc,
                            self.client_bin,
                            peer_ipc,
                            primary["local_player_id"],
                            timeout_s=1.5,
                            inspect_fn=lambda c, p: bot_launcher.inspect_ipc(
                                c, p, env=child_env
                            ),
                            stdio_log=stdio_log,
                            secret=wrong_secret,
                        )

                err_msg = str(cm.exception)
                self.assertTrue(
                    "timed out" in err_msg or "exited early" in err_msg,
                    f"unexpected handshake failure message: {err_msg}",
                )
                self.assertNotIn(session.secret, err_msg)
                self.assertNotIn(wrong_secret, err_msg)
            finally:
                bot_launcher.stop_process(bot_proc, grace_s=5.0)
                for log_file in (bot_log, stdio_log):
                    if log_file.is_file():
                        log_text = log_file.read_text(encoding="utf-8", errors="replace")
                        self.assertNotIn(session.secret, log_text)
                        self.assertNotIn(wrong_secret, log_text)
                if bot_dir.exists():
                    shutil.rmtree(bot_dir, ignore_errors=False)

            self.assertEqual(bot_proc.poll(), 0)
            _assert_pid_not_running(self, bot_pid)
            self.assertFalse(bot_dir.exists())
            self.assertFalse(peer_ipc.exists())
            self.assertFalse(Path(f"{peer_ipc}.lock").exists())
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            self.assertEqual(session.inspect_primary()["remote_count"], 0)

        _assert_pid_not_running(self, session.primary_pid)
        _assert_pid_not_running(self, session.server_pid)
        self.assertFalse(session.root.exists())

    def test_real_server_assigns_secondary_first_then_primary_bot_for_mirror_host_and_cleans_up(self):
        with EphemeralLocalSession(
            self.client_bin, self.server_bin, game_role="secondary"
        ) as session:
            game = session.game_snapshot
            # Confirm real server honors --role secondary when the secondary client enters first.
            self.assertTrue(game["server_connected"])
            self.assertEqual(game["local_player_id"], 1)
            self.assertEqual(game["assigned_role"], "secondary")
            self.assertEqual(game["attach_state"], "None")
            self.assertFalse(game["local"]["valid"])
            self.assertEqual(game["remote_count"], 0)

            mirror_args = [
                "--game-ipc",
                str(session.game_ipc),
                "--server",
                session.server_addr,
                "--secret-file",
                str(session.secret_file),
                "--scenario",
                "mirror-host",
                "--duration",
                "26",
            ]

            # CLI fails closed when the secondary game client has no attached game.
            res = self._run_launcher_cli(session, mirror_args)
            self.assertEqual(res.returncode, 1)
            self.assertIn("secondary game is not attached (attach_state='None')", res.stderr)
            self.assertNotIn(session.secret, res.stdout)
            self.assertNotIn(session.secret, res.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            self.assertEqual(session.inspect_game()["remote_count"], 0)

            dry_live = self._run_launcher_cli(session, [*mirror_args, "--dry-run"])
            self.assertEqual(dry_live.returncode, 1)
            self.assertIn("secondary game is not attached (attach_state='None')", dry_live.stderr)
            self.assertNotIn(session.secret, dry_live.stdout)
            self.assertNotIn(session.secret, dry_live.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # Exercise the real primary-bot connection, secret hygiene, observer guard, and cleanup.
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = (
                    bot_launcher.create_temp_bot_workspace(session.game_ipc)
                )

            self.assertEqual(bot_dir.parent.resolve(), session.bot_tmp.resolve())
            self.assertEqual(stat.S_IMODE(bot_dir.stat().st_mode), 0o700)
            self.assertNotEqual(peer_ipc.resolve(), session.game_ipc.resolve())

            dirty_env = dict(session.env)
            dirty_env["COOP_QA_SECRET"] = session.secret
            dirty_env["EXTRA_SECRET_TOKEN"] = "ShouldNotInherit"
            child_env = bot_launcher.build_child_env(dirty_env, secret=session.secret)

            bot_cmd = bot_launcher.build_bot_client_command(
                self.client_bin,
                server=session.server_addr,
                bot_name="PrimaryBot",
                peer_ipc=peer_ipc,
                bot_role="primary",
                bot_log=bot_log,
                features=game.get("feature_flags"),
            )
            self.assertEqual(bot_cmd[bot_cmd.index("--role") + 1], "primary")
            self.assertIn("--secret-stdin", bot_cmd)
            self.assertNotIn("--secret", bot_cmd)

            bot_proc = None
            bot_pid = None
            try:
                with open_private_binary_log(stdio_log) as stdio_fh:
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=child_env,
                    )
                    bot_pid = bot_proc.pid
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)

                    peer = bot_launcher.wait_for_bot_ready(
                        bot_proc,
                        self.client_bin,
                        peer_ipc,
                        game["local_player_id"],
                        expected_role="primary",
                        timeout_s=8.0,
                        inspect_fn=lambda c, p: bot_launcher.inspect_ipc(
                            c, p, env=child_env
                        ),
                        stdio_log=stdio_log,
                        secret=session.secret,
                    )

                self.assertTrue(peer["server_connected"])
                self.assertEqual(peer["assigned_role"], "primary")
                self.assertNotEqual(peer["local_player_id"], game["local_player_id"])
                self.assertIn(peer["attach_state"], ("None", "Stopped"))

                secret_bytes = session.secret.encode("utf-8")
                cmdline_bytes = Path(f"/proc/{bot_pid}/cmdline").read_bytes()
                environ_bytes = Path(f"/proc/{bot_pid}/environ").read_bytes()
                self.assertIn(b"--role\x00primary", cmdline_bytes)
                self.assertIn(b"--secret-stdin", cmdline_bytes)
                self.assertNotIn(secret_bytes, cmdline_bytes)
                self.assertNotIn(secret_bytes, environ_bytes)
                self.assertNotIn(b"COOP_QA_SECRET", environ_bytes)

                # Secondary client keeps its real 'secondary' role and observes the primary bot.
                sec_with_bot = session.wait_game_remote_count(1, timeout_s=5.0)
                self.assertEqual(sec_with_bot["assigned_role"], "secondary")
                remote_pairs = [
                    (r.get("id"), r.get("role"))
                    for r in sec_with_bot.get("remotes", [])
                ]
                self.assertIn((peer["local_player_id"], "primary"), remote_pairs)

                # qa/one_game.py --scenario mirror-host independently rejects an unattached secondary game.
                observer_cmd = bot_launcher.build_observer_command(
                    OBSERVER_SCRIPT,
                    game_ipc=session.game_ipc,
                    peer_ipc=peer_ipc,
                    scenario="mirror-host",
                    duration=26,
                    client_bin=self.client_bin,
                )
                obs_res = subprocess.run(
                    observer_cmd,
                    capture_output=True,
                    text=True,
                    timeout=10,
                    env=child_env,
                )
                self.assertEqual(obs_res.returncode, 1)
                self.assertIn("game not ready", obs_res.stderr)
                self.assertNotIn(session.secret, obs_res.stdout)
                self.assertNotIn(session.secret, obs_res.stderr)
            finally:
                bot_launcher.stop_process(bot_proc, grace_s=5.0)
                for log_file in (bot_log, stdio_log):
                    if log_file.is_file():
                        self.assertNotIn(
                            session.secret,
                            log_file.read_text(encoding="utf-8", errors="replace"),
                        )
                if bot_dir.exists():
                    shutil.rmtree(bot_dir, ignore_errors=False)

            self.assertEqual(bot_proc.poll(), 0)
            _assert_pid_not_running(self, bot_pid)
            self.assertFalse(bot_dir.exists())
            self.assertFalse(peer_ipc.exists())
            self.assertFalse(Path(f"{peer_ipc}.lock").exists())
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            after_stop = session.wait_game_remote_count(0, timeout_s=5.0)
            self.assertEqual(after_stop["assigned_role"], "secondary")

        _assert_pid_not_running(self, session.game_pid)
        _assert_pid_not_running(self, session.server_pid)
        self.assertFalse(session.root.exists())

    def test_real_opposite_and_negative_roles_fail_closed_without_role_swap_or_leaks(self):
        # Case A: secondary client enters first -> primary-game scenarios and secondary bot fail closed.
        with EphemeralLocalSession(
            self.client_bin, self.server_bin, game_role="secondary"
        ) as session:
            self.assertEqual(session.game_snapshot["assigned_role"], "secondary")

            for scenario, duration in (("standin-combat", "36"), ("follow-owner", "5")):
                res = self._run_launcher_cli(
                    session,
                    [
                        "--game-ipc",
                        str(session.game_ipc),
                        "--server",
                        session.server_addr,
                        "--secret-file",
                        str(session.secret_file),
                        "--scenario",
                        scenario,
                        "--duration",
                        duration,
                    ],
                )
                self.assertEqual(res.returncode, 1)
                self.assertIn("live game must have role 'primary' (found 'secondary')", res.stderr)
                self.assertNotIn(session.secret, res.stdout)
                self.assertNotIn(session.secret, res.stderr)
                self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # Spawning a second --role secondary client while secondary is taken causes the real
            # server to assign 'primary' without swapping the first client; wait_for_bot_ready fails closed.
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = (
                    bot_launcher.create_temp_bot_workspace(session.game_ipc)
                )
            child_env = bot_launcher.build_child_env(session.env, secret=session.secret)
            bot_cmd = bot_launcher.build_bot_client_command(
                self.client_bin,
                server=session.server_addr,
                bot_name="WrongSecBot",
                peer_ipc=peer_ipc,
                bot_role="secondary",
                bot_log=bot_log,
            )
            bot_proc = None
            bot_pid = None
            try:
                with open_private_binary_log(stdio_log) as stdio_fh:
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=child_env,
                    )
                    bot_pid = bot_proc.pid
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)
                    with self.assertRaisesRegex(
                        RuntimeError,
                        "secondary bot was assigned role 'primary' instead of 'secondary'",
                    ):
                        bot_launcher.wait_for_bot_ready(
                            bot_proc,
                            self.client_bin,
                            peer_ipc,
                            session.game_snapshot["local_player_id"],
                            expected_role="secondary",
                            timeout_s=8.0,
                            inspect_fn=lambda c, p: bot_launcher.inspect_ipc(
                                c, p, env=child_env
                            ),
                            stdio_log=stdio_log,
                            secret=session.secret,
                        )
            finally:
                bot_launcher.stop_process(bot_proc, grace_s=5.0)
                if bot_dir.exists():
                    shutil.rmtree(bot_dir, ignore_errors=False)

            self.assertEqual(bot_proc.poll(), 0)
            _assert_pid_not_running(self, bot_pid)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            after_a = session.wait_game_remote_count(0, timeout_s=5.0)
            self.assertEqual(after_a["assigned_role"], "secondary")

        _assert_pid_not_running(self, session.game_pid)
        _assert_pid_not_running(self, session.server_pid)
        self.assertFalse(session.root.exists())

        # Case B: primary client enters first -> mirror-host scenario and primary bot fail closed.
        with EphemeralLocalSession(
            self.client_bin, self.server_bin, game_role="primary"
        ) as session:
            self.assertEqual(session.game_snapshot["assigned_role"], "primary")

            res = self._run_launcher_cli(
                session,
                [
                    "--game-ipc",
                    str(session.game_ipc),
                    "--server",
                    session.server_addr,
                    "--secret-file",
                    str(session.secret_file),
                    "--scenario",
                    "mirror-host",
                    "--duration",
                    "26",
                ],
            )
            self.assertEqual(res.returncode, 1)
            self.assertIn("live game must have role 'secondary' (found 'primary')", res.stderr)
            self.assertNotIn(session.secret, res.stdout)
            self.assertNotIn(session.secret, res.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

            # Spawning a second --role primary client while primary is taken causes the real
            # server to assign 'secondary' without stealing primary; wait_for_bot_ready fails closed.
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = (
                    bot_launcher.create_temp_bot_workspace(session.game_ipc)
                )
            child_env = bot_launcher.build_child_env(session.env, secret=session.secret)
            bot_cmd = bot_launcher.build_bot_client_command(
                self.client_bin,
                server=session.server_addr,
                bot_name="WrongPriBot",
                peer_ipc=peer_ipc,
                bot_role="primary",
                bot_log=bot_log,
            )
            bot_proc = None
            bot_pid = None
            try:
                with open_private_binary_log(stdio_log) as stdio_fh:
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=child_env,
                    )
                    bot_pid = bot_proc.pid
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)
                    with self.assertRaisesRegex(
                        RuntimeError,
                        "primary bot was assigned role 'secondary' instead of 'primary'",
                    ):
                        bot_launcher.wait_for_bot_ready(
                            bot_proc,
                            self.client_bin,
                            peer_ipc,
                            session.game_snapshot["local_player_id"],
                            expected_role="primary",
                            timeout_s=8.0,
                            inspect_fn=lambda c, p: bot_launcher.inspect_ipc(
                                c, p, env=child_env
                            ),
                            stdio_log=stdio_log,
                            secret=session.secret,
                        )
            finally:
                bot_launcher.stop_process(bot_proc, grace_s=5.0)
                if bot_dir.exists():
                    shutil.rmtree(bot_dir, ignore_errors=False)

            self.assertEqual(bot_proc.poll(), 0)
            _assert_pid_not_running(self, bot_pid)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])
            after_b = session.wait_game_remote_count(0, timeout_s=5.0)
            self.assertEqual(after_b["assigned_role"], "primary")

        _assert_pid_not_running(self, session.game_pid)
        _assert_pid_not_running(self, session.server_pid)
        self.assertFalse(session.root.exists())

    def test_movement_matrix_dry_run_and_role_guards_against_real_localhost(self):
        with EphemeralLocalSession(
            self.client_bin, self.server_bin, start_processes=True, game_role="primary"
        ) as session:
            common_args = [
                "--game-ipc", str(session.game_ipc),
                "--server", session.server_addr,
                "--secret-file", str(session.secret_file),
                "--scenario", "movement-matrix",
                "--duration", "36",
            ]
            # 1. Offline dry-run plan for movement-matrix succeeds cleanly with redacted stdin secret.
            res_plan = self._run_launcher_cli(
                session,
                [*common_args, "--dry-run", "--skip-preflight"],
            )
            self.assertEqual(res_plan.returncode, 0, res_plan.stderr)
            self.assertNotIn(session.secret, res_plan.stdout)
            plan = json.loads(res_plan.stdout)
            self.assertEqual(plan["scenario"], "movement-matrix")
            self.assertEqual(plan["game_role"], "primary")
            self.assertEqual(plan["bot_role"], "secondary")
            self.assertEqual(plan["secret_delivery"], "stdin-pipe")

            # 2. Live preflight against unattached primary client fails closed without temp leaks.
            res_unattached = self._run_launcher_cli(
                session,
                [*common_args, "--dry-run"],
            )
            self.assertNotEqual(res_unattached.returncode, 0)
            self.assertIn("not attached", res_unattached.stderr)
            self.assertNotIn(session.secret, res_unattached.stderr)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux-only real-binary target/debug tests")
class TargetDebugMovementMatrixIntegrationTests(unittest.TestCase):
    """Real-binary pass/fail tests strictly against freshly built target/debug binaries.

    Separated cleanly from prebuilt `dist/linux/` checks so un-rebuilt `dist/` binaries never
    mask or block `movement-matrix` and `inspect --json` verification.
    """

    @classmethod
    def setUpClass(cls):
        cls.client_bin, cls.server_bin = find_target_debug_binaries()
        if cls.client_bin is None or cls.server_bin is None:
            raise unittest.SkipTest(
                "freshly compiled target/debug/coop-client and target/debug/coop-server are required"
            )

    def _run_launcher_cli(self, session, extra_args, *, timeout_s=20.0):
        cmd = [
            sys.executable, "-I", str(LAUNCHER_SCRIPT),
            "--client", str(self.client_bin),
            "--observer", str(OBSERVER_SCRIPT),
            "--config", str(session.empty_config),
            *extra_args,
        ]
        return subprocess.run(
            cmd,
            env=session.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout_s,
            check=False,
        )

    def test_target_debug_movement_matrix_fail_closed_guards_and_combat_off(self):
        with EphemeralLocalSession(
            self.client_bin, self.server_bin, start_processes=True, game_role="primary"
        ) as session:
            common = [
                "--game-ipc", str(session.game_ipc),
                "--server", session.server_addr,
                "--secret-file", str(session.secret_file),
                "--scenario", "movement-matrix",
                "--duration", "36",
            ]
            # 1. Combat-OFF dry-run plan passes cleanly when combat bit (0x100) is cleared.
            ok_plan = self._run_launcher_cli(
                session,
                [*common, "--dry-run", "--skip-preflight", "--features", "7", "--require-combat-off"],
            )
            self.assertEqual(ok_plan.returncode, 0, ok_plan.stderr)
            plan = json.loads(ok_plan.stdout)
            self.assertEqual(plan["feature_flags"], 7)
            self.assertFalse(plan["combat_enabled"])
            self.assertNotIn(session.secret, ok_plan.stdout)

            # 2. Combat-OFF dry-run plan fails closed when combat bit (0x100) is set.
            bad_combat = self._run_launcher_cli(
                session,
                [*common, "--dry-run", "--skip-preflight", "--features", "263", "--require-combat-off"],
            )
            self.assertNotEqual(bad_combat.returncode, 0)
            self.assertIn("combat feature bit is enabled", bad_combat.stderr)

            # 3. Live --follow-ipc pointing at unattached primary client fails closed cleanly (~4 s).
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = bot_launcher.create_temp_bot_workspace(session.game_ipc)
                stdio_fh = open_private_binary_log(stdio_log)
                bot_proc = None
                try:
                    bot_cmd = bot_launcher.build_bot_client_command(
                        self.client_bin,
                        server=session.server_addr,
                        bot_name="FailClosedBot",
                        peer_ipc=peer_ipc,
                        bot_role="secondary",
                        bot_log=bot_log,
                    )
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=bot_launcher.build_child_env(session.env, secret=session.secret),
                    )
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)
                    bot_launcher.wait_for_bot_ready(
                        bot_proc,
                        self.client_bin,
                        peer_ipc,
                        session.wait_game_remote_count(0)["local_player_id"],
                        expected_role="secondary",
                        timeout_s=10.0,
                        stdio_log=stdio_log,
                        secret=session.secret,
                    )
                    bridge_fail = subprocess.run(
                        [
                            str(self.client_bin),
                            "bridge",
                            "--ipc", str(peer_ipc),
                            "qa-peer",
                            "--scenario", "movement-matrix",
                            "--origin", "10,20,30",
                            "--duration", "34",
                            "--follow-ipc", str(session.game_ipc),
                        ],
                        env=bot_launcher.build_child_env(session.env, secret=session.secret),
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=14.0,
                        check=False,
                    )
                    self.assertNotEqual(bridge_fail.returncode, 0)
                    self.assertIn("owner stopped publishing valid positions", bridge_fail.stderr)

                    # 4. qa/one_game.py CLI independently refuses unattached primary IPC.
                    obs_fail = subprocess.run(
                        [
                            sys.executable, "-I", str(OBSERVER_SCRIPT),
                            "--game", str(session.game_ipc),
                            "--peer", str(peer_ipc),
                            "--scenario", "movement-matrix",
                            "--duration", "34",
                            "--client", str(self.client_bin),
                        ],
                        env=bot_launcher.build_child_env(session.env, secret=session.secret),
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=10.0,
                        check=False,
                    )
                    self.assertNotEqual(obs_fail.returncode, 0)
                    self.assertIn("game not ready", obs_fail.stderr)
                finally:
                    bot_launcher.stop_process(bot_proc, grace_s=5.0)
                    stdio_fh.close()
                    shutil.rmtree(bot_dir, ignore_errors=True)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])

    def test_target_debug_movement_matrix_streams_full_inspect_json_telemetry(self):
        """Real target/debug bridge + inspect --json end-to-end telemetry check (no faked game attach)."""
        with EphemeralLocalSession(
            self.client_bin,
            self.server_bin,
            start_processes=True,
            game_role="primary",
            duration_s=55,
            fake_pos="10,20,30",
        ) as session:
            pri_info = bot_launcher.inspect_ipc(self.client_bin, session.game_ipc)
            self.assertEqual(pri_info["magic"], "LARPC28")
            self.assertEqual(pri_info["version"], 28)
            self.assertEqual(pri_info["struct_size"], 309952)
            self.assertIn("local_anim", pri_info)
            self.assertIn("pop_funnel", pri_info)
            story_info = pri_info.get("story")
            self.assertIsInstance(story_info, dict)
            for key in (
                "valid", "host_id", "phase", "phase_code", "session_id", "mission_seq",
                "attempt_seq", "revision", "retry_armed", "host_connected", "objective",
                "last_outcome", "last_outcome_code", "last_outcome_mission_seq",
                "last_outcome_attempt_seq",
            ):
                self.assertIn(key, story_info)
            self.assertEqual(story_info["phase"], "Idle")
            self.assertEqual(pri_info["attach_state"], "None")
            self.assertEqual(pri_info["assigned_role"], "primary")

            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = bot_launcher.create_temp_bot_workspace(session.game_ipc)
                stdio_fh = open_private_binary_log(stdio_log)
                bot_proc = None
                bridge_proc = None
                try:
                    bot_cmd = bot_launcher.build_bot_client_command(
                        self.client_bin,
                        server=session.server_addr,
                        bot_name="MatrixJsonBot",
                        peer_ipc=peer_ipc,
                        bot_role="secondary",
                        bot_log=bot_log,
                        features=pri_info.get("feature_flags"),
                    )
                    child_env = bot_launcher.build_child_env(session.env, secret=session.secret)
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=child_env,
                    )
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)
                    bot_ready = bot_launcher.wait_for_bot_ready(
                        bot_proc,
                        self.client_bin,
                        peer_ipc,
                        pri_info["local_player_id"],
                        expected_role="secondary",
                        timeout_s=10.0,
                        stdio_log=stdio_log,
                        secret=session.secret,
                    )
                    bot_id = bot_ready["local_player_id"]

                    bridge_proc = subprocess.Popen(
                        [
                            str(self.client_bin),
                            "bridge",
                            "--ipc", str(peer_ipc),
                            "qa-peer",
                            "--scenario", "movement-matrix",
                            "--origin", "10,20,30",
                            "--duration", "34",
                        ],
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        env=child_env,
                    )

                    # Poll real `target/debug/coop-client inspect --once --json` at the exact
                    # movement-matrix cadence (60 ms) without faking `attach_state` or `stand_ins`.
                    seen = set()
                    saw_sprint = False
                    saw_paused = False
                    saw_crouch_still = False
                    saw_crouch_walk = False
                    saw_sc_approach = False
                    saw_sc_cancel = False
                    saw_sc_hold = False
                    saw_ride = False
                    deadline = time.monotonic() + 44.0
                    while bridge_proc.poll() is None:
                        frame = bot_launcher.inspect_ipc(self.client_bin, session.game_ipc)
                        self.assertEqual(frame["attach_state"], "None")
                        self.assertEqual(frame["world_pop_peds_live"], 0)
                        self.assertEqual(frame["world_pop_vehs_live"], 0)
                        remotes = [r for r in (frame.get("remotes") or []) if r["id"] == bot_id]
                        if remotes:
                            r = remotes[0]
                            for key in ("flags", "vel", "move_speed", "scenario_hash", "weapon_hash", "shots"):
                                self.assertIn(key, r)
                            flags = int(r["flags"])
                            vel = r["vel"]
                            spd = max(float(vel[0]) ** 2 + float(vel[1]) ** 2, 0.0) ** 0.5
                            spd = max(spd, float(r["move_speed"]))
                            self.assertEqual(one_game._parse_u32_hash(r["weapon_hash"]), 0)
                            self.assertEqual(int(r["shots"]), 0)
                            self.assertEqual(flags & one_game.FORBIDDEN_MATRIX_FLAGS, 0)
                            if (
                                abs(float(r["pos"][0])) + abs(float(r["pos"][1])) + abs(float(r["pos"][2])) > 0.01
                                and (flags & one_game.PFLAG_JUMPING) == 0
                            ):
                                self.assertLess(abs(float(r["pos"][2]) - 30.0), 0.05)

                            if flags & one_game.PFLAG_SPRINT:
                                if spd >= 4.5:
                                    saw_sprint = True
                                    seen.add("sprint")
                                elif saw_sprint and spd < 0.25:
                                    seen.add("coast-stop")
                            if r["paused"]:
                                saw_paused = True
                                seen.add("pause")
                            elif saw_paused:
                                seen.add("resume")
                            if flags == 0 and 0.30 <= spd <= 0.85:
                                seen.add("slow-walk")
                            if flags & one_game.PFLAG_CROUCH:
                                if spd < 0.25:
                                    saw_crouch_still = True
                                    seen.add("crouch-still")
                                elif spd >= 0.8:
                                    saw_crouch_walk = True
                                    seen.add("crouch-walk")
                            elif saw_crouch_still and not saw_crouch_walk and flags == 0:
                                seen.add("crouch-off")
                            if flags & one_game.PFLAG_JUMPING:
                                if spd < 0.35:
                                    seen.add("jump-still")
                                elif spd >= 1.5:
                                    seen.add("jump-moving")
                            sc_smoke = bool(
                                (flags & one_game.PFLAG_SCENARIO)
                                and one_game._parse_u32_hash(r["scenario_hash"]) == one_game.SCENARIO_SMOKING_HASH
                            )
                            if sc_smoke:
                                if not saw_sc_approach:
                                    saw_sc_approach = True
                                    seen.add("scenario-approach")
                                elif saw_sc_cancel:
                                    saw_sc_hold = True
                                    seen.add("scenario-hold")
                            elif (flags & one_game.PFLAG_SCENARIO) == 0:
                                if saw_sc_approach and not saw_sc_cancel:
                                    saw_sc_cancel = True
                                    seen.add("scenario-cancel")
                                elif saw_sc_hold:
                                    seen.add("scenario-exit")
                            if r["in_vehicle"] and r["vehicle_net_id"]:
                                if any(
                                    v["net_id"] == r["vehicle_net_id"]
                                    and v["owner_id"] == bot_id
                                    and v["age_ms"] >= 0
                                    for v in (frame.get("vehicles") or [])
                                ):
                                    saw_ride = True
                                    seen.add("ride")
                            elif saw_ride and not r["in_vehicle"] and r["vehicle_net_id"] == 0:
                                seen.add("exit")
                        self.assertLess(time.monotonic(), deadline, "movement-matrix bridge timed out")
                        time.sleep(one_game.MOVEMENT_POLL_INTERVAL_S)

                    _, bridge_stderr = bridge_proc.communicate(timeout=5)
                    self.assertEqual(bridge_proc.returncode, 0, bridge_stderr)
                    required = {
                        "sprint", "coast-stop", "pause", "resume", "slow-walk",
                        "crouch-still", "crouch-off", "crouch-walk",
                        "jump-still", "jump-moving",
                        "scenario-approach", "scenario-cancel", "scenario-hold", "scenario-exit",
                        "ride", "exit",
                    }
                    self.assertEqual(sorted(required - seen), [], f"missing telemetry via inspect --json; saw={sorted(seen)}")
                finally:
                    bot_launcher.stop_process(bridge_proc, grace_s=5.0)
                    bot_launcher.stop_process(bot_proc, grace_s=5.0)
                    stdio_fh.close()
                    shutil.rmtree(bot_dir, ignore_errors=True)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux-only dist/ separation check")
class DistLinuxRebuildSeparationTests(unittest.TestCase):
    """Explicitly separates prebuilt `dist/linux/` status from freshly compiled `target/debug/`."""

    def test_stale_dist_linux_inspect_never_produces_false_green_movement_matrix(self):
        dist_client, dist_server = find_dist_linux_binaries()
        if dist_client is None or dist_server is None:
            if os.environ.get("COOP_REQUIRE_DIST_LINUX") == "1":
                self.fail("COOP_REQUIRE_DIST_LINUX=1 set but dist/linux binaries not present")
            self.skipTest("dist/linux binaries not present")
        with EphemeralLocalSession(
            dist_client, dist_server, start_processes=True, game_role="primary"
        ) as session:
            with scoped_tmpdir(session.bot_tmp):
                bot_dir, peer_ipc, bot_log, stdio_log = bot_launcher.create_temp_bot_workspace(session.game_ipc)
                stdio_fh = open_private_binary_log(stdio_log)
                bot_proc = None
                try:
                    pri = bot_launcher.inspect_ipc(dist_client, session.game_ipc)
                    bot_cmd = [
                        *bot_launcher.build_bot_client_command(
                            dist_client,
                            server=session.server_addr,
                            bot_name="DistCheckBot",
                            peer_ipc=peer_ipc,
                            bot_role="secondary",
                            bot_log=bot_log,
                        ),
                        "--fake-pos",
                        "10,20,30",
                    ]
                    bot_proc = subprocess.Popen(
                        bot_cmd,
                        stdin=subprocess.PIPE,
                        stdout=stdio_fh,
                        stderr=subprocess.STDOUT,
                        env=bot_launcher.build_child_env(session.env, secret=session.secret),
                    )
                    bot_launcher.deliver_secret_stdin(bot_proc, session.secret)
                    bot = bot_launcher.wait_for_bot_ready(
                        bot_proc,
                        dist_client,
                        peer_ipc,
                        pri["local_player_id"],
                        expected_role="secondary",
                        timeout_s=10.0,
                        stdio_log=stdio_log,
                        secret=session.secret,
                    )
                    # Wait briefly until primary sees remote slot from dist/linux/coop-client.
                    snap = None
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline:
                        cur = bot_launcher.inspect_ipc(dist_client, session.game_ipc)
                        if cur.get("remotes"):
                            snap = cur
                            break
                        time.sleep(0.1)
                    self.assertIsNotNone(snap, "dist/linux primary did not receive remote slot")
                    remote = snap["remotes"][0]
                    has_new_fields = all(
                        k in remote for k in ("flags", "vel", "move_speed", "scenario_hash", "weapon_hash", "shots")
                    )
                    if not has_new_fields:
                        # Un-rebuilt dist/linux binary must fail closed in Observer, never pass blind.
                        frame = dict(snap)
                        frame["local"] = dict(frame["local"], valid=True, stand_ins=1)
                        obs = one_game.Observer("movement-matrix", bot["local_player_id"], expected_duration=34)
                        with self.assertRaisesRegex(RuntimeError, "missing remote movement telemetry fields"):
                            obs.observe(frame, now=0.0)
                finally:
                    bot_launcher.stop_process(bot_proc, grace_s=5.0)
                    stdio_fh.close()
                    shutil.rmtree(bot_dir, ignore_errors=True)
            self.assertEqual(session.leftover_bot_tmp_entries(), [])


if __name__ == "__main__":
    unittest.main()
