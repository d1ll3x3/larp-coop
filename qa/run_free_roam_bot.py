#!/usr/bin/env python3
"""Attach a temporary QA bot to an already running local private free-roam session.

Linux helper wrapping `dist/linux/coop-client` and `qa/one_game.py` for single-game
free-roam trials in either role topology:
- Primary live game + temporary secondary bot (`standin-combat`, `follow-owner`, `movement-matrix`).
- Secondary live game + temporary primary bot (`mirror-host`).

Safety guarantees:
- Never launches a game, never swaps a live game's role, never modifies saves,
  never installs files, and never starts story missions.
- Refuses non-loopback server targets, mismatched live-game or bot roles, missions,
  cutscenes, unattached clients, and stale IPCs.
- Creates a unique owner-only temporary directory for the bot IPC, lockfile, and stdio logs.
- Tracks and cleans up only its own child processes and temporary IPC artifacts on exit or signal.
- Never accepts plaintext secrets via CLI flags, pipes the secret to `coop-client --secret-stdin`,
  strips secret environment variables from child processes, and redacts secrets from all output.
"""
import argparse
from dataclasses import dataclass
import getpass
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_CLIENT_BIN = REPO_ROOT / "dist" / "linux" / "coop-client"
DEFAULT_ONE_GAME = Path(__file__).resolve().parent / "one_game.py"
CONFIG_FILE_NAME = "larp-coop-launcher.ini"
IPC_FILE_NAME = "larp-coop-v2.ipc"
DEFAULT_PORT = 27060
DEFAULT_DURATION_S = 36
DEFAULT_CONNECT_TIMEOUT_S = 12.0
DEFAULT_PREFLIGHT_INTERVAL_S = 0.35
DEFAULT_STOP_GRACE_S = 5.0
DEFAULT_BOT_NAME = "QABot"
FEATURE_COMBAT = 1 << 8
SECRET_ENV_NAMES = frozenset({"COOP_QA_SECRET", "COOP_SECRET", "LARP_COOP_SECRET"})

SCENARIO_SPECS = {
    "standin-combat": {
        "min_duration": 31,
        "game_role": "primary",
        "bot_role": "secondary",
    },
    "follow-owner": {
        "min_duration": 5,
        "game_role": "primary",
        "bot_role": "secondary",
    },
    "movement-matrix": {
        "min_duration": 34,
        "game_role": "primary",
        "bot_role": "secondary",
    },
    "mirror-host": {
        "min_duration": 26,
        "game_role": "secondary",
        "bot_role": "primary",
    },
}
SCENARIOS = {name: spec["min_duration"] for name, spec in SCENARIO_SPECS.items()}
PRIMARY_GAME_SCENARIOS = {
    name: spec["min_duration"]
    for name, spec in SCENARIO_SPECS.items()
    if spec["game_role"] == "primary"
}
VALID_ROLES = ("primary", "secondary")

_GAME_FOLDER_MARKERS = (
    "larp.exe",
    "bin/larp.exe",
    "amd/bin/larp.exe",
    "vodka.exe",
    "vodka-launcher.exe",
    "vodka/vodka.exe",
    "vodka/vodka-launcher.exe",
    "play.sh",
    "series-x.cmd",
    "series-s.cmd",
)
_DEV_RELEASE_REL = Path("src") / "target" / "x86_64-pc-windows-msvc" / "release"
_CLIENT_LOG_RE = re.compile(
    r"starting\s+\S+\s+->\s+server\s+(\S+)\s+\(ipc\s+(.+?),\s+name="
)
_SERVER_LOG_RE = re.compile(r"listening\s+on\s+(\S+)")
_SECRET_FLAG_RE = re.compile(r"(--secret(?:=|\s+))(\S+)")
_SECRET_INI_RE = re.compile(r"(\bsecret\s*=\s*)(\S+)", re.IGNORECASE)


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def redact_secrets(text, secret=None):
    """Scrub any occurrence of the session secret or secret flags from diagnostic text."""
    if not text:
        return ""
    out = str(text)
    if secret:
        out = out.replace(secret, "[REDACTED]")
    out = _SECRET_FLAG_RE.sub(r"\1[REDACTED]", out)
    out = _SECRET_INI_RE.sub(r"\1[REDACTED]", out)
    return out


def format_safe_command(argv, secret=None):
    """Return a display-safe copy of an argv sequence with secret values masked."""
    safe = []
    mask_next = False
    for arg in argv:
        text = str(arg)
        if mask_next:
            safe.append("[REDACTED]")
            mask_next = False
        elif text == "--secret":
            safe.append(text)
            mask_next = True
        elif text.startswith("--secret="):
            safe.append("--secret=[REDACTED]")
        else:
            safe.append(redact_secrets(text, secret))
    return safe


def validate_secret(secret):
    """Ensure the session secret is non-empty, single-line, and free of NUL bytes."""
    text = str(secret).strip()
    require(bool(text), "session secret must not be empty")
    require("\0" not in text, "session secret must not contain NUL bytes")
    require("\r" not in text and "\n" not in text, "session secret must be single-line")
    return text


def build_child_env(base_env=None, secret=None):
    """Return a child process environment stripped of secret variables and values."""
    source = os.environ if base_env is None else base_env
    secret_clean = (secret or "").strip()
    cleaned = {}
    for key, val in source.items():
        key_upper = str(key).upper()
        if key_upper in SECRET_ENV_NAMES or "SECRET" in key_upper:
            continue
        if secret_clean and len(secret_clean) >= 4 and str(val).strip() == secret_clean:
            continue
        cleaned[key] = val
    return cleaned


@dataclass(frozen=True)
class LauncherSettings:
    """Subset of `larp-coop-launcher.ini` needed for local QA detection."""

    config_path: Path | None = None
    mode: str = "host_play"
    port: int = DEFAULT_PORT
    server_address: str = ""
    ipc_path: str = ""
    larp_folder: str = ""
    _secret: str = ""

    @property
    def has_secret(self):
        return bool(self._secret.strip())

    def secret_value(self):
        return self._secret.strip()

    def __repr__(self):
        return (
            "LauncherSettings("
            f"config_path={self.config_path!r}, mode={self.mode!r}, "
            f"port={self.port!r}, server_address={self.server_address!r}, "
            f"ipc_path={self.ipc_path!r}, larp_folder={self.larp_folder!r}, "
            f"has_secret={self.has_secret!r})"
        )


def _normalize_mode(value):
    low = value.strip().lower()
    if low in ("host_play", "host"):
        return "host_play"
    if low in ("connect", "join"):
        return "connect"
    if low in ("server", "dedicated", "dedicated_server"):
        return "server"
    return None


def parse_launcher_ini(text, config_path=None):
    """Parse `larp-coop-launcher.ini` matching `coop-launcher`'s own INI rules."""
    mode = "host_play"
    port = DEFAULT_PORT
    server_address = ""
    ipc_path = ""
    larp_folder = ""
    secret = ""

    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or line.startswith(";"):
            continue
        if "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if key == "mode":
            parsed = _normalize_mode(val)
            if parsed is not None:
                mode = parsed
        elif key == "port":
            try:
                parsed_port = int(val)
            except ValueError:
                parsed_port = 0
            if 1 <= parsed_port <= 65535:
                port = parsed_port
        elif key in ("server_address", "host_address"):
            server_address = val
        elif key == "ipc_path":
            ipc_path = val
        elif key == "larp_folder":
            larp_folder = val
        elif key == "secret":
            secret = val

    return LauncherSettings(
        config_path=config_path,
        mode=mode,
        port=port,
        server_address=server_address,
        ipc_path=ipc_path,
        larp_folder=larp_folder,
        _secret=secret,
    )


def find_launcher_config(client_bin, explicit_config=None, env=None):
    """Locate `larp-coop-launcher.ini` following `coop-launcher`'s Linux search order."""
    if explicit_config is not None:
        cfg_path = Path(explicit_config)
        require(cfg_path.is_file(), f"launcher config not found: {cfg_path}")
        return cfg_path

    env_map = os.environ if env is None else env
    candidates = [Path(client_bin).parent / CONFIG_FILE_NAME]
    xdg = (env_map.get("XDG_CONFIG_HOME") or "").strip()
    if xdg:
        candidates.append(Path(xdg) / "larp-coop" / CONFIG_FILE_NAME)
    home = (env_map.get("HOME") or "").strip()
    if home:
        candidates.append(Path(home) / ".config" / "larp-coop" / CONFIG_FILE_NAME)
    candidates.append(Path("/tmp") / "larp-coop" / CONFIG_FILE_NAME)

    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def load_launcher_settings(client_bin, explicit_config=None, env=None):
    cfg_path = find_launcher_config(client_bin, explicit_config=explicit_config, env=env)
    if cfg_path is None:
        return LauncherSettings()
    return parse_launcher_ini(cfg_path.read_text(encoding="utf-8", errors="replace"), config_path=cfg_path)


def looks_like_game_folder(folder):
    folder = Path(folder)
    if not folder.is_dir():
        return False
    if any((folder / marker).is_file() for marker in _GAME_FOLDER_MARKERS):
        return True
    return (folder / _DEV_RELEASE_REL / "larp.exe").is_file()


def resolve_mods_dir(game_folder, env=None):
    """Mirror `coop-launcher`'s `resolve_mods_dir` logic for locating co-located IPC."""
    folder = Path(game_folder)
    env_map = os.environ if env is None else env
    build = (env_map.get("LARP_BUILD") or "").strip().lower()
    amd_selected = build == "amd"
    vodka_selected = build == "vodka"

    vodka_sub = folder / "vodka"
    if vodka_selected and vodka_sub.is_dir():
        return vodka_sub / "mods"
    if (folder / "vodka.exe").is_file() or (folder / "vodka-launcher.exe").is_file():
        return folder / "mods"
    dev_dir = folder / _DEV_RELEASE_REL
    if not amd_selected and not vodka_selected and (dev_dir / "larp.exe").is_file():
        return dev_dir / "mods"
    amd_bin = folder / "amd" / "bin"
    if amd_bin.is_dir():
        return amd_bin / "mods"
    bin_dir = folder / "bin"
    if bin_dir.is_dir() and ((bin_dir / "larp.exe").is_file() or (bin_dir / "mods").is_dir()):
        return bin_dir / "mods"
    if vodka_sub.is_dir() and (
        (vodka_sub / "vodka.exe").is_file() or (vodka_sub / "vodka-launcher.exe").is_file()
    ):
        return vodka_sub / "mods"
    return folder / "mods"


def _read_tail_text(path, max_bytes=65536):
    p = Path(path)
    if not p.is_file():
        return ""
    with p.open("rb") as fh:
        fh.seek(0, os.SEEK_END)
        size = fh.tell()
        fh.seek(max(0, size - max_bytes))
        return fh.read().decode("utf-8", errors="replace")


def parse_client_log_hints(log_path):
    """Extract the most recent `(server_addr, ipc_path)` logged by `coop-client`."""
    text = _read_tail_text(log_path)
    if not text:
        return None, None
    last_server = None
    last_ipc = None
    for line in text.splitlines():
        match = _CLIENT_LOG_RE.search(line)
        if match:
            last_server = match.group(1).strip()
            last_ipc = Path(match.group(2).strip())
    return last_server, last_ipc


def parse_server_log_port(log_path):
    """Extract the most recent listening port logged by `coop-server`."""
    text = _read_tail_text(log_path)
    if not text:
        return None
    last_port = None
    for line in text.splitlines():
        match = _SERVER_LOG_RE.search(line)
        if not match:
            continue
        addr = match.group(1).strip()
        try:
            _, port = parse_host_port(addr, default_port=None)
        except RuntimeError:
            continue
        last_port = port
    return last_port


def parse_host_port(addr, default_port=DEFAULT_PORT):
    """Parse `host:port`, `[ipv6]:port`, or bare host (when `default_port` is given)."""
    text = str(addr).strip()
    require(bool(text), "server address must not be empty")
    if text.startswith("["):
        if "]:" in text:
            host_part, port_part = text[1:].split("]:", 1)
        elif text.endswith("]") and default_port is not None:
            host_part, port_part = text[1:-1], str(default_port)
        else:
            raise RuntimeError(f"invalid bracketed server address: {text}")
    elif ":" in text:
        require(text.count(":") == 1, f"use [ipv6]:port syntax for IPv6 addresses: {text}")
        host_part, port_part = text.rsplit(":", 1)
    else:
        require(default_port is not None, f"missing port in server address: {text}")
        host_part, port_part = text, str(default_port)

    host = host_part.strip()
    require(bool(host), f"missing host in server address: {text}")
    try:
        port = int(port_part.strip())
    except ValueError as err:
        raise RuntimeError(f"invalid port in server address '{text}'") from err
    require(1 <= port <= 65535, f"server port out of range (1..65535): {port}")
    return host, port


def validate_local_server(addr, default_port=DEFAULT_PORT):
    """Normalize and require a local loopback server target (`127.0.0.1`, `localhost`, `::1`)."""
    host, port = parse_host_port(addr, default_port=default_port)
    is_loopback = host.lower() == "localhost"
    if not is_loopback:
        try:
            is_loopback = ipaddress.ip_address(host).is_loopback
        except ValueError:
            is_loopback = False
    require(
        is_loopback,
        f"refusing non-local server '{host}:{port}': this launcher only attaches to local loopback sessions",
    )
    formatted = f"[{host}]:{port}" if ":" in host else f"{host}:{port}"
    return formatted, port


def resolve_local_server(
    cli_server,
    cli_port,
    settings,
    *,
    client_log=None,
    server_log=None,
):
    """Resolve the local loopback server target and report how it was detected."""
    if cli_port is not None:
        require(1 <= int(cli_port) <= 65535, f"--port out of range (1..65535): {cli_port}")
    if cli_server is not None:
        default_port = int(cli_port) if cli_port is not None else settings.port
        formatted, _ = validate_local_server(cli_server, default_port=default_port)
        return formatted, "cli:server"
    if cli_port is not None:
        return f"127.0.0.1:{int(cli_port)}", "cli:port"

    if settings.config_path is not None:
        if settings.mode in ("host_play", "server"):
            return f"127.0.0.1:{settings.port}", f"launcher-ini:{settings.mode}"
        if settings.mode == "connect" and settings.server_address.strip():
            formatted, _ = validate_local_server(settings.server_address, default_port=settings.port)
            return formatted, "launcher-ini:connect"

    if client_log is not None:
        log_server, _ = parse_client_log_hints(client_log)
        if log_server:
            formatted, _ = validate_local_server(log_server, default_port=DEFAULT_PORT)
            return formatted, "client-log"

    if server_log is not None:
        log_port = parse_server_log_port(server_log)
        if log_port is not None:
            return f"127.0.0.1:{log_port}", "server-log"

    return f"127.0.0.1:{DEFAULT_PORT}", "default"


def resolve_game_ipc(cli_game_ipc, settings, *, env=None, client_log=None, temp_dir=None):
    """Resolve the primary game's IPC file path using `coop-launcher` and `coop-ipc` rules."""
    if cli_game_ipc is not None:
        return Path(cli_game_ipc), "cli"

    if settings.ipc_path.strip():
        return Path(settings.ipc_path.strip()), "launcher-ini:ipc_path"

    env_map = os.environ if env is None else env
    for key in ("COOP_IPC_PATH", "LARP_COOP_IPC"):
        val = (env_map.get(key) or "").strip()
        if val:
            return Path(val), f"env:{key}"

    game_dir = settings.larp_folder.strip() or (env_map.get("LARP_COOP_LARP_DIR") or "").strip()
    if game_dir and looks_like_game_folder(game_dir):
        source = "launcher-ini:larp_folder" if settings.larp_folder.strip() else "env:LARP_COOP_LARP_DIR"
        return resolve_mods_dir(game_dir, env=env_map) / IPC_FILE_NAME, source

    if client_log is not None:
        _, log_ipc = parse_client_log_hints(client_log)
        if log_ipc is not None and log_ipc.is_file():
            return log_ipc, "client-log"

    base_tmp = Path(tempfile.gettempdir()) if temp_dir is None else Path(temp_dir)
    return base_tmp / IPC_FILE_NAME, "default-temp"


def resolve_secret(
    secret_file,
    settings,
    *,
    env=None,
    prompt_secret=False,
    prompt_fn=None,
    stdin_isatty=None,
    warn_fn=None,
):
    """Resolve the session secret without taking plaintext secrets on argv."""
    if secret_file is not None:
        sf = Path(secret_file)
        require(sf.is_file(), f"secret file not found: {sf}")
        try:
            mode = stat.S_IMODE(sf.stat().st_mode)
            if mode & 0o077 and warn_fn is not None:
                warn_fn(f"warning: secret file {sf} is accessible by group/others (recommend chmod 600)")
        except OSError:
            pass
        for line in sf.read_text(encoding="utf-8").splitlines():
            stripped = line.strip()
            if stripped:
                return validate_secret(stripped), "secret-file"
        raise RuntimeError(f"secret file is empty: {sf}")

    env_map = os.environ if env is None else env
    env_secret = (env_map.get("COOP_QA_SECRET") or "").strip()
    if env_secret:
        return validate_secret(env_secret), "env:COOP_QA_SECRET"

    if settings.has_secret:
        return validate_secret(settings.secret_value()), "launcher-ini"

    is_tty = sys.stdin.isatty() if stdin_isatty is None else bool(stdin_isatty)
    if prompt_secret or is_tty:
        ask = getpass.getpass if prompt_fn is None else prompt_fn
        entered = validate_secret(ask("Session secret (hidden): "))
        return entered, "prompt"

    raise RuntimeError(
        "no session secret available; provide --secret-file <path>, set COOP_QA_SECRET, "
        "configure secret in larp-coop-launcher.ini, or run with --prompt-secret on a TTY"
    )


def scenario_roles(scenario):
    """Return `(expected_game_role, expected_bot_role)` for a supported free-roam scenario."""
    require(
        scenario in SCENARIO_SPECS,
        f"unsupported scenario '{scenario}' (expected one of: {', '.join(sorted(SCENARIO_SPECS))})",
    )
    spec = SCENARIO_SPECS[scenario]
    return spec["game_role"], spec["bot_role"]


def validate_scenario(scenario, duration):
    """Validate scenario name and minimum duration; return `(game_role, bot_role)`."""
    game_role, bot_role = scenario_roles(scenario)
    minimum = SCENARIO_SPECS[scenario]["min_duration"]
    require(
        isinstance(duration, int) and not isinstance(duration, bool) and duration >= minimum,
        f"scenario '{scenario}' requires --duration >= {minimum}s (got {duration})",
    )
    return game_role, bot_role


def validate_bot_name(name):
    cleaned = str(name).strip()
    require(bool(cleaned), "--name must not be empty")
    require(len(cleaned) <= 32, "--name must be at most 32 characters")
    require(
        all(ord(ch) >= 32 and ch not in ("\r", "\n", "\0") for ch in cleaned),
        "--name must not contain control characters",
    )
    return cleaned


def validate_binaries(client_bin, one_game_path):
    client = Path(client_bin)
    observer = Path(one_game_path)
    require(client.is_file(), f"coop-client binary not found: {client}")
    require(os.access(client, os.X_OK), f"coop-client is not executable: {client}")
    require(observer.is_file(), f"observer script not found: {observer}")
    return client, observer


def inspect_ipc(client_bin, ipc_path, *, timeout=3.0, env=None):
    """Run `coop-client inspect --ipc <path> --once --json` with a sanitized environment."""
    out = subprocess.check_output(
        [str(client_bin), "inspect", "--ipc", str(ipc_path), "--once", "--json"],
        timeout=timeout,
        stderr=subprocess.STDOUT,
        env=build_child_env(env),
    )
    return json.loads(out.decode("utf-8"))


def _validate_game_snapshot(snap, *, expected_role="primary", allow_existing_remotes=False):
    require(expected_role in VALID_ROLES, f"unsupported live game role: {expected_role!r}")
    require(bool(snap.get("server_connected")), f"{expected_role} game client is not connected to server")
    actual_role = snap.get("assigned_role")
    if actual_role != expected_role:
        if expected_role == "secondary":
            raise RuntimeError(
                f"live game must have role 'secondary' (found {actual_role!r}); "
                "start the local game client with --role secondary (or role=secondary in "
                "larp-coop-launcher.ini) so the server assigns 'secondary' without swapping roles"
            )
        raise RuntimeError(
            f"live game must have role 'primary' (found {actual_role!r}); "
            "use --scenario mirror-host for a secondary game, or start the live game as primary"
        )
    require(
        snap.get("attach_state") == "Attached",
        f"{expected_role} game is not attached (attach_state={snap.get('attach_state')!r})",
    )
    local = snap.get("local")
    require(bool(local and local.get("valid")), f"{expected_role} game local player state is not valid")
    require(not local.get("in_mission"), "refusing to attach during an active mission (return to free roam)")
    require(not local.get("in_cutscene"), "refusing to attach during a cutscene (return to free roam)")
    story = snap.get("story")
    if isinstance(story, dict) and story.get("valid"):
        phase = story.get("phase")
        require(
            phase in (None, "Idle"),
            f"refusing to attach while authoritative story phase is {phase!r} (confirm or return to free roam)",
        )
    player_id = int(snap.get("local_player_id") or 0)
    require(player_id > 0, f"{expected_role} game has no assigned server player ID")
    remotes = snap.get("remotes") or []
    remote_count = int(snap.get("remote_count") or 0)
    if not allow_existing_remotes:
        require(
            len(remotes) == 0 and remote_count == 0,
            f"live session already has {max(len(remotes), remote_count)} connected remote peer(s); "
            "use a private 1-player free-roam session (or pass --allow-existing-remotes)",
        )


def preflight_live_game(
    client_bin,
    game_ipc,
    *,
    expected_role="primary",
    inspect_fn=inspect_ipc,
    sleep_fn=time.sleep,
    allow_existing_remotes=False,
    probe_interval_s=DEFAULT_PREFLIGHT_INTERVAL_S,
):
    """Verify the live game IPC exists, holds `expected_role`, ticks in free roam, and is safe to test."""
    require(expected_role in VALID_ROLES, f"unsupported live game role: {expected_role!r}")
    ipc = Path(game_ipc)
    require(ipc.is_file(), f"{expected_role} game IPC file not found: {ipc}")

    first = inspect_fn(client_bin, ipc)
    _validate_game_snapshot(
        first,
        expected_role=expected_role,
        allow_existing_remotes=allow_existing_remotes,
    )

    sleep_fn(probe_interval_s)

    second = inspect_fn(client_bin, ipc)
    _validate_game_snapshot(
        second,
        expected_role=expected_role,
        allow_existing_remotes=allow_existing_remotes,
    )
    require(
        second.get("game_heartbeat") != first.get("game_heartbeat"),
        f"{expected_role} game heartbeat is frozen (IPC appears stale or game is not ticking)",
    )
    require(
        second.get("client_heartbeat") != first.get("client_heartbeat"),
        f"{expected_role} client heartbeat is frozen (coop-client does not appear to be ticking)",
    )
    return second


def preflight_primary_game(
    client_bin,
    game_ipc,
    *,
    expected_role="primary",
    inspect_fn=inspect_ipc,
    sleep_fn=time.sleep,
    allow_existing_remotes=False,
    probe_interval_s=DEFAULT_PREFLIGHT_INTERVAL_S,
):
    """Backward-compatible wrapper around `preflight_live_game` (defaulting to role `primary`)."""
    return preflight_live_game(
        client_bin,
        game_ipc,
        expected_role=expected_role,
        inspect_fn=inspect_fn,
        sleep_fn=sleep_fn,
        allow_existing_remotes=allow_existing_remotes,
        probe_interval_s=probe_interval_s,
    )


def create_temp_bot_workspace(game_ipc):
    """Create a unique owner-only temporary directory and bot IPC path distinct from `game_ipc`."""
    temp_dir = Path(tempfile.mkdtemp(prefix="coop-qa-bot-"))
    os.chmod(temp_dir, 0o700)
    token = secrets.token_hex(6)
    peer_ipc = temp_dir / f"bot-{os.getpid()}-{token}.ipc"
    bot_log = temp_dir / "bot-client.log"
    stdio_log = temp_dir / "bot-stdio.log"
    require(not peer_ipc.exists(), f"temporary bot IPC unexpectedly already exists: {peer_ipc}")
    if Path(game_ipc).exists():
        require(
            peer_ipc.resolve() != Path(game_ipc).resolve(),
            "temporary bot IPC must be distinct from the live game IPC",
        )
    return temp_dir, peer_ipc, bot_log, stdio_log


def build_bot_client_command(
    client_bin,
    *,
    server,
    bot_name,
    peer_ipc,
    bot_role="secondary",
    bot_log=None,
    features=None,
    interp_delay_ms=None,
):
    """Build the bot `coop-client` argv using `--secret-stdin` (never passing secrets in argv)."""
    require(bot_role in VALID_ROLES, f"unsupported bot role: {bot_role!r}")
    cmd = [
        str(client_bin),
        "--server",
        server,
        "--secret-stdin",
        "--name",
        bot_name,
        "--role",
        bot_role,
        "--ipc",
        str(peer_ipc),
    ]
    if bot_log is not None:
        cmd.extend(["--log", str(bot_log)])
    if features is not None:
        cmd.extend(["--features", str(int(features))])
    if interp_delay_ms is not None:
        cmd.extend(["--interp-delay-ms", str(float(interp_delay_ms))])
    return cmd


def deliver_secret_stdin(proc, secret):
    """Write a single-line secret to the child stdin pipe and close it immediately."""
    pipe = getattr(proc, "stdin", None)
    require(pipe is not None, "bot coop-client was not spawned with a writable stdin pipe")
    payload = (validate_secret(secret) + "\n").encode("utf-8")
    try:
        pipe.write(payload)
        pipe.flush()
    except BrokenPipeError:
        pass
    finally:
        try:
            pipe.close()
        except OSError:
            pass


def build_observer_command(
    one_game_path,
    *,
    game_ipc,
    peer_ipc,
    scenario,
    duration,
    client_bin,
    python_exe=None,
):
    exe = sys.executable if python_exe is None else str(python_exe)
    return [
        exe,
        "-I",
        str(one_game_path),
        "--game",
        str(game_ipc),
        "--peer",
        str(peer_ipc),
        "--scenario",
        scenario,
        "--duration",
        str(int(duration)),
        "--client",
        str(client_bin),
    ]


def stop_process(proc, *, grace_s=DEFAULT_STOP_GRACE_S):
    """Terminate only the given child process gracefully (`SIGTERM`), then `SIGKILL` if stuck."""
    if proc is None:
        return
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
    except OSError:
        return
    try:
        proc.wait(timeout=grace_s)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        proc.kill()
    except OSError:
        return
    try:
        proc.wait(timeout=grace_s)
    except subprocess.TimeoutExpired:
        pass


def wait_for_bot_ready(
    bot_proc,
    client_bin,
    peer_ipc,
    game_player_id,
    *,
    expected_role="secondary",
    timeout_s=DEFAULT_CONNECT_TIMEOUT_S,
    poll_interval_s=0.25,
    inspect_fn=inspect_ipc,
    monotonic_fn=time.monotonic,
    sleep_fn=time.sleep,
    stdio_log=None,
    secret=None,
):
    """Wait until the temporary bot `coop-client` connects and receives `expected_role`."""
    require(expected_role in VALID_ROLES, f"unsupported expected bot role: {expected_role!r}")
    deadline = monotonic_fn() + float(timeout_s)
    last_err = None

    while True:
        rc = bot_proc.poll()
        if rc is not None:
            tail = _read_tail_text(stdio_log, max_bytes=4096) if stdio_log is not None else ""
            tail = redact_secrets(tail.strip(), secret)
            hint = ""
            if "--secret-stdin" in tail and ("unexpected argument" in tail or "unrecognized" in tail):
                hint = " (rebuild dist/linux/coop-client with --secret-stdin support)"
            detail = f": {tail}" if tail else ""
            raise RuntimeError(f"{expected_role} coop-client exited early with code {rc}{detail}{hint}")

        if Path(peer_ipc).is_file():
            try:
                peer = inspect_fn(client_bin, peer_ipc)
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as err:
                last_err = redact_secrets(str(err), secret)
            else:
                if peer.get("server_connected") and int(peer.get("local_player_id") or 0) > 0:
                    require(
                        peer.get("attach_state") in ("None", "Stopped"),
                        f"temporary bot IPC unexpectedly occupied (attach_state={peer.get('attach_state')!r})",
                    )
                    require(
                        int(peer["local_player_id"]) != int(game_player_id),
                        f"{expected_role} bot received duplicate player ID {peer['local_player_id']}",
                    )
                    require(
                        peer.get("assigned_role") == expected_role,
                        f"{expected_role} bot was assigned role {peer.get('assigned_role')!r} "
                        f"instead of {expected_role!r}",
                    )
                    return peer

        if monotonic_fn() >= deadline:
            extra = f" (last inspect error: {last_err})" if last_err else ""
            raise RuntimeError(
                f"timed out after {timeout_s:.1f}s waiting for {expected_role} bot to connect "
                f"and receive role {expected_role!r}{extra}"
            )
        sleep_fn(poll_interval_s)


def _open_private_log(path):
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    return os.fdopen(fd, "wb")


def resolve_effective_features(requested_features, live_features, *, require_combat_off=False):
    """Validate `--features` against the live game and enforce optional combat-OFF checks."""
    if requested_features is not None and live_features is not None:
        require(
            int(requested_features) == int(live_features),
            f"requested --features ({int(requested_features):#x}) does not match live game "
            f"feature_flags ({int(live_features):#x}); restart the live game session with matching feature flags",
        )
    effective = requested_features if requested_features is not None else live_features
    if require_combat_off:
        require(
            effective is not None,
            "--require-combat-off requires known live game feature_flags (or explicit --features during --skip-preflight)",
        )
        require(
            (int(effective) & FEATURE_COMBAT) == 0,
            f"combat feature bit is enabled in session feature_flags ({int(effective):#x}); "
            "restart the live session with combat disabled",
        )
    return effective


def run_free_roam_trial(
    *,
    scenario,
    duration,
    client_bin,
    one_game_path,
    game_ipc,
    server,
    secret,
    bot_name=DEFAULT_BOT_NAME,
    features=None,
    require_combat_off=False,
    interp_delay_ms=None,
    connect_timeout_s=DEFAULT_CONNECT_TIMEOUT_S,
    allow_existing_remotes=False,
    preflight_interval_s=DEFAULT_PREFLIGHT_INTERVAL_S,
    stop_grace_s=DEFAULT_STOP_GRACE_S,
    platform=None,
    base_env=None,
    inspect_fn=inspect_ipc,
    popen_fn=subprocess.Popen,
    monotonic_fn=time.monotonic,
    sleep_fn=time.sleep,
    python_exe=None,
):
    """Execute the full validated free-roam trial and guarantee child & temp IPC cleanup."""
    active_platform = sys.platform if platform is None else platform
    require(active_platform.startswith("linux"), f"this launcher supports Linux only (platform={active_platform})")
    expected_game_role, expected_bot_role = validate_scenario(scenario, duration)
    bot_name = validate_bot_name(bot_name)
    client, observer = validate_binaries(client_bin, one_game_path)
    server, _ = validate_local_server(server)
    secret = validate_secret(secret)

    live_game = preflight_live_game(
        client,
        game_ipc,
        expected_role=expected_game_role,
        inspect_fn=inspect_fn,
        sleep_fn=sleep_fn,
        allow_existing_remotes=allow_existing_remotes,
        probe_interval_s=preflight_interval_s,
    )
    effective_features = resolve_effective_features(
        features,
        live_game.get("feature_flags"),
        require_combat_off=require_combat_off,
    )
    child_env = build_child_env(base_env, secret=secret)

    temp_dir, peer_ipc, bot_log, stdio_log = create_temp_bot_workspace(game_ipc)
    bot_proc = None
    observer_proc = None
    stdio_fh = None
    prev_sigterm = None

    def _on_sigterm(_signum, _frame):
        raise KeyboardInterrupt("terminated by SIGTERM")

    try:
        if signal.getsignal(signal.SIGTERM) is not None:
            try:
                prev_sigterm = signal.signal(signal.SIGTERM, _on_sigterm)
            except ValueError:
                prev_sigterm = None

        stdio_fh = _open_private_log(stdio_log)
        bot_cmd = build_bot_client_command(
            client,
            server=server,
            bot_name=bot_name,
            peer_ipc=peer_ipc,
            bot_role=expected_bot_role,
            bot_log=bot_log,
            features=effective_features,
            interp_delay_ms=interp_delay_ms,
        )
        bot_proc = popen_fn(
            bot_cmd,
            stdin=subprocess.PIPE,
            stdout=stdio_fh,
            stderr=subprocess.STDOUT,
            env=child_env,
        )
        deliver_secret_stdin(bot_proc, secret)

        peer = wait_for_bot_ready(
            bot_proc,
            client,
            peer_ipc,
            live_game["local_player_id"],
            expected_role=expected_bot_role,
            timeout_s=connect_timeout_s,
            inspect_fn=inspect_fn,
            monotonic_fn=monotonic_fn,
            sleep_fn=sleep_fn,
            stdio_log=stdio_log,
            secret=secret,
        )

        observer_cmd = build_observer_command(
            observer,
            game_ipc=game_ipc,
            peer_ipc=peer_ipc,
            scenario=scenario,
            duration=duration,
            client_bin=client,
            python_exe=python_exe,
        )
        observer_proc = popen_fn(
            observer_cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=child_env,
        )

        try:
            stdout, stderr = observer_proc.communicate(timeout=float(duration) + 25.0)
        except subprocess.TimeoutExpired as err:
            stop_process(observer_proc, grace_s=stop_grace_s)
            raise RuntimeError(
                f"qa/one_game.py exceeded timeout ({duration + 25}s) and was terminated"
            ) from err

        safe_stdout = redact_secrets(stdout or "", secret).strip()
        safe_stderr = redact_secrets(stderr or "", secret).strip()
        if observer_proc.returncode != 0:
            detail = safe_stderr or safe_stdout or f"exit code {observer_proc.returncode}"
            raise RuntimeError(f"qa/one_game.py failed (rc={observer_proc.returncode}): {detail}")

        try:
            observer_result = json.loads(safe_stdout)
        except ValueError as err:
            raise RuntimeError(f"qa/one_game.py returned invalid JSON output: {safe_stdout[:200]}") from err

        primary_id = (
            live_game["local_player_id"]
            if live_game["assigned_role"] == "primary"
            else peer["local_player_id"]
        )
        return {
            "scenario": scenario,
            "duration": duration,
            "server": server,
            "game_ipc": str(game_ipc),
            "game_player_id": live_game["local_player_id"],
            "game_role": live_game["assigned_role"],
            "primary_player_id": primary_id,
            "bot_player_id": peer["local_player_id"],
            "bot_role": peer["assigned_role"],
            "feature_flags": effective_features,
            "combat_enabled": None if effective_features is None else bool(int(effective_features) & FEATURE_COMBAT),
            "observer": observer_result,
        }
    finally:
        if prev_sigterm is not None:
            try:
                signal.signal(signal.SIGTERM, prev_sigterm)
            except ValueError:
                pass
        stop_process(observer_proc, grace_s=stop_grace_s)
        stop_process(bot_proc, grace_s=stop_grace_s)
        if stdio_fh is not None:
            try:
                stdio_fh.close()
            except OSError:
                pass
        shutil.rmtree(temp_dir, ignore_errors=True)


def build_parser():
    parser = argparse.ArgumentParser(
        allow_abbrev=False,
        description=(
            "Attach a temporary QA bot to a live local private free-roam session "
            "(primary game + secondary bot, or secondary game + primary bot; Linux only)."
        ),
    )
    parser.add_argument(
        "--scenario",
        default="standin-combat",
        help=(
            "Free-roam scenario: standin-combat (primary game + secondary bot, default), "
            "follow-owner (primary game + secondary bot), movement-matrix (primary game + "
            "secondary bot on-foot visual matrix), or mirror-host (secondary game + primary bot)."
        ),
    )
    parser.add_argument(
        "--duration",
        type=int,
        default=DEFAULT_DURATION_S,
        help=(
            "Scenario duration in seconds (default: 36; >=31 for standin-combat, "
            ">=34 for movement-matrix, >=26 for mirror-host, >=5 for follow-owner)."
        ),
    )
    parser.add_argument(
        "--game-ipc",
        type=Path,
        default=None,
        help="Live game IPC path (auto-detected from launcher config/env/default when omitted).",
    )
    parser.add_argument(
        "--config",
        type=Path,
        default=None,
        help="Explicit larp-coop-launcher.ini path (auto-detected beside coop-client or user config).",
    )
    parser.add_argument(
        "--server",
        type=str,
        default=None,
        help="Local loopback server host:port (e.g. 127.0.0.1:27060). Non-loopback targets are rejected.",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=None,
        help="Local loopback server UDP port (shortcut for 127.0.0.1:<port>).",
    )
    parser.add_argument(
        "--secret-file",
        type=Path,
        default=None,
        help="Read the shared session secret from a local file (first non-empty line). Never passed via CLI.",
    )
    parser.add_argument(
        "--prompt-secret",
        action="store_true",
        help="Prompt interactively (hidden) for the shared session secret.",
    )
    parser.add_argument(
        "--name",
        default=DEFAULT_BOT_NAME,
        help=f"Temporary bot display name (default: {DEFAULT_BOT_NAME}).",
    )
    parser.add_argument(
        "--client",
        type=Path,
        default=DEFAULT_CLIENT_BIN,
        help=f"Path to Linux coop-client binary (default: {DEFAULT_CLIENT_BIN}).",
    )
    parser.add_argument(
        "--observer",
        type=Path,
        default=DEFAULT_ONE_GAME,
        help=f"Path to qa/one_game.py (default: {DEFAULT_ONE_GAME}).",
    )
    parser.add_argument(
        "--features",
        type=int,
        default=None,
        help=(
            "Optional feature-flag bitmask check/override (defaults to inheriting live game feature_flags; "
            "fails closed if it disagrees with the live game)."
        ),
    )
    parser.add_argument(
        "--require-combat-off",
        action="store_true",
        help="Fail closed unless the live session feature_flags have the combat bit cleared (Case 6 combat-OFF).",
    )
    parser.add_argument(
        "--interp-delay-ms",
        type=float,
        default=None,
        help="Optional fixed interpolation delay in ms passed to the bot coop-client.",
    )
    parser.add_argument(
        "--connect-timeout",
        type=float,
        default=DEFAULT_CONNECT_TIMEOUT_S,
        help=f"Seconds to wait for the temporary bot handshake (default: {DEFAULT_CONNECT_TIMEOUT_S}).",
    )
    parser.add_argument(
        "--allow-existing-remotes",
        action="store_true",
        help="Allow attaching even when another remote peer is already connected.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Detect config/IPC/port, run validations, and print a redacted JSON plan without starting a bot.",
    )
    parser.add_argument(
        "--skip-preflight",
        action="store_true",
        help="Only valid with --dry-run: skip live game IPC inspection.",
    )
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    secret = None
    try:
        require(sys.platform.startswith("linux"), f"this launcher supports Linux only (platform={sys.platform})")
        if args.skip_preflight:
            require(args.dry_run, "--skip-preflight is only permitted together with --dry-run")
        expected_game_role, expected_bot_role = validate_scenario(args.scenario, args.duration)
        bot_name = validate_bot_name(args.name)
        client, observer = validate_binaries(args.client, args.observer)

        settings = load_launcher_settings(client, explicit_config=args.config)
        launcher_dir = settings.config_path.parent if settings.config_path is not None else client.parent
        client_log = launcher_dir / "client.log"
        server_log = launcher_dir / "server.log"

        server, server_source = resolve_local_server(
            args.server,
            args.port,
            settings,
            client_log=client_log,
            server_log=server_log,
        )
        game_ipc, game_ipc_source = resolve_game_ipc(
            args.game_ipc,
            settings,
            client_log=client_log,
        )
        secret, secret_source = resolve_secret(
            args.secret_file,
            settings,
            prompt_secret=args.prompt_secret,
            warn_fn=lambda msg: print(msg, file=sys.stderr),
        )

        if args.dry_run:
            game_summary = None
            if not args.skip_preflight:
                live_game = preflight_live_game(
                    client,
                    game_ipc,
                    expected_role=expected_game_role,
                    allow_existing_remotes=args.allow_existing_remotes,
                )
                game_summary = {
                    "local_player_id": live_game["local_player_id"],
                    "assigned_role": live_game["assigned_role"],
                    "feature_flags": live_game.get("feature_flags"),
                    "remote_count": live_game.get("remote_count", 0),
                }
            effective_features = resolve_effective_features(
                args.features,
                (game_summary or {}).get("feature_flags"),
                require_combat_off=args.require_combat_off,
            )
            preview_cmd = build_bot_client_command(
                client,
                server=server,
                bot_name=bot_name,
                peer_ipc="<unique-temp-ipc>",
                bot_role=expected_bot_role,
                bot_log="<unique-temp-log>",
                features=effective_features,
                interp_delay_ms=args.interp_delay_ms,
            )
            plan = {
                "dry_run": True,
                "config_path": None if settings.config_path is None else str(settings.config_path),
                "game_ipc": str(game_ipc),
                "game_ipc_source": game_ipc_source,
                "server": server,
                "server_source": server_source,
                "secret_source": secret_source,
                "secret_delivery": "stdin-pipe",
                "scenario": args.scenario,
                "duration": args.duration,
                "bot_name": bot_name,
                "game_role": expected_game_role,
                "bot_role": expected_bot_role,
                "feature_flags": effective_features,
                "combat_enabled": None if effective_features is None else bool(int(effective_features) & FEATURE_COMBAT),
                "client": str(client),
                "observer": str(observer),
                "preflight": game_summary,
                "bot_command_preview": format_safe_command(preview_cmd, secret),
            }
            print(redact_secrets(json.dumps(plan, indent=2), secret))
            return 0

        result = run_free_roam_trial(
            scenario=args.scenario,
            duration=args.duration,
            client_bin=client,
            one_game_path=observer,
            game_ipc=game_ipc,
            server=server,
            secret=secret,
            bot_name=bot_name,
            features=args.features,
            require_combat_off=args.require_combat_off,
            interp_delay_ms=args.interp_delay_ms,
            connect_timeout_s=args.connect_timeout,
            allow_existing_remotes=args.allow_existing_remotes,
        )
        print(redact_secrets(json.dumps(result, indent=2), secret))
        return 0
    except KeyboardInterrupt:
        print("aborted by signal; owned temporary processes and IPC cleaned up", file=sys.stderr)
        return 130
    except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as err:
        print(f"error: {redact_secrets(str(err), secret)}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
