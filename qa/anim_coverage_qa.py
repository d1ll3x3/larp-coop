#!/usr/bin/env python3
"""Offline reproducible Beta.2 Option B animation coverage QA harness.

Runs a private ephemeral localhost session using real `coop-server` (Wire v27),
two real `coop-client` instances (IPC v26 `LARPC26`, `75_584` B: receiver + bot),
and `coop-client bridge qa-peer --scenario anim-matrix` without launching any game,
reading user configuration, or touching game saves.

Polls the receiver's shared-memory IPC via `coop-client inspect --once --json`
to measure real end-to-end Option B (`remotes[].anim`) AND Beta.1 / `TaskSig`
coverage across:
  - IPC v26 header (`LARPC26`, version `26`, `75_584` B),
  - all 4 concurrent animation layers (base locomotion, stance, upper-body, full-body),
  - Option B wire-transported `AnimLayerSnapshot` (`epoch`, monotonic `seq`, `active[]`,
    `320 ms` redundant `edges[]`, relative `elapsed_ms`, `snap_flag::PAUSED`, and
    dedicated semantic `param_hash`es),
  - simultaneous multi-layer overlap (`Move + Crouch + Reload/Aim` = 3 active layers),
  - brief jump activation & re-entry (two 150 ms jumps with distinct `instance_id`s),
  - back-to-back melee re-entry with distinct `instance_id`s + verified melee hash
    + `TaskSig` (`0x0089`, `0x008b`),
  - verified smoking scenario -> abrupt cancel into firearm aim,
  - pause/resume continuity preserving sustained crouch and `snap_flag::PAUSED`,
  - shared vehicle ride + concurrent drive-by aim + clean post-exit walk,
  - zero IPC queue drops on receiver and bot.

Honesty scope: this harness measures real client/server/UDP/IPC animation state
and `TaskSig` propagation only; it does NOT execute live-game GPU rendering or
engine clip playback.
"""

import argparse
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time

QA_DIR = Path(__file__).resolve().parent
REPO_ROOT = QA_DIR.parent

EXPECTED_IPC_MAGIC = "LARPC28"
EXPECTED_IPC_VERSION = 28
EXPECTED_IPC_SIZE = 309952

# Wire v29 / IPC v28 PlayerState flags (`crates/coop-proto/src/lib.rs`).
PFLAG_CROUCH = 1 << 0
PFLAG_AIM = 1 << 1
PFLAG_SPRINT = 1 << 2
PFLAG_PAUSED = 1 << 3
PFLAG_DEAD = 1 << 4
PFLAG_IN_MISSION = 1 << 5
PFLAG_IN_CUTSCENE = 1 << 6
PFLAG_JUMPING = 1 << 7
PFLAG_FALLING = 1 << 8
PFLAG_SWIMMING = 1 << 9
PFLAG_IN_VEHICLE = 1 << 10
PFLAG_RAGDOLL = 1 << 11
PFLAG_MELEE = 1 << 12
PFLAG_ON_DECK = 1 << 13
PFLAG_CLIMBING = 1 << 14
PFLAG_SCENARIO = 1 << 15

# Option B `ActionKind` codes (`crates/coop-proto/src/anim.rs:121-151`).
KIND_MOVE = 1
KIND_VEHICLE_SEAT = 3
KIND_CROUCH = 16
KIND_CLIPSET = 17
KIND_AIM = 32
KIND_FIRE_BURST = 33
KIND_RELOAD = 34
KIND_JUMP = 48
KIND_MELEE_SWING = 52
KIND_SCENARIO = 53

SNAP_FLAG_PAUSED = 1 << 0
SNAP_FLAG_BETA1_FALLBACK = 1 << 1
SNAP_FLAG_INITIAL_SNAPSHOT = 1 << 2


def joaat(text: str) -> int:
    """Case-insensitive Jenkins one-at-a-time hash matching `bridge/qa.rs`."""
    h = 0
    for b in text.lower().encode("ascii"):
        h = (h + b) & 0xFFFFFFFF
        h = (h + ((h << 10) & 0xFFFFFFFF)) & 0xFFFFFFFF
        h ^= h >> 6
    h = (h + ((h << 3) & 0xFFFFFFFF)) & 0xFFFFFFFF
    h ^= h >> 11
    return (h + ((h << 15) & 0xFFFFFFFF)) & 0xFFFFFFFF


# Verified build 1.0.2.1 constants used by `anim-matrix` (`bridge/qa.rs`).
WEAPON_PISTOL_HASH = 0x362C337E
MELEE_UNARMED_HASH = 0x13684847
SCENARIO_SMOKING_HASH = joaat("world_human_smoking")

TASK_SCENARIO_ID = 0x0072
TASK_MELEE_COMBAT_ID = 0x0089
TASK_MELEE_ACTION_ID = 0x008B
TASK_AIM_FIRE_ID = 0x0152
TASK_RELOAD_ID = 0x0154

EXPECTED_ANIM_MATRIX_TASKS = (
    TASK_SCENARIO_ID,
    TASK_MELEE_COMBAT_ID,
    TASK_MELEE_ACTION_ID,
    TASK_AIM_FIRE_ID,
    TASK_RELOAD_ID,
)

HONESTY_SCOPE = "offline_ipc_network_coverage_only_no_game_render"
DEFAULT_DURATION_S = 25
DEFAULT_POLL_INTERVAL_S = 0.030


def _is_executable(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def find_binaries(client_override=None, server_override=None):
    """Resolve real `coop-client` and `coop-server` binaries without building."""
    if client_override and server_override:
        c = Path(client_override).resolve()
        s = Path(server_override).resolve()
        if not _is_executable(c):
            raise FileNotFoundError(f"coop-client binary is not executable: {c}")
        if not _is_executable(s):
            raise FileNotFoundError(f"coop-server binary is not executable: {s}")
        return c, s

    if os.environ.get("COOP_QA_USE_DIST") == "1":
        candidate_dirs = [REPO_ROOT / "dist" / "linux"]
    else:
        candidate_dirs = [
            REPO_ROOT / "target" / "debug",
            REPO_ROOT / "target" / "release",
        ]
    for directory in candidate_dirs:
        c = Path(client_override).resolve() if client_override else (directory / "coop-client")
        s = Path(server_override).resolve() if server_override else (directory / "coop-server")
        if _is_executable(c) and _is_executable(s):
            return c, s
    raise FileNotFoundError(
        "could not locate executable coop-client and coop-server in target/debug or target/release "
        "(set COOP_QA_USE_DIST=1 to target dist/linux explicitly)"
    )


def allocate_loopback_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _parse_hex_u32(val) -> int:
    if isinstance(val, int):
        return val
    if isinstance(val, str):
        text = val.strip().lower()
        return int(text, 16) if text.startswith("0x") else int(text, 10)
    return 0


def _extract_remote(snapshot: dict, remote_name=None):
    remotes = snapshot.get("remotes") or []
    for r in remotes:
        if remote_name and r.get("name") != remote_name:
            continue
        age_ms = r.get("age_ms", -1)
        if isinstance(age_ms, int) and age_ms >= 0:
            return r
    return None


def _active_layers(remote: dict):
    """Derive active Beta.2 concurrent layers from a received remote slot."""
    flags = int(remote.get("flags", 0))
    speed = float(remote.get("move_speed", 0.0))
    tasks = set(int(t) for t in (remote.get("tasks") or []))
    in_vehicle = bool(flags & PFLAG_IN_VEHICLE) or int(remote.get("vehicle_net_id", 0)) != 0

    base = in_vehicle or (speed >= 0.25) or bool(flags & (PFLAG_SPRINT | PFLAG_SWIMMING | PFLAG_CLIMBING))
    stance = bool(flags & PFLAG_CROUCH)
    upper = bool(flags & PFLAG_AIM) or (TASK_RELOAD_ID in tasks) or (TASK_AIM_FIRE_ID in tasks)
    full = bool(
        flags
        & (
            PFLAG_JUMPING
            | PFLAG_FALLING
            | PFLAG_MELEE
            | PFLAG_SCENARIO
            | PFLAG_RAGDOLL
            | PFLAG_DEAD
        )
    ) or (TASK_MELEE_ACTION_ID in tasks) or (TASK_SCENARIO_ID in tasks)

    return {
        "base_locomotion": base,
        "stance_modifier": stance,
        "upper_body": upper,
        "full_body": full,
    }


def analyze_timeline(samples, *, remote_name=None, require_option_b=True):
    """Compute real Option B + Beta.1 animation & TaskSig coverage from sampled IPC snapshots."""
    sample_count = len(samples)
    remote_visible = 0
    layer_counts = {
        "base_locomotion": 0,
        "stance_modifier": 0,
        "upper_body": 0,
        "full_body": 0,
    }
    max_concurrent_layers = 0
    observed_tasks = set()

    max_g2c_dropped = 0
    max_c2g_dropped = 0

    # IPC v28 header verification across timeline.
    ipc_v28_seen = False
    ipc_v28_mismatch = False

    # Option B (`remotes[].anim`) wire telemetry trackers.
    opt_b_valid_samples = 0
    opt_b_edge_samples = 0
    opt_b_max_active_layers = 0
    opt_b_epochs = set()
    opt_b_prev_seq = None
    opt_b_seq_monotonic = True
    opt_b_jump_ids = set()
    opt_b_melee_ids = set()
    opt_b_reload_ids = set()
    opt_b_scenario_ids = set()
    opt_b_saw_nonzero_elapsed = False
    opt_b_saw_pause_flag = False
    opt_b_saw_pistol_hash = False
    opt_b_saw_melee_hash = False
    opt_b_saw_scenario_hash = False
    opt_b_saw_cancel_edge = False

    # Rising-edge Beta.1 episode trackers.
    prev_jump = False
    prev_melee = False
    prev_reload = False
    prev_scenario = False
    prev_pause = False

    jump_episodes = 0
    melee_episodes = 0
    reload_episodes = 0
    scenario_episodes = 0
    pause_episodes = 0

    # Transition & multi-layer evidence trackers.
    saw_simultaneous_crouch_move_aim_reload = False
    saw_verified_melee_with_tasks = False
    saw_smoking_scenario = False
    last_smoking_t = None
    saw_scenario_cancel_aim_frame = False
    saw_lingering_scenario_hash = False
    saw_paused_crouch = False
    saw_pause_resumed_keeping_crouch = False
    saw_vehicle_driveby = False
    saw_vehicle_driveby_and_clean_exit = False
    max_rtt_ms = 0

    t_first = samples[0][0] if samples else 0.0
    t_last = samples[-1][0] if samples else 0.0

    for t_s, snap in samples:
        if not isinstance(snap, dict):
            continue
        if "magic" in snap or "version" in snap or "struct_size" in snap:
            if (
                snap.get("magic") == EXPECTED_IPC_MAGIC
                and snap.get("version") == EXPECTED_IPC_VERSION
                and snap.get("struct_size") == EXPECTED_IPC_SIZE
            ):
                ipc_v28_seen = True
            else:
                ipc_v28_mismatch = True

        queues = snap.get("queues") or {}
        max_g2c_dropped = max(max_g2c_dropped, int(queues.get("g2c_dropped", 0)))
        max_c2g_dropped = max(max_c2g_dropped, int(queues.get("c2g_dropped", 0)))
        max_rtt_ms = max(max_rtt_ms, int(snap.get("rtt_ms", 0)))

        remote = _extract_remote(snap, remote_name=remote_name)
        if remote is None:
            continue
        remote_visible += 1

        flags = int(remote.get("flags", 0))
        speed = float(remote.get("move_speed", 0.0))
        veh_id = int(remote.get("vehicle_net_id", 0))
        scenario_hash = _parse_hex_u32(remote.get("scenario_hash", 0))
        weapon_hash = _parse_hex_u32(remote.get("weapon_hash", 0))
        tasks = set(int(tid) for tid in (remote.get("tasks") or []))
        observed_tasks.update(tasks)

        # Inspect Option B `remotes[].anim` when present.
        anim = remote.get("anim")
        if isinstance(anim, dict) and anim.get("valid") is True:
            opt_b_valid_samples += 1
            epoch = int(anim.get("epoch", 0))
            if epoch > 0:
                opt_b_epochs.add(epoch)
            seq = int(anim.get("seq", 0))
            if opt_b_prev_seq is not None and seq < opt_b_prev_seq:
                opt_b_seq_monotonic = False
            opt_b_prev_seq = seq
            if int(anim.get("flags", 0)) & SNAP_FLAG_PAUSED:
                opt_b_saw_pause_flag = True
            active_recs = anim.get("active") or []
            edge_recs = anim.get("edges") or []
            opt_b_max_active_layers = max(opt_b_max_active_layers, len(active_recs))
            if edge_recs:
                opt_b_edge_samples += 1
            for rec in list(active_recs) + list(edge_recs):
                kind = int(rec.get("kind", 0))
                inst_id = int(rec.get("instance_id", 0))
                phase = int(rec.get("phase", 0))
                elapsed = int(rec.get("elapsed_ms", 0))
                phash = _parse_hex_u32(rec.get("param_hash", 0))
                if elapsed > 0:
                    opt_b_saw_nonzero_elapsed = True
                if phase == 3:
                    opt_b_saw_cancel_edge = True
                if kind == KIND_JUMP and inst_id > 0:
                    opt_b_jump_ids.add(inst_id)
                elif kind == KIND_MELEE_SWING and inst_id > 0:
                    opt_b_melee_ids.add(inst_id)
                    if phash == MELEE_UNARMED_HASH:
                        opt_b_saw_melee_hash = True
                elif kind == KIND_RELOAD and inst_id > 0:
                    opt_b_reload_ids.add(inst_id)
                    if phash == WEAPON_PISTOL_HASH:
                        opt_b_saw_pistol_hash = True
                elif kind == KIND_AIM and phash == WEAPON_PISTOL_HASH:
                    opt_b_saw_pistol_hash = True
                elif kind == KIND_SCENARIO and inst_id > 0:
                    opt_b_scenario_ids.add(inst_id)
                    if phash == SCENARIO_SMOKING_HASH:
                        opt_b_saw_scenario_hash = True

        layers = _active_layers(remote)
        active_now = 0
        for name, active in layers.items():
            if active:
                layer_counts[name] += 1
                active_now += 1
        max_concurrent_layers = max(max_concurrent_layers, active_now)

        is_jump = bool(flags & PFLAG_JUMPING)
        is_melee = bool(flags & PFLAG_MELEE)
        is_reload = TASK_RELOAD_ID in tasks
        is_scenario = bool(flags & PFLAG_SCENARIO) and scenario_hash == SCENARIO_SMOKING_HASH
        is_pause = bool(flags & PFLAG_PAUSED)

        if is_jump and not prev_jump:
            jump_episodes += 1
        if is_melee and not prev_melee:
            melee_episodes += 1
        if is_reload and not prev_reload:
            reload_episodes += 1
        if is_scenario and not prev_scenario:
            scenario_episodes += 1
        if is_pause and not prev_pause:
            pause_episodes += 1

        prev_jump = is_jump
        prev_melee = is_melee
        prev_reload = is_reload
        prev_scenario = is_scenario
        prev_pause = is_pause

        # Simultaneous 3-layer check: crouch + move + pistol aim + reload task 0x0154.
        if (
            (flags & PFLAG_CROUCH)
            and (flags & PFLAG_AIM)
            and speed >= 0.4
            and weapon_hash == WEAPON_PISTOL_HASH
            and (TASK_RELOAD_ID in tasks)
            and (TASK_AIM_FIRE_ID in tasks)
        ):
            saw_simultaneous_crouch_move_aim_reload = True

        # Verified melee hash + task pair.
        if (
            is_melee
            and scenario_hash == MELEE_UNARMED_HASH
            and (TASK_MELEE_COMBAT_ID in tasks)
            and (TASK_MELEE_ACTION_ID in tasks)
        ):
            saw_verified_melee_with_tasks = True

        # Verified smoking scenario -> abrupt cancel into on-foot aim (zero lingering scenario bit/hash).
        if is_scenario and (TASK_SCENARIO_ID in tasks):
            saw_smoking_scenario = True
            last_smoking_t = t_s
        elif saw_smoking_scenario and last_smoking_t is not None and (t_s - last_smoking_t) <= 2.5:
            if not (flags & PFLAG_SCENARIO) and not (flags & PFLAG_MELEE) and scenario_hash != 0:
                saw_lingering_scenario_hash = True
            if (
                (flags & PFLAG_AIM)
                and not (flags & PFLAG_IN_VEHICLE)
                and not (flags & PFLAG_SCENARIO)
                and scenario_hash == 0
                and weapon_hash == WEAPON_PISTOL_HASH
            ):
                saw_scenario_cancel_aim_frame = True

        # Pause holding crouch -> clean unpause preserving crouch.
        if is_pause and (flags & PFLAG_CROUCH):
            saw_paused_crouch = True
        elif saw_paused_crouch and not is_pause and (flags & PFLAG_CROUCH):
            saw_pause_resumed_keeping_crouch = True

        # Shared vehicle drive-by aim -> clean exit & post-exit walk.
        if (flags & PFLAG_IN_VEHICLE) and (flags & PFLAG_AIM) and veh_id != 0 and (TASK_AIM_FIRE_ID in tasks):
            saw_vehicle_driveby = True
        elif saw_vehicle_driveby and not (flags & PFLAG_IN_VEHICLE) and veh_id == 0 and speed >= 0.4:
            saw_vehicle_driveby_and_clean_exit = True

    saw_scenario_cancelled_into_aim = saw_scenario_cancel_aim_frame and not saw_lingering_scenario_hash

    span_s = max(t_last - t_first, 1e-6)
    poll_hz = round(sample_count / span_s, 2) if sample_count > 1 else 0.0

    matched_expected_tasks = sorted(t for t in EXPECTED_ANIM_MATRIX_TASKS if t in observed_tasks)
    task_coverage_ratio = round(len(matched_expected_tasks) / len(EXPECTED_ANIM_MATRIX_TASKS), 4)

    checks = {
        "ipc_v28_header_valid": (ipc_v28_seen and not ipc_v28_mismatch),
        "all_four_layers_observed": all(c > 0 for c in layer_counts.values()),
        "max_concurrent_layers_ge_3": max_concurrent_layers >= 3,
        "brief_jump_reentry_ge_2": jump_episodes >= 2,
        "melee_reentry_ge_2": melee_episodes >= 2,
        "verified_melee_hash_and_tasks": saw_verified_melee_with_tasks,
        "simultaneous_crouch_move_aim_reload": saw_simultaneous_crouch_move_aim_reload,
        "scenario_cancelled_into_aim": saw_scenario_cancelled_into_aim,
        "pause_resumed_keeping_crouch": saw_pause_resumed_keeping_crouch,
        "vehicle_driveby_and_clean_exit": saw_vehicle_driveby_and_clean_exit,
        "all_five_verified_task_sigs_received": len(matched_expected_tasks) == len(EXPECTED_ANIM_MATRIX_TASKS),
        "zero_ipc_queue_drops": (max_g2c_dropped == 0 and max_c2g_dropped == 0),
    }
    if require_option_b:
        checks.update({
            "option_b_wire_anim_received": opt_b_valid_samples > 0 and len(opt_b_epochs) >= 1,
            "option_b_monotonic_seq": opt_b_seq_monotonic,
            "option_b_concurrent_layers_ge_3": opt_b_max_active_layers >= 3,
            "option_b_distinct_jump_ids_ge_2": len(opt_b_jump_ids) >= 2,
            "option_b_distinct_melee_ids_ge_2": len(opt_b_melee_ids) >= 2,
            "option_b_recent_edges_received": opt_b_edge_samples > 0,
            "option_b_elapsed_ms_advancing": opt_b_saw_nonzero_elapsed,
            "option_b_pause_flag_received": opt_b_saw_pause_flag,
            "option_b_verified_param_hashes": (
                opt_b_saw_pistol_hash and opt_b_saw_melee_hash and opt_b_saw_scenario_hash
            ),
        })
    failures = [name for name, ok in checks.items() if not ok]

    return {
        "schema": "beta2-anim-coverage-v2-option-b",
        "honesty_scope": HONESTY_SCOPE,
        "passed": len(failures) == 0,
        "failures": failures,
        "sampling": {
            "sample_count": sample_count,
            "remote_visible_samples": remote_visible,
            "duration_s": round(t_last - t_first, 3),
            "effective_poll_hz": poll_hz,
            "max_rtt_ms": max_rtt_ms,
        },
        "option_b": {
            "required": require_option_b,
            "valid_samples": opt_b_valid_samples,
            "edge_samples": opt_b_edge_samples,
            "max_active_layers": opt_b_max_active_layers,
            "epochs": sorted(opt_b_epochs),
            "seq_monotonic": opt_b_seq_monotonic,
            "distinct_jump_ids": sorted(opt_b_jump_ids),
            "distinct_melee_ids": sorted(opt_b_melee_ids),
            "distinct_reload_ids": sorted(opt_b_reload_ids),
            "distinct_scenario_ids": sorted(opt_b_scenario_ids),
            "saw_nonzero_elapsed": opt_b_saw_nonzero_elapsed,
            "saw_pause_flag": opt_b_saw_pause_flag,
            "saw_cancel_edge": opt_b_saw_cancel_edge,
            "saw_pistol_hash": opt_b_saw_pistol_hash,
            "saw_melee_hash": opt_b_saw_melee_hash,
            "saw_scenario_hash": opt_b_saw_scenario_hash,
        },
        "layers": {
            "sample_counts": layer_counts,
            "max_concurrent_layers": max_concurrent_layers,
        },
        "episodes": {
            "jump": jump_episodes,
            "melee": melee_episodes,
            "reload": reload_episodes,
            "scenario": scenario_episodes,
            "pause": pause_episodes,
        },
        "transitions": {
            "simultaneous_crouch_move_aim_reload": saw_simultaneous_crouch_move_aim_reload,
            "verified_melee_hash_and_tasks": saw_verified_melee_with_tasks,
            "scenario_cancelled_into_aim": saw_scenario_cancelled_into_aim,
            "pause_resumed_keeping_crouch": saw_pause_resumed_keeping_crouch,
            "vehicle_driveby_and_clean_exit": saw_vehicle_driveby_and_clean_exit,
        },
        "task_sig": {
            "expected_hex": [f"0x{t:04x}" for t in EXPECTED_ANIM_MATRIX_TASKS],
            "observed_hex": [f"0x{t:04x}" for t in sorted(observed_tasks)],
            "coverage_ratio": task_coverage_ratio,
        },
        "queues": {
            "max_g2c_dropped": max_g2c_dropped,
            "max_c2g_dropped": max_c2g_dropped,
        },
        "checks": checks,
    }


def _write_private_file(path: Path, text: str) -> None:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)


def _open_private_log(path: Path):
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    return os.fdopen(fd, "wb")


def _inspect_once(client_bin: Path, ipc_path: Path, env: dict):
    proc = subprocess.run(
        [str(client_bin), "inspect", "--ipc", str(ipc_path), "--once", "--json"],
        capture_output=True,
        text=True,
        timeout=5,
        env=env,
        check=False,
    )
    if proc.returncode != 0 or not proc.stdout.strip():
        return None
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError:
        return None


def _stop_proc(proc) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=4)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=4)
    except OSError:
        pass


def run_offline_anim_qa(
    *,
    client_bin=None,
    server_bin=None,
    duration_s: int = DEFAULT_DURATION_S,
    poll_interval_s: float = DEFAULT_POLL_INTERVAL_S,
    keep_temp: bool = False,
):
    """Execute the full offline localhost Option B bot run and return the coverage report."""
    client_path, server_path = find_binaries(client_bin, server_bin)
    duration_s = max(int(duration_s), 24)
    safety_duration_s = duration_s + 20

    root = Path(tempfile.mkdtemp(prefix="qa-anim-cov-"))
    os.chmod(root, 0o700)
    home_dir = root / "home"
    xdg_dir = root / "xdg"
    tmp_dir = root / "tmp"
    for d in (home_dir, xdg_dir, tmp_dir):
        d.mkdir(mode=0o700)

    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home_dir),
        "XDG_CONFIG_HOME": str(xdg_dir),
        "TMPDIR": str(tmp_dir),
    }

    secret = f"qa-anim-{secrets.token_hex(12)}"
    secret_file = root / "secret.txt"
    _write_private_file(secret_file, secret + "\n")

    recv_ipc = root / "receiver.ipc"
    bot_ipc = root / "bot.ipc"

    procs = []
    open_fhs = []
    try:
        # 1. Start private ephemeral coop-server on 127.0.0.1.
        server_addr = None
        server_proc = None
        for _ in range(3):
            port = allocate_loopback_udp_port()
            addr = f"127.0.0.1:{port}"
            fh = _open_private_log(root / "server-stdio.log")
            open_fhs.append(fh)
            proc = subprocess.Popen(
                [
                    str(server_path),
                    "--bind",
                    addr,
                    "--secret",
                    secret,
                    "--pop-profile",
                    "off",
                    "--log",
                    str(root / "server.log"),
                    "--duration",
                    str(safety_duration_s),
                ],
                stdin=subprocess.DEVNULL,
                stdout=fh,
                stderr=subprocess.STDOUT,
                env=env,
            )
            time.sleep(0.20)
            if proc.poll() is None:
                server_addr = addr
                server_proc = proc
                procs.append(proc)
                break
        if server_proc is None or server_addr is None:
            raise RuntimeError("failed to start ephemeral localhost coop-server")

        # 2. Start receiver client (Primary, headless fake-pos at scenario origin) and bot client (Secondary).
        def start_client(name: str, role: str, ipc_path: Path, fake_pos=None):
            stdin_fh = open(secret_file, "rb")
            log_fh = _open_private_log(root / f"{name.lower()}-stdio.log")
            open_fhs.extend([stdin_fh, log_fh])
            cmd = [
                str(client_path),
                "--server",
                server_addr,
                "--secret-stdin",
                "--name",
                name,
                "--role",
                role,
                "--ipc",
                str(ipc_path),
                "--log",
                str(root / f"{name.lower()}.log"),
                "--duration",
                str(safety_duration_s),
            ]
            if fake_pos:
                cmd.extend(["--fake-pos", fake_pos])
            proc = subprocess.Popen(
                cmd,
                stdin=stdin_fh,
                stdout=log_fh,
                stderr=subprocess.STDOUT,
                env=env,
            )
            procs.append(proc)
            return proc

        recv_proc = start_client("ReceiverQA", "primary", recv_ipc, fake_pos="100,200,30")
        bot_proc = start_client("AnimBotQA", "secondary", bot_ipc, fake_pos=None)

        # 3. Wait until both clients are connected and see each other.
        connect_deadline = time.monotonic() + 8.0
        connected_both = False
        while time.monotonic() < connect_deadline:
            if recv_proc.poll() is not None or bot_proc.poll() is not None:
                raise RuntimeError("coop-client exited unexpectedly during startup")
            if recv_ipc.exists() and bot_ipc.exists():
                r_snap = _inspect_once(client_path, recv_ipc, env)
                b_snap = _inspect_once(client_path, bot_ipc, env)
                if (
                    r_snap
                    and b_snap
                    and r_snap.get("server_connected")
                    and b_snap.get("server_connected")
                    and int(r_snap.get("remote_count", 0)) >= 1
                    and int(b_snap.get("remote_count", 0)) >= 1
                ):
                    connected_both = True
                    break
            time.sleep(0.10)
        if not connected_both:
            raise RuntimeError("timed out waiting for receiver and bot clients to connect on loopback")

        # 4. Launch `coop-client bridge qa-peer --scenario anim-matrix`.
        bot_driver_fh = _open_private_log(root / "qa-peer-stdio.log")
        open_fhs.append(bot_driver_fh)
        driver_proc = subprocess.Popen(
            [
                str(client_path),
                "bridge",
                "--ipc",
                str(bot_ipc),
                "qa-peer",
                "--scenario",
                "anim-matrix",
                "--origin",
                "100,200,30",
                "--duration",
                str(duration_s),
            ],
            stdin=subprocess.DEVNULL,
            stdout=bot_driver_fh,
            stderr=subprocess.STDOUT,
            env=env,
        )
        procs.append(driver_proc)

        # 5. Poll receiver IPC at ~25-33 Hz while anim-matrix runs (+ 0.4 s settle).
        samples = []
        t0 = time.monotonic()
        settle_until = None
        hard_deadline = t0 + duration_s + 10.0
        while time.monotonic() < hard_deadline:
            loop_start = time.monotonic()
            snap = _inspect_once(client_path, recv_ipc, env)
            if snap is not None:
                samples.append((loop_start - t0, snap))

            if driver_proc.poll() is not None:
                if settle_until is None:
                    settle_until = time.monotonic() + 0.4
                elif time.monotonic() >= settle_until:
                    break

            elapsed_iter = time.monotonic() - loop_start
            sleep_for = poll_interval_s - elapsed_iter
            if sleep_for > 0:
                time.sleep(sleep_for)

        driver_rc = driver_proc.wait(timeout=5)
        bot_final_snap = _inspect_once(client_path, bot_ipc, env) or {}
        bot_queues = bot_final_snap.get("queues") or {}

        report = analyze_timeline(samples, remote_name="AnimBotQA", require_option_b=True)
        report["bot_driver"] = {
            "scenario": "anim-matrix",
            "duration_s": duration_s,
            "exit_code": driver_rc,
            "bot_g2c_dropped": int(bot_queues.get("g2c_dropped", 0)),
            "bot_c2g_dropped": int(bot_queues.get("c2g_dropped", 0)),
        }
        if driver_rc != 0:
            report["checks"]["bot_driver_exited_zero"] = False
            report["failures"].append("bot_driver_exited_zero")
            report["passed"] = False
        else:
            report["checks"]["bot_driver_exited_zero"] = True

        if int(bot_queues.get("g2c_dropped", 0)) != 0 or int(bot_queues.get("c2g_dropped", 0)) != 0:
            report["checks"]["zero_bot_ipc_drops"] = False
            report["failures"].append("zero_bot_ipc_drops")
            report["passed"] = False
        else:
            report["checks"]["zero_bot_ipc_drops"] = True

        if keep_temp:
            report["temp_dir"] = str(root)
        return report
    finally:
        for proc in reversed(procs):
            _stop_proc(proc)
        for fh in open_fhs:
            try:
                fh.close()
            except OSError:
                pass
        if not keep_temp:
            shutil.rmtree(root, ignore_errors=True)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Run reproducible offline Beta.2 Option B animation coverage QA without launching the game."
    )
    parser.add_argument("--client", help="Path to coop-client binary")
    parser.add_argument("--server", help="Path to coop-server binary")
    parser.add_argument("--duration", type=int, default=DEFAULT_DURATION_S, help="anim-matrix duration in seconds (>= 24)")
    parser.add_argument("--poll-ms", type=int, default=30, help="Receiver IPC poll interval in milliseconds")
    parser.add_argument("--json", action="store_true", help="Print full JSON report to stdout")
    parser.add_argument("--json-out", help="Write full JSON report to path")
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary IPC/log workspace after completion")
    args = parser.parse_args(argv)

    report = run_offline_anim_qa(
        client_bin=args.client,
        server_bin=args.server,
        duration_s=args.duration,
        poll_interval_s=max(args.poll_ms, 10) / 1000.0,
        keep_temp=args.keep_temp,
    )

    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        status = "PASS" if report["passed"] else "FAIL"
        s = report["sampling"]
        ep = report["episodes"]
        ob = report["option_b"]
        ts = report["task_sig"]
        print(
            f"[anim-coverage-qa] {status} | samples={s['sample_count']} ({s['effective_poll_hz']}Hz) "
            f"| optB(valid={ob['valid_samples']}, max_layers={ob['max_active_layers']}, edges={ob['edge_samples']}, "
            f"jump_ids={len(ob['distinct_jump_ids'])}, melee_ids={len(ob['distinct_melee_ids'])}) "
            f"| episodes(jump={ep['jump']}, melee={ep['melee']}, reload={ep['reload']}, scenario={ep['scenario']}, pause={ep['pause']}) "
            f"| task_sig={int(ts['coverage_ratio'] * 100)}% ({len(ts['observed_hex'])}/{len(ts['expected_hex'])}) "
            f"| drops(g2c={report['queues']['max_g2c_dropped']}, c2g={report['queues']['max_c2g_dropped']})"
        )
        if report["failures"]:
            print(f"[anim-coverage-qa] failures: {', '.join(report['failures'])}", file=sys.stderr)

    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
