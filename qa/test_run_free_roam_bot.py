"""Mock-based offline tests for qa/run_free_roam_bot.py."""
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest
from unittest import mock

import run_free_roam_bot as bot_launcher


def make_executable(path):
    p = Path(path)
    p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    os.chmod(p, 0o755)
    return p


def primary_snapshot(
    *,
    attach_state="Attached",
    server_connected=True,
    local_valid=True,
    assigned_role="primary",
    local_player_id=1,
    in_mission=False,
    in_cutscene=False,
    game_heartbeat=100,
    client_heartbeat=200,
    remotes=None,
    remote_count=0,
    feature_flags=0x7FFF,
):
    return {
        "attach_state": attach_state,
        "server_connected": server_connected,
        "assigned_role": assigned_role,
        "local_player_id": local_player_id,
        "game_heartbeat": game_heartbeat,
        "client_heartbeat": client_heartbeat,
        "remote_count": remote_count,
        "feature_flags": feature_flags,
        "remotes": list(remotes or []),
        "local": {
            "valid": local_valid,
            "pos": [10.0, 20.0, 1.0],
            "in_mission": in_mission,
            "in_cutscene": in_cutscene,
            "stand_ins": 0,
        },
    }


def bot_snapshot(
    *,
    attach_state="None",
    server_connected=True,
    assigned_role="secondary",
    local_player_id=2,
):
    return {
        "attach_state": attach_state,
        "server_connected": server_connected,
        "assigned_role": assigned_role,
        "local_player_id": local_player_id,
        "game_heartbeat": 0,
        "client_heartbeat": 5,
    }


class FakeStdin:
    """In-memory writable binary pipe capturing piped stdin payloads and close state."""

    def __init__(self, *, broken_pipe=False):
        self._buf = io.BytesIO()
        self._broken_pipe = broken_pipe
        self.flushed = False
        self.closed = False

    def write(self, data):
        if self._broken_pipe:
            raise BrokenPipeError("child exited before reading stdin")
        return self._buf.write(data)

    def flush(self):
        self.flushed = True

    def close(self):
        self.closed = True

    def captured_bytes(self):
        return self._buf.getvalue()


class FakeProcess:
    """Minimal mock for subprocess.Popen tracking stdin, env, and terminate/kill/wait lifecycle."""

    def __init__(
        self,
        cmd,
        *,
        env=None,
        has_stdin_pipe=False,
        broken_stdin=False,
        returncode=None,
        stdout="",
        stderr="",
        communicate_side_effect=None,
        terminate_ignores=False,
        on_start=None,
    ):
        self.cmd = list(cmd)
        self.env = None if env is None else dict(env)
        self.stdin = FakeStdin(broken_pipe=broken_stdin) if has_stdin_pipe else None
        self.returncode = returncode
        self._stdout = stdout
        self._stderr = stderr
        self._communicate_side_effect = communicate_side_effect
        self._terminate_ignores = terminate_ignores
        self.terminated = False
        self.killed = False
        self.wait_calls = 0
        if on_start is not None:
            on_start(self)

    def poll(self):
        return self.returncode

    def communicate(self, timeout=None):
        if self._communicate_side_effect is not None:
            raise self._communicate_side_effect
        if self.returncode is None:
            self.returncode = 0
        return self._stdout, self._stderr

    def terminate(self):
        self.terminated = True
        if not self._terminate_ignores and self.returncode is None:
            self.returncode = -15

    def kill(self):
        self.killed = True
        self.returncode = -9

    def wait(self, timeout=None):
        self.wait_calls += 1
        if self._terminate_ignores and not self.killed:
            raise subprocess.TimeoutExpired(self.cmd, timeout or 1.0)
        if self.returncode is None:
            self.returncode = 0
        return self.returncode


class DetectionAndConfigTests(unittest.TestCase):
    def test_parses_launcher_ini_and_hides_secret_from_repr(self):
        secret = "SuperSecretSessionKey99"
        ini = (
            "# launcher config\n"
            "mode=host_play\n"
            "port=27065\n"
            f"secret={secret}\n"
            "ipc_path=/tmp/custom-game.ipc\n"
            "larp_folder=/opt/game-dir\n"
        )
        cfg = bot_launcher.parse_launcher_ini(ini, config_path=Path("/tmp/larp-coop-launcher.ini"))
        self.assertEqual(cfg.mode, "host_play")
        self.assertEqual(cfg.port, 27065)
        self.assertEqual(cfg.ipc_path, "/tmp/custom-game.ipc")
        self.assertEqual(cfg.larp_folder, "/opt/game-dir")
        self.assertTrue(cfg.has_secret)
        self.assertEqual(cfg.secret_value(), secret)
        self.assertNotIn(secret, repr(cfg))

    def test_config_search_order_prefers_explicit_then_beside_client_then_xdg(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            dist = root / "dist" / "linux"
            dist.mkdir(parents=True)
            client = make_executable(dist / "coop-client")
            xdg = root / "xdg"
            xdg_ini = xdg / "larp-coop" / "larp-coop-launcher.ini"
            xdg_ini.parent.mkdir(parents=True)
            xdg_ini.write_text("port=27077\n", encoding="utf-8")

            env = {"XDG_CONFIG_HOME": str(xdg), "HOME": str(root / "home")}
            self.assertEqual(bot_launcher.find_launcher_config(client, env=env), xdg_ini)

            beside_ini = dist / "larp-coop-launcher.ini"
            beside_ini.write_text("port=27066\n", encoding="utf-8")
            self.assertEqual(bot_launcher.find_launcher_config(client, env=env), beside_ini)

            explicit = root / "custom.ini"
            explicit.write_text("port=27088\n", encoding="utf-8")
            self.assertEqual(
                bot_launcher.find_launcher_config(client, explicit_config=explicit, env=env),
                explicit,
            )

    def test_ipc_detection_priority_and_game_folder_resolution(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            game_dir = root / "game"
            (game_dir / "amd" / "bin" / "mods").mkdir(parents=True)
            (game_dir / "amd" / "bin" / "larp.exe").write_bytes(b"")
            cli_ipc = root / "cli.ipc"
            ini_ipc = root / "ini.ipc"
            log_ipc = root / "logged.ipc"
            log_ipc.write_bytes(b"")
            client_log = root / "client.log"
            client_log.write_text(
                f"[0.1] starting v2.0.0 -> server 127.0.0.1:27071 (ipc {log_ipc}, name='P1', role=primary)\n",
                encoding="utf-8",
            )

            cfg_with_ipc = bot_launcher.LauncherSettings(ipc_path=str(ini_ipc), larp_folder=str(game_dir))
            self.assertEqual(
                bot_launcher.resolve_game_ipc(cli_ipc, cfg_with_ipc),
                (cli_ipc, "cli"),
            )
            self.assertEqual(
                bot_launcher.resolve_game_ipc(None, cfg_with_ipc, env={"COOP_IPC_PATH": "/tmp/env.ipc"}),
                (ini_ipc, "launcher-ini:ipc_path"),
            )

            cfg_with_folder = bot_launcher.LauncherSettings(larp_folder=str(game_dir))
            self.assertEqual(
                bot_launcher.resolve_game_ipc(None, cfg_with_folder, env={"COOP_IPC_PATH": "/tmp/alt.ipc"}),
                (Path("/tmp/alt.ipc"), "env:COOP_IPC_PATH"),
            )
            self.assertEqual(
                bot_launcher.resolve_game_ipc(None, cfg_with_folder, env={"LARP_COOP_IPC": "/tmp/primary.ipc"}),
                (Path("/tmp/primary.ipc"), "env:LARP_COOP_IPC"),
            )
            self.assertEqual(
                bot_launcher.resolve_game_ipc(None, cfg_with_folder, env={}),
                (game_dir / "amd" / "bin" / "mods" / "larp-coop-v2.ipc", "launcher-ini:larp_folder"),
            )

            empty_cfg = bot_launcher.LauncherSettings()
            self.assertEqual(
                bot_launcher.resolve_game_ipc(None, empty_cfg, env={}, client_log=client_log),
                (log_ipc, "client-log"),
            )
            self.assertEqual(
                bot_launcher.resolve_game_ipc(None, empty_cfg, env={}, temp_dir=root / "tmp"),
                (root / "tmp" / "larp-coop-v2.ipc", "default-temp"),
            )

    def test_server_and_port_detection_enforces_loopback(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ini_path = root / "larp-coop-launcher.ini"
            cfg_host = bot_launcher.LauncherSettings(config_path=ini_path, mode="host_play", port=27065)
            self.assertEqual(
                bot_launcher.resolve_local_server(None, None, cfg_host),
                ("127.0.0.1:27065", "launcher-ini:host_play"),
            )
            self.assertEqual(
                bot_launcher.resolve_local_server(None, 27099, cfg_host),
                ("127.0.0.1:27099", "cli:port"),
            )
            self.assertEqual(
                bot_launcher.resolve_local_server("[::1]:27080", None, cfg_host),
                ("[::1]:27080", "cli:server"),
            )

            # Non-loopback remote targets are always rejected.
            cfg_remote = bot_launcher.LauncherSettings(
                config_path=ini_path, mode="connect", port=27060, server_address="100.64.1.9:27060"
            )
            with self.assertRaisesRegex(RuntimeError, "non-local server"):
                bot_launcher.resolve_local_server(None, None, cfg_remote)
            with self.assertRaisesRegex(RuntimeError, "non-local server"):
                bot_launcher.resolve_local_server("192.168.1.25:27060", None, cfg_host)

            # Fallback to client.log and server.log when no INI exists.
            empty = bot_launcher.LauncherSettings()
            client_log = root / "client.log"
            client_log.write_text(
                "[1.0] starting v2 -> server 127.0.0.1:27072 (ipc /tmp/a.ipc, name='P1', role=primary)\n",
                encoding="utf-8",
            )
            self.assertEqual(
                bot_launcher.resolve_local_server(None, None, empty, client_log=client_log),
                ("127.0.0.1:27072", "client-log"),
            )
            server_log = root / "server.log"
            server_log.write_text(
                "[0.0] listening on 0.0.0.0:27073 (v2, proto v27, max_players=4)\n",
                encoding="utf-8",
            )
            self.assertEqual(
                bot_launcher.resolve_local_server(None, None, empty, server_log=server_log),
                ("127.0.0.1:27073", "server-log"),
            )


class SafetyAndSecretTests(unittest.TestCase):
    def test_cli_does_not_accept_plaintext_secret_flag(self):
        parser = bot_launcher.build_parser()
        stderr = io.StringIO()
        with mock.patch("sys.stderr", stderr):
            with self.assertRaises(SystemExit) as cm:
                parser.parse_args(["--secret", "leaked"])
        self.assertNotEqual(cm.exception.code, 0)

    def test_secret_precedence_and_redaction(self):
        with tempfile.TemporaryDirectory() as td:
            sf = Path(td) / "secret.txt"
            sf.write_text("file-secret-value\n", encoding="utf-8")
            os.chmod(sf, 0o644)
            warnings = []
            cfg = bot_launcher.LauncherSettings(_secret="ini-secret-value")

            val, src = bot_launcher.resolve_secret(
                sf,
                cfg,
                env={"COOP_QA_SECRET": "env-secret-value"},
                warn_fn=warnings.append,
            )
            self.assertEqual((val, src), ("file-secret-value", "secret-file"))
            self.assertEqual(len(warnings), 1)
            self.assertNotIn("file-secret-value", warnings[0])

            self.assertEqual(
                bot_launcher.resolve_secret(None, cfg, env={"COOP_QA_SECRET": "env-secret-value"}),
                ("env-secret-value", "env:COOP_QA_SECRET"),
            )
            self.assertEqual(
                bot_launcher.resolve_secret(None, cfg, env={}),
                ("ini-secret-value", "launcher-ini"),
            )
            self.assertEqual(
                bot_launcher.resolve_secret(
                    None,
                    bot_launcher.LauncherSettings(),
                    env={},
                    prompt_secret=True,
                    prompt_fn=lambda _p: "prompt-secret-value",
                    stdin_isatty=False,
                ),
                ("prompt-secret-value", "prompt"),
            )

        masked = bot_launcher.format_safe_command(
            ["coop-client", "--server", "127.0.0.1:27060", "--secret", "TopSecret42", "--role", "secondary"],
            secret="TopSecret42",
        )
        self.assertNotIn("TopSecret42", " ".join(masked))
        self.assertIn("[REDACTED]", masked)

        scrubbed = bot_launcher.redact_secrets(
            "failed cmd --secret TopSecret42 secret=OtherKey raw=TopSecret42",
            secret="TopSecret42",
        )
        self.assertNotIn("TopSecret42", scrubbed)
        self.assertNotIn("OtherKey", scrubbed)

        child_env = bot_launcher.build_child_env(
            {
                "PATH": "/usr/bin",
                "HOME": "/tmp/user",
                "COOP_QA_SECRET": "TopSecret42",
                "LARP_COOP_SECRET": "AnotherSecret",
                "CUSTOM_SECRET_VAR": "HiddenValue",
                "UNRELATED_KEY_HOLDING_SECRET": "TopSecret42",
            },
            secret="TopSecret42",
        )
        self.assertEqual(child_env, {"PATH": "/usr/bin", "HOME": "/tmp/user"})

    def test_scenario_and_duration_validation(self):
        self.assertEqual(
            bot_launcher.validate_scenario("standin-combat", 36),
            ("primary", "secondary"),
        )
        self.assertEqual(
            bot_launcher.validate_scenario("follow-owner", 5),
            ("primary", "secondary"),
        )
        self.assertEqual(
            bot_launcher.validate_scenario("mirror-host", 26),
            ("secondary", "primary"),
        )
        self.assertEqual(bot_launcher.scenario_roles("mirror-host"), ("secondary", "primary"))
        with self.assertRaisesRegex(RuntimeError, "unsupported scenario"):
            bot_launcher.validate_scenario("unknown-mode", 36)
        with self.assertRaisesRegex(RuntimeError, ">= 31s"):
            bot_launcher.validate_scenario("standin-combat", 20)
        with self.assertRaisesRegex(RuntimeError, ">= 26s"):
            bot_launcher.validate_scenario("mirror-host", 25)
        with self.assertRaisesRegex(RuntimeError, ">= 5s"):
            bot_launcher.validate_scenario("follow-owner", 4)
        with self.assertRaisesRegex(RuntimeError, ">= 5s"):
            bot_launcher.validate_scenario("follow-owner", True)

    def test_preflight_secondary_game_for_mirror_host_enforces_role_without_swapping(self):
        with tempfile.TemporaryDirectory() as td:
            ipc = Path(td) / "secondary-game.ipc"
            ipc.write_bytes(b"ipc")
            client = make_executable(Path(td) / "coop-client")

            cases = [
                (
                    [primary_snapshot(assigned_role="primary")],
                    "role 'secondary'",
                ),
                (
                    [primary_snapshot(assigned_role="secondary", attach_state="None")],
                    "secondary game is not attached",
                ),
                (
                    [primary_snapshot(assigned_role="secondary", in_mission=True)],
                    "active mission",
                ),
                (
                    [primary_snapshot(assigned_role="secondary", in_cutscene=True)],
                    "cutscene",
                ),
                (
                    [primary_snapshot(assigned_role="secondary", remote_count=1, remotes=[{"id": 2}])],
                    "connected remote peer",
                ),
                (
                    [
                        primary_snapshot(assigned_role="secondary", game_heartbeat=10, client_heartbeat=20),
                        primary_snapshot(assigned_role="secondary", game_heartbeat=10, client_heartbeat=21),
                    ],
                    "secondary game heartbeat is frozen",
                ),
            ]
            for snaps, pattern in cases:
                it = iter(snaps)
                with self.assertRaisesRegex(RuntimeError, pattern):
                    bot_launcher.preflight_live_game(
                        client,
                        ipc,
                        expected_role="secondary",
                        inspect_fn=lambda _c, _p, _it=it: next(_it),
                        sleep_fn=lambda _s: None,
                    )

            ok_snaps = iter([
                primary_snapshot(assigned_role="secondary", local_player_id=1, game_heartbeat=10, client_heartbeat=20),
                primary_snapshot(assigned_role="secondary", local_player_id=1, game_heartbeat=11, client_heartbeat=21),
            ])
            ok = bot_launcher.preflight_live_game(
                client,
                ipc,
                expected_role="secondary",
                inspect_fn=lambda _c, _p: next(ok_snaps),
                sleep_fn=lambda _s: None,
            )
            self.assertEqual(ok["assigned_role"], "secondary")
            self.assertEqual(ok["local_player_id"], 1)

    def test_preflight_rejects_mission_cutscene_wrong_role_stale_and_existing_remotes(self):
        with tempfile.TemporaryDirectory() as td:
            ipc = Path(td) / "game.ipc"
            ipc.write_bytes(b"ipc")
            client = make_executable(Path(td) / "coop-client")

            cases = [
                (
                    [primary_snapshot(in_mission=True)],
                    "active mission",
                ),
                (
                    [primary_snapshot(in_cutscene=True)],
                    "cutscene",
                ),
                (
                    [dict(primary_snapshot(), story={"valid": True, "phase": "PendingOutcome"})],
                    "authoritative story phase is 'PendingOutcome'",
                ),
                (
                    [dict(primary_snapshot(), story={"valid": True, "phase": "Active"})],
                    "authoritative story phase is 'Active'",
                ),
                (
                    [primary_snapshot(assigned_role="secondary")],
                    "role 'primary'",
                ),
                (
                    [primary_snapshot(attach_state="None")],
                    "not attached",
                ),
                (
                    [primary_snapshot(remote_count=1, remotes=[{"id": 2}])],
                    "connected remote peer",
                ),
                (
                    [
                        primary_snapshot(game_heartbeat=10, client_heartbeat=20),
                        primary_snapshot(game_heartbeat=10, client_heartbeat=21),
                    ],
                    "game heartbeat is frozen",
                ),
                (
                    [
                        primary_snapshot(game_heartbeat=10, client_heartbeat=20),
                        primary_snapshot(game_heartbeat=11, client_heartbeat=20),
                    ],
                    "client heartbeat is frozen",
                ),
            ]
            for snaps, pattern in cases:
                it = iter(snaps)
                with self.assertRaisesRegex(RuntimeError, pattern):
                    bot_launcher.preflight_primary_game(
                        client,
                        ipc,
                        inspect_fn=lambda _c, _p, _it=it: next(_it),
                        sleep_fn=lambda _s: None,
                    )

            # Valid IPC v27 snapshots in Idle story phase pass cleanly (even with existing remotes when opted in).
            snaps = iter([
                dict(
                    primary_snapshot(game_heartbeat=10, client_heartbeat=20, remote_count=1, remotes=[{"id": 2}]),
                    magic="LARPC27",
                    version=27,
                    struct_size=309952,
                    story={"valid": True, "phase": "Idle"},
                ),
                dict(
                    primary_snapshot(game_heartbeat=11, client_heartbeat=21, remote_count=1, remotes=[{"id": 2}]),
                    magic="LARPC27",
                    version=27,
                    struct_size=309952,
                    story={"valid": True, "phase": "Idle"},
                ),
            ])
            ok = bot_launcher.preflight_primary_game(
                client,
                ipc,
                inspect_fn=lambda _c, _p: next(snaps),
                sleep_fn=lambda _s: None,
                allow_existing_remotes=True,
            )
            self.assertEqual(ok["local_player_id"], 1)


class MockedLifecycleTests(unittest.TestCase):
    def _make_env(self, root):
        client = make_executable(root / "coop-client")
        observer = root / "one_game.py"
        observer.write_text("# mock observer\n", encoding="utf-8")
        game_ipc = root / "primary.ipc"
        game_ipc.write_bytes(b"primary")
        return client, observer, game_ipc

    def test_happy_path_attaches_secondary_runs_observer_and_cleans_up_temp_ipc(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            secret = "PrivateTrialSecret99"
            spawned = []
            created_peer_ipc = []
            primary_calls = [0]

            def fake_inspect(_client, path):
                p = Path(path)
                if p == game_ipc:
                    primary_calls[0] += 1
                    return primary_snapshot(
                        game_heartbeat=100 + primary_calls[0],
                        client_heartbeat=200 + primary_calls[0],
                        feature_flags=0x1234,
                    )
                return bot_snapshot(local_player_id=2, assigned_role="secondary")

            def fake_popen(cmd, **kwargs):
                if str(cmd[0]) == str(client):
                    self.assertEqual(kwargs.get("stdin"), subprocess.PIPE)
                    peer_idx = cmd.index("--ipc") + 1
                    peer_path = Path(cmd[peer_idx])
                    created_peer_ipc.append(peer_path)
                    # Temp directory must be owner-only (0o700) and distinct from game IPC.
                    self.assertEqual(stat.S_IMODE(peer_path.parent.stat().st_mode), 0o700)
                    self.assertNotEqual(peer_path.resolve(), game_ipc.resolve())
                    # Simulate coop-client creating its IPC + single-instance lockfile.
                    peer_path.write_bytes(b"bot-ipc")
                    Path(f"{peer_path}.lock").write_text("99999\n", encoding="utf-8")
                    proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True)
                    spawned.append(("bot", proc))
                    return proc

                self.assertEqual(cmd[1], "-I")
                self.assertEqual(Path(cmd[2]), observer)
                payload = json.dumps({
                    "scenario": "standin-combat",
                    "observed": ["exit", "ride", "stand-in"],
                })
                proc = FakeProcess(cmd, env=kwargs.get("env"), stdout=payload, stderr="")
                spawned.append(("observer", proc))
                return proc

            parent_env = {
                "PATH": "/usr/bin",
                "COOP_QA_SECRET": secret,
                "EXTRA_SECRET": "ShouldNotInherit",
                "OPAQUE_COPY": secret,
            }
            result = bot_launcher.run_free_roam_trial(
                scenario="standin-combat",
                duration=36,
                client_bin=client,
                one_game_path=observer,
                game_ipc=game_ipc,
                server="127.0.0.1:27065",
                secret=secret,
                bot_name="SecondaryBot",
                platform="linux",
                base_env=parent_env,
                inspect_fn=fake_inspect,
                popen_fn=fake_popen,
                sleep_fn=lambda _s: None,
            )

            self.assertEqual(result["bot_player_id"], 2)
            self.assertEqual(result["bot_role"], "secondary")
            self.assertEqual(result["observer"]["scenario"], "standin-combat")
            self.assertEqual([tag for tag, _ in spawned], ["bot", "observer"])

            bot_proc = spawned[0][1]
            obs_proc = spawned[1][1]
            # Secret must go strictly over stdin pipe — NEVER in argv or inherited env!
            self.assertIn("--secret-stdin", bot_proc.cmd)
            self.assertNotIn("--secret", bot_proc.cmd)
            self.assertNotIn(secret, " ".join(bot_proc.cmd))
            self.assertEqual(bot_proc.stdin.captured_bytes(), f"{secret}\n".encode("utf-8"))
            self.assertTrue(bot_proc.stdin.flushed)
            self.assertTrue(bot_proc.stdin.closed)
            for proc in (bot_proc, obs_proc):
                self.assertEqual(proc.env, {"PATH": "/usr/bin"})
                self.assertNotIn("COOP_QA_SECRET", proc.env)
                self.assertNotIn(secret, " ".join(proc.env.values()))

            self.assertIn("--role", bot_proc.cmd)
            self.assertEqual(bot_proc.cmd[bot_proc.cmd.index("--role") + 1], "secondary")
            self.assertEqual(bot_proc.cmd[bot_proc.cmd.index("--features") + 1], str(0x1234))
            self.assertTrue(bot_proc.terminated)
            self.assertFalse(bot_proc.killed)

            # Unique temporary bot IPC, lockfile, and parent directory must be removed; primary IPC untouched.
            peer_path = created_peer_ipc[0]
            self.assertFalse(peer_path.exists())
            self.assertFalse(Path(f"{peer_path}.lock").exists())
            self.assertFalse(peer_path.parent.exists())
            self.assertTrue(game_ipc.exists())

    def test_early_bot_exit_handles_broken_pipe_redacts_secret_and_cleans_up_temp_dir(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            secret = "DoNotLeakThisKey77"
            created_dirs = []
            primary_calls = [0]

            def fake_inspect(_client, path):
                primary_calls[0] += 1
                return primary_snapshot(
                    game_heartbeat=10 + primary_calls[0],
                    client_heartbeat=20 + primary_calls[0],
                )

            def fake_popen(cmd, **kwargs):
                peer_path = Path(cmd[cmd.index("--ipc") + 1])
                created_dirs.append(peer_path.parent)
                kwargs["stdout"].write(
                    f"error: unexpected argument '--secret-stdin' with secret={secret}\n".encode("utf-8")
                )
                kwargs["stdout"].flush()
                return FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True, broken_stdin=True, returncode=2)

            with self.assertRaises(RuntimeError) as cm:
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=10,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret=secret,
                    platform="linux",
                    inspect_fn=fake_inspect,
                    popen_fn=fake_popen,
                    sleep_fn=lambda _s: None,
                )

            msg = str(cm.exception)
            self.assertIn("exited early with code 2", msg)
            self.assertIn("rebuild dist/linux/coop-client", msg)
            self.assertNotIn(secret, msg)
            self.assertIn("[REDACTED]", msg)
            self.assertFalse(created_dirs[0].exists())

    def test_interrupt_and_stuck_children_trigger_sigkill_fallback_and_temp_cleanup(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            spawned = []
            created_dirs = []
            primary_calls = [0]

            def fake_inspect(_client, path):
                if Path(path) == game_ipc:
                    primary_calls[0] += 1
                    return primary_snapshot(
                        game_heartbeat=1 + primary_calls[0],
                        client_heartbeat=1 + primary_calls[0],
                    )
                return bot_snapshot()

            def fake_popen(cmd, **kwargs):
                if str(cmd[0]) == str(client):
                    peer_path = Path(cmd[cmd.index("--ipc") + 1])
                    created_dirs.append(peer_path.parent)
                    peer_path.write_bytes(b"bot")
                    proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True, terminate_ignores=True)
                    spawned.append(proc)
                    return proc
                proc = FakeProcess(
                    cmd,
                    env=kwargs.get("env"),
                    communicate_side_effect=KeyboardInterrupt(),
                    terminate_ignores=True,
                )
                spawned.append(proc)
                return proc

            with self.assertRaises(KeyboardInterrupt):
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=15,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="TempKey123",
                    platform="linux",
                    inspect_fn=fake_inspect,
                    popen_fn=fake_popen,
                    sleep_fn=lambda _s: None,
                )

            self.assertEqual(len(spawned), 2)
            for proc in spawned:
                self.assertTrue(proc.terminated)
                self.assertTrue(proc.killed)
            self.assertFalse(created_dirs[0].exists())
            self.assertTrue(game_ipc.exists())

    def test_dry_run_skip_preflight_outputs_stdin_pipe_plan_without_secret(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            secret = "DryRunHiddenKey88"
            ini = root / "larp-coop-launcher.ini"
            ini.write_text(
                f"mode=host_play\nport=27068\nsecret={secret}\nipc_path={game_ipc}\n",
                encoding="utf-8",
            )
            stdout = io.StringIO()
            stderr = io.StringIO()
            with mock.patch("sys.stdout", stdout), mock.patch("sys.stderr", stderr):
                rc = bot_launcher.main([
                    "--client", str(client),
                    "--observer", str(observer),
                    "--config", str(ini),
                    "--scenario", "follow-owner",
                    "--duration", "60",
                    "--dry-run",
                    "--skip-preflight",
                ])
            self.assertEqual(rc, 0, stderr.getvalue())
            out_text = stdout.getvalue()
            self.assertNotIn(secret, out_text)
            self.assertNotIn(secret, stderr.getvalue())
            plan = json.loads(out_text)
            self.assertTrue(plan["dry_run"])
            self.assertEqual(plan["server"], "127.0.0.1:27068")
            self.assertEqual(plan["game_ipc"], str(game_ipc))
            self.assertEqual(plan["secret_source"], "launcher-ini")
            self.assertEqual(plan["secret_delivery"], "stdin-pipe")
            self.assertIn("--secret-stdin", plan["bot_command_preview"])
            self.assertNotIn("--secret", plan["bot_command_preview"])

    def test_skip_preflight_rejected_without_dry_run(self):
        stderr = io.StringIO()
        with mock.patch("sys.stderr", stderr):
            rc = bot_launcher.main(["--skip-preflight"])
        self.assertEqual(rc, 1)
        self.assertIn("--dry-run", stderr.getvalue())

    def test_rejects_non_linux_platform_wrong_bot_role_connect_timeout_and_observer_error(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)

            # 1. Non-Linux fails closed before inspecting or spawning.
            with self.assertRaisesRegex(RuntimeError, "Linux only"):
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=10,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="Key1",
                    platform="win32",
                )

            # 2. Bot receives wrong role ('primary') -> terminates bot and cleans temp dir.
            primary_calls = [0]
            created_dirs = []
            procs = []

            def inspect_wrong_role(_c, path):
                if Path(path) == game_ipc:
                    primary_calls[0] += 1
                    return primary_snapshot(
                        game_heartbeat=1 + primary_calls[0],
                        client_heartbeat=1 + primary_calls[0],
                    )
                return bot_snapshot(assigned_role="primary", local_player_id=2)

            def popen_bot_only(cmd, **kwargs):
                peer_path = Path(cmd[cmd.index("--ipc") + 1])
                created_dirs.append(peer_path.parent)
                peer_path.write_bytes(b"bot")
                proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True)
                procs.append(proc)
                return proc

            with self.assertRaisesRegex(RuntimeError, "instead of 'secondary'"):
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=10,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="Key2",
                    platform="linux",
                    inspect_fn=inspect_wrong_role,
                    popen_fn=popen_bot_only,
                    sleep_fn=lambda _s: None,
                )
            self.assertTrue(procs[-1].terminated)
            self.assertFalse(created_dirs[-1].exists())

            # 3. Handshake timeout -> terminates bot and cleans temp dir.
            clock = [0.0]

            def fake_monotonic():
                clock[0] += 5.0
                return clock[0]

            def inspect_unconnected(_c, path):
                if Path(path) == game_ipc:
                    primary_calls[0] += 1
                    return primary_snapshot(
                        game_heartbeat=10 + primary_calls[0],
                        client_heartbeat=10 + primary_calls[0],
                    )
                return bot_snapshot(server_connected=False, local_player_id=0)

            with self.assertRaisesRegex(RuntimeError, "timed out"):
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=10,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="Key3",
                    connect_timeout_s=8.0,
                    platform="linux",
                    inspect_fn=inspect_unconnected,
                    popen_fn=popen_bot_only,
                    monotonic_fn=fake_monotonic,
                    sleep_fn=lambda _s: None,
                )
            self.assertTrue(procs[-1].terminated)
            self.assertFalse(created_dirs[-1].exists())

            # 4. Observer failure scrubs secret from stderr, terminates bot, cleans temp dir.
            secret = "ObserverSecretLeak55"
            obs_procs = []

            def inspect_ok(_c, path):
                if Path(path) == game_ipc:
                    primary_calls[0] += 1
                    return primary_snapshot(
                        game_heartbeat=100 + primary_calls[0],
                        client_heartbeat=100 + primary_calls[0],
                    )
                return bot_snapshot()

            def popen_failing_observer(cmd, **kwargs):
                if str(cmd[0]) == str(client):
                    peer_path = Path(cmd[cmd.index("--ipc") + 1])
                    created_dirs.append(peer_path.parent)
                    peer_path.write_bytes(b"bot")
                    proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True)
                    obs_procs.append(proc)
                    return proc
                proc = FakeProcess(
                    cmd,
                    env=kwargs.get("env"),
                    returncode=1,
                    stderr=f"RuntimeError: failed with secret={secret}\n",
                )
                obs_procs.append(proc)
                return proc

            with self.assertRaises(RuntimeError) as cm:
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=10,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret=secret,
                    platform="linux",
                    inspect_fn=inspect_ok,
                    popen_fn=popen_failing_observer,
                    sleep_fn=lambda _s: None,
                )
            self.assertNotIn(secret, str(cm.exception))
            self.assertIn("[REDACTED]", str(cm.exception))
            self.assertTrue(obs_procs[0].terminated)
            self.assertFalse(created_dirs[-1].exists())

    def test_mirror_host_attaches_primary_bot_to_secondary_game_and_cleans_up_temp_ipc(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            secret = "MirrorHostSecret42"
            spawned = []
            created_peer_ipc = []
            game_calls = [0]

            def fake_inspect(_client, path):
                p = Path(path)
                if p == game_ipc:
                    game_calls[0] += 1
                    return primary_snapshot(
                        assigned_role="secondary",
                        local_player_id=1,
                        game_heartbeat=50 + game_calls[0],
                        client_heartbeat=80 + game_calls[0],
                        feature_flags=0x4321,
                    )
                return bot_snapshot(local_player_id=2, assigned_role="primary")

            def fake_popen(cmd, **kwargs):
                if str(cmd[0]) == str(client):
                    self.assertEqual(kwargs.get("stdin"), subprocess.PIPE)
                    peer_path = Path(cmd[cmd.index("--ipc") + 1])
                    created_peer_ipc.append(peer_path)
                    self.assertEqual(stat.S_IMODE(peer_path.parent.stat().st_mode), 0o700)
                    self.assertNotEqual(peer_path.resolve(), game_ipc.resolve())
                    peer_path.write_bytes(b"bot-ipc")
                    Path(f"{peer_path}.lock").write_text("99999\n", encoding="utf-8")
                    proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True)
                    spawned.append(("bot", proc))
                    return proc

                payload = json.dumps({
                    "scenario": "mirror-host",
                    "observed": ["clear", "stand-in", "traffic", "wanted"],
                })
                proc = FakeProcess(cmd, env=kwargs.get("env"), stdout=payload, stderr="")
                spawned.append(("observer", proc))
                return proc

            result = bot_launcher.run_free_roam_trial(
                scenario="mirror-host",
                duration=30,
                client_bin=client,
                one_game_path=observer,
                game_ipc=game_ipc,
                server="127.0.0.1:27065",
                secret=secret,
                bot_name="PrimaryBot",
                platform="linux",
                base_env={"PATH": "/usr/bin", "COOP_QA_SECRET": secret},
                inspect_fn=fake_inspect,
                popen_fn=fake_popen,
                sleep_fn=lambda _s: None,
            )

            self.assertEqual(result["scenario"], "mirror-host")
            self.assertEqual(result["game_role"], "secondary")
            self.assertEqual(result["game_player_id"], 1)
            self.assertEqual(result["bot_role"], "primary")
            self.assertEqual(result["bot_player_id"], 2)
            self.assertEqual(result["primary_player_id"], 2)
            self.assertEqual([tag for tag, _ in spawned], ["bot", "observer"])

            bot_proc = spawned[0][1]
            obs_proc = spawned[1][1]
            self.assertEqual(bot_proc.cmd[bot_proc.cmd.index("--role") + 1], "primary")
            self.assertIn("--secret-stdin", bot_proc.cmd)
            self.assertNotIn("--secret", bot_proc.cmd)
            self.assertNotIn(secret, " ".join(bot_proc.cmd))
            self.assertEqual(bot_proc.stdin.captured_bytes(), f"{secret}\n".encode("utf-8"))
            self.assertEqual(obs_proc.cmd[obs_proc.cmd.index("--scenario") + 1], "mirror-host")
            self.assertEqual(bot_proc.env, {"PATH": "/usr/bin"})
            self.assertEqual(obs_proc.env, {"PATH": "/usr/bin"})
            self.assertTrue(bot_proc.terminated)
            self.assertFalse(bot_proc.killed)

            peer_path = created_peer_ipc[0]
            self.assertFalse(peer_path.exists())
            self.assertFalse(Path(f"{peer_path}.lock").exists())
            self.assertFalse(peer_path.parent.exists())
            self.assertTrue(game_ipc.exists())

    def test_mirror_host_rejects_mismatched_game_and_bot_roles_and_cleans_up(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)

            # 1. Primary live game running mirror-host fails closed at preflight before spawning.
            spawn_count = [0]

            def fail_if_spawned(cmd, **kwargs):
                spawn_count[0] += 1
                raise AssertionError(f"unexpected spawn: {cmd}")

            with self.assertRaisesRegex(RuntimeError, "role 'secondary'"):
                bot_launcher.run_free_roam_trial(
                    scenario="mirror-host",
                    duration=30,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="KeyA",
                    platform="linux",
                    inspect_fn=lambda _c, _p: primary_snapshot(assigned_role="primary"),
                    popen_fn=fail_if_spawned,
                    sleep_fn=lambda _s: None,
                )
            self.assertEqual(spawn_count[0], 0)

            # 2. Secondary live game running follow-owner fails closed at preflight before spawning.
            with self.assertRaisesRegex(RuntimeError, "role 'primary'"):
                bot_launcher.run_free_roam_trial(
                    scenario="follow-owner",
                    duration=10,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="KeyB",
                    platform="linux",
                    inspect_fn=lambda _c, _p: primary_snapshot(assigned_role="secondary"),
                    popen_fn=fail_if_spawned,
                    sleep_fn=lambda _s: None,
                )
            self.assertEqual(spawn_count[0], 0)

            # 3. Secondary live game + mirror-host, but bot receives role 'secondary' instead of 'primary'.
            calls = [0]
            procs = []
            created_dirs = []

            def inspect_wrong_primary_bot(_c, path):
                if Path(path) == game_ipc:
                    calls[0] += 1
                    return primary_snapshot(
                        assigned_role="secondary",
                        local_player_id=1,
                        game_heartbeat=10 + calls[0],
                        client_heartbeat=20 + calls[0],
                    )
                return bot_snapshot(assigned_role="secondary", local_player_id=2)

            def popen_bot(cmd, **kwargs):
                peer_path = Path(cmd[cmd.index("--ipc") + 1])
                created_dirs.append(peer_path.parent)
                peer_path.write_bytes(b"bot")
                proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True)
                procs.append(proc)
                return proc

            with self.assertRaisesRegex(RuntimeError, "instead of 'primary'"):
                bot_launcher.run_free_roam_trial(
                    scenario="mirror-host",
                    duration=30,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="KeyC",
                    platform="linux",
                    inspect_fn=inspect_wrong_primary_bot,
                    popen_fn=popen_bot,
                    sleep_fn=lambda _s: None,
                )
            self.assertEqual(procs[-1].cmd[procs[-1].cmd.index("--role") + 1], "primary")
            self.assertTrue(procs[-1].terminated)
            self.assertFalse(created_dirs[-1].exists())

    def test_dry_run_skip_preflight_mirror_host_plans_primary_bot(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            secret = "DryRunMirrorKey77"
            ini = root / "larp-coop-launcher.ini"
            ini.write_text(
                f"mode=host_play\nport=27069\nsecret={secret}\nipc_path={game_ipc}\n",
                encoding="utf-8",
            )
            stdout = io.StringIO()
            stderr = io.StringIO()
            with mock.patch("sys.stdout", stdout), mock.patch("sys.stderr", stderr):
                rc = bot_launcher.main([
                    "--client", str(client),
                    "--observer", str(observer),
                    "--config", str(ini),
                    "--scenario", "mirror-host",
                    "--duration", "26",
                    "--dry-run",
                    "--skip-preflight",
                ])
            self.assertEqual(rc, 0, stderr.getvalue())
            out_text = stdout.getvalue()
            self.assertNotIn(secret, out_text)
            self.assertNotIn(secret, stderr.getvalue())
            plan = json.loads(out_text)
            self.assertEqual(plan["scenario"], "mirror-host")
            self.assertEqual(plan["game_role"], "secondary")
            self.assertEqual(plan["bot_role"], "primary")
            self.assertEqual(
                plan["bot_command_preview"][plan["bot_command_preview"].index("--role") + 1],
                "primary",
            )
            self.assertIn("--secret-stdin", plan["bot_command_preview"])
            self.assertNotIn("--secret", plan["bot_command_preview"])

    def test_movement_matrix_scenario_validates_duration_roles_and_orchestrates_cleanly(self):
        self.assertEqual(bot_launcher.validate_scenario("movement-matrix", 34), ("primary", "secondary"))
        with self.assertRaisesRegex(RuntimeError, "requires --duration >= 34s"):
            bot_launcher.validate_scenario("movement-matrix", 33)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            secret = "MatrixTrialSecret42"
            created_dirs = []
            procs = []
            inspect_calls = {"game": 0}

            def fake_inspect(_bin, path):
                if Path(path) == game_ipc:
                    inspect_calls["game"] += 1
                    return primary_snapshot(
                        game_heartbeat=100 + inspect_calls["game"],
                        client_heartbeat=200 + inspect_calls["game"],
                        feature_flags=0x0007,
                    )
                return bot_snapshot(assigned_role="secondary", local_player_id=2)

            def fake_popen(cmd, **kwargs):
                is_bot = "--secret-stdin" in cmd
                if is_bot:
                    peer_ipc = Path(cmd[cmd.index("--ipc") + 1])
                    created_dirs.append(peer_ipc.parent)
                    peer_ipc.write_bytes(b"bot-ipc")
                    proc = FakeProcess(cmd, env=kwargs.get("env"), has_stdin_pipe=True, returncode=None)
                else:
                    out = json.dumps({
                        "scenario": "movement-matrix",
                        "observed": ["exit", "motion", "pause", "resume", "ride", "stand-in", "turn"],
                        "movement": {"visual_verification_required": True},
                    })
                    proc = FakeProcess(cmd, env=kwargs.get("env"), returncode=0, stdout=out)
                procs.append(proc)
                return proc

            result = bot_launcher.run_free_roam_trial(
                scenario="movement-matrix",
                duration=36,
                client_bin=client,
                one_game_path=observer,
                game_ipc=game_ipc,
                server="127.0.0.1:27060",
                secret=secret,
                features=0x0007,
                require_combat_off=True,
                platform="linux",
                inspect_fn=fake_inspect,
                popen_fn=fake_popen,
                sleep_fn=lambda _s: None,
            )
            self.assertEqual(result["scenario"], "movement-matrix")
            self.assertEqual(result["game_role"], "primary")
            self.assertEqual(result["bot_role"], "secondary")
            self.assertEqual(result["feature_flags"], 0x0007)
            self.assertFalse(result["combat_enabled"])
            self.assertEqual(len(procs), 2)
            bot_proc, obs_proc = procs
            self.assertEqual(bot_proc.cmd[bot_proc.cmd.index("--role") + 1], "secondary")
            self.assertEqual(bot_proc.cmd[bot_proc.cmd.index("--features") + 1], "7")
            self.assertEqual(bot_proc.stdin.captured_bytes(), f"{secret}\n".encode("utf-8"))
            self.assertEqual(obs_proc.cmd[obs_proc.cmd.index("--scenario") + 1], "movement-matrix")
            self.assertTrue(bot_proc.terminated)
            self.assertFalse(created_dirs[0].exists())

    def test_features_mismatch_and_require_combat_off_fail_closed(self):
        # Direct helper checks.
        self.assertEqual(bot_launcher.resolve_effective_features(0x0007, 0x0007, require_combat_off=True), 0x0007)
        with self.assertRaisesRegex(RuntimeError, "does not match live game feature_flags"):
            bot_launcher.resolve_effective_features(0x0007, 0x7FFF)
        with self.assertRaisesRegex(RuntimeError, "combat feature bit is enabled"):
            bot_launcher.resolve_effective_features(None, 0x7FFF, require_combat_off=True)
        with self.assertRaisesRegex(RuntimeError, "--require-combat-off requires known"):
            bot_launcher.resolve_effective_features(None, None, require_combat_off=True)

        # End-to-end mocked trial fails closed before spawning any bot when --features conflicts or combat is ON.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            client, observer, game_ipc = self._make_env(root)
            calls = {"game": 0, "popen": 0}

            def fake_inspect(_bin, _path):
                calls["game"] += 1
                return primary_snapshot(
                    game_heartbeat=100 + calls["game"],
                    client_heartbeat=200 + calls["game"],
                    feature_flags=0x7FFF,
                )

            def fail_popen(*_args, **_kwargs):
                calls["popen"] += 1
                raise AssertionError("must not spawn child when feature check fails")

            with self.assertRaisesRegex(RuntimeError, "does not match live game feature_flags"):
                bot_launcher.run_free_roam_trial(
                    scenario="movement-matrix",
                    duration=36,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="FeatureCheckSecret99",
                    features=0x0007,
                    platform="linux",
                    inspect_fn=fake_inspect,
                    popen_fn=fail_popen,
                    sleep_fn=lambda _s: None,
                )
            with self.assertRaisesRegex(RuntimeError, "combat feature bit is enabled"):
                bot_launcher.run_free_roam_trial(
                    scenario="movement-matrix",
                    duration=36,
                    client_bin=client,
                    one_game_path=observer,
                    game_ipc=game_ipc,
                    server="127.0.0.1:27060",
                    secret="FeatureCheckSecret99",
                    require_combat_off=True,
                    platform="linux",
                    inspect_fn=fake_inspect,
                    popen_fn=fail_popen,
                    sleep_fn=lambda _s: None,
                )
            self.assertEqual(calls["popen"], 0)


if __name__ == "__main__":
    unittest.main()
