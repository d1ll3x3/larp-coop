#!/usr/bin/env python3
"""Maintainable Single-Game Full-Pop Real Capture -> Deferred Mirror Replay QA tool.

Modes:
- `--mode verify-package`: Offline single-game package readiness check (verifies binaries,
  version parity, `--entities` and `full-pop-replay` CLI support, optional `0600` launcher
  INI hygiene, optional DLL log header, and optional read-only `--check-live-ipc` preflight).
  NEVER launches the game and NEVER connects to the active session port.
- `--mode isolated-test`: Runs offline ephemeral-loopback E2E (`port != 27060`, random secret)
  against freshly built or packaged binaries, proving positive `180p/28v` capture -> `95%`/`100%`
  ramp -> per-ID fidelity -> police -> post-exit `script_veh_used` drain AND fail-closed abort
  before `sim_owner` claim on empty or stale captures.
- `--mode live --confirm-live`: Connects one temporary `Primary` replay bot to a single live
  `Secondary` game instance (`18 s` authentic Owner capture -> fail-closed validation -> `120 s`
  Mirror playback -> `25 s` post-exit drain observation) with `0.5 s` `inspect --entities`
  telemetry and crash/heartbeat watchdogs.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any

QA_DIR = Path(__file__).resolve().parent
REPO_ROOT = QA_DIR.parent
DEFAULT_POP_PROFILE_FULL = 4
_VERSION_RE = re.compile(r'^\s*version\s*=\s*"([^"]+)"\s*$')
_SECRET_INI_RE = re.compile(r"(\bsecret\s*=\s*)(\S+)", re.IGNORECASE)
_SECRET_FLAG_RE = re.compile(r"(--secret(?:=|\s+))(\S+)")


def binary_version(binary: Path | None) -> str | None:
    """Version printed by `<binary> --version` (`coop-client X.Y.Z`), or None."""
    if binary is None:
        return None
    try:
        out = subprocess.run([str(binary), "--version"], capture_output=True, text=True, timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    parts = out.strip().split()
    return parts[1] if len(parts) >= 2 and parts[1][:1].isdigit() else None


def read_workspace_version(repo_root: Path = REPO_ROOT) -> str | None:
    """Read `[workspace.package]` version from `Cargo.toml` if present."""
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.is_file():
        return None
    in_ws_pkg = False
    for line in cargo_toml.read_text(encoding="utf-8", errors="replace").splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            in_ws_pkg = stripped == "[workspace.package]"
            continue
        if in_ws_pkg:
            m = _VERSION_RE.match(line)
            if m:
                return m.group(1).strip()
    return None


def redact_secrets(text: str, secret: str | None = None) -> str:
    if not text:
        return ""
    out = str(text)
    if secret:
        out = out.replace(secret, "[REDACTED]")
    out = _SECRET_FLAG_RE.sub(r"\1[REDACTED]", out)
    out = _SECRET_INI_RE.sub(r"\1[REDACTED]", out)
    return out


def is_under_mnt(path: Path) -> bool:
    """Return True if `path` (or its resolved target) sits under `/mnt`."""
    raw_str = str(path)
    if raw_str == "/mnt" or raw_str.startswith("/mnt/"):
        return True
    try:
        resolved = str(path.resolve())
        return resolved == "/mnt" or resolved.startswith("/mnt/")
    except OSError:
        return False


def assert_not_under_mnt(path: Path, label: str) -> None:
    if is_under_mnt(path):
        raise RuntimeError(f"refusing to write {label} under /mnt ({path}); use a local temp dir such as /tmp")


def resolve_local_temp_root(work_dir: Path | None = None) -> Path:
    """Choose a local writable temp directory strictly outside `/mnt`."""
    if work_dir is not None:
        assert_not_under_mnt(work_dir, "--work-dir")
        work_dir.mkdir(parents=True, exist_ok=True)
        return work_dir.resolve()
    cand = Path(tempfile.gettempdir())
    if is_under_mnt(cand):
        cand = Path("/tmp")
    assert_not_under_mnt(cand, "temp root")
    return cand


def is_executable(path: Path | None) -> bool:
    return path is not None and path.is_file() and os.access(path, os.X_OK)


def resolve_binaries(
    *,
    package_dir: Path | None = None,
    client_bin: Path | None = None,
    server_bin: Path | None = None,
    repo_root: Path = REPO_ROOT,
) -> tuple[Path | None, Path | None]:
    """Resolve `coop-client` and `coop-server` without any hardcoded host paths."""
    if package_dir is not None:
        c = client_bin or (package_dir / "coop-client")
        s = server_bin or (package_dir / "coop-server")
        return (c if c.is_file() else None, s if s.is_file() else None)
    if client_bin is not None or server_bin is not None:
        c = client_bin
        s = server_bin
        if c is not None and s is None:
            cand = c.parent / "coop-server"
            if cand.is_file():
                s = cand
        if s is not None and c is None:
            cand = s.parent / "coop-client"
            if cand.is_file():
                c = cand
        return c, s
    for cand_dir in (
        repo_root / "dist" / "linux",
        repo_root / "target" / "release",
        repo_root / "target" / "debug",
    ):
        c = cand_dir / "coop-client"
        s = cand_dir / "coop-server"
        if is_executable(c) and is_executable(s):
            return c, s
    return None, None


def parse_ini(path: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        ln = raw.strip()
        if not ln or ln.startswith("#") or ln.startswith(";") or "=" not in ln:
            continue
        k, v = ln.split("=", 1)
        out[k.strip()] = v.strip()
    return out


def crash_signature(game_dir: Path) -> tuple[bool, int, int]:
    p = game_dir / "logs" / "larp-coop-crash.log"
    if not p.exists():
        return (False, 0, 0)
    st = p.stat()
    return (True, st.st_size, int(st.st_mtime))


def latest_dll_header(game_dir: Path) -> str | None:
    log_path = game_dir / "logs" / "larp-coop.log"
    if not log_path.is_file():
        return None
    lines = log_path.read_text(encoding="utf-8", errors="replace").splitlines()
    hdrs = [ln for ln in lines if "larp_coop.dll " in ln and "loaded in pid" in ln]
    return hdrs[-1] if hdrs else None


def inspect_once(
    client_bin: Path,
    ipc_path: Path,
    *,
    with_entities: bool = True,
    timeout_s: float = 4.0,
) -> dict[str, Any]:
    cmd = [str(client_bin), "inspect", "--ipc", str(ipc_path), "--once", "--json"]
    if with_entities:
        cmd.append("--entities")
    raw = subprocess.check_output(cmd, timeout=timeout_s, stderr=subprocess.STDOUT)
    return json.loads(raw.decode("utf-8"))


def summarize_entities(snap: dict[str, Any]) -> dict[str, Any]:
    pe = snap.get("pop_entities") or {}
    summary = pe.get("summary") or {}
    rem_vehs = pe.get("remote_vehs") or []
    rem_peds = pe.get("remote_peds") or []
    veh_raw_ids = [int(v["net_id"]) for v in rem_vehs if "net_id" in v]
    ped_raw_ids = [int(p["net_id"]) for p in rem_peds if "net_id" in p]
    veh_ids = sorted(set(veh_raw_ids))
    ped_ids = sorted(set(ped_raw_ids))
    return {
        "remote_moving_vehs": int(summary.get("remote_moving_vehs") or 0),
        "remote_parked_vehs": int(summary.get("remote_parked_vehs") or 0),
        "remote_police_vehs": int(summary.get("remote_police_vehs") or 0),
        "remote_police_peds": int(summary.get("remote_police_peds") or 0),
        "remote_shared_parent_peds": int(summary.get("remote_shared_parent_peds") or 0),
        "unique_veh_ids": len(veh_ids),
        "unique_ped_ids": len(ped_ids),
        "dup_veh_ids": len(veh_raw_ids) - len(veh_ids),
        "dup_ped_ids": len(ped_raw_ids) - len(ped_ids),
        "sample_veh_ids": veh_ids[:10],
        "sample_ped_ids": ped_ids[:10],
    }


def extract_sample(snap: dict[str, Any], t_rel: float) -> dict[str, Any]:
    loc = snap.get("local") or {}
    pop = snap.get("pop") or {}
    pf = snap.get("pop_funnel") or {}
    q = snap.get("queues") or {}
    ent = summarize_entities(snap)
    vehs_live = max(int(snap.get("world_pop_vehs_live") or 0), int(pf.get("vehs_materialized") or 0))
    peds_live = max(int(snap.get("world_pop_peds_live") or 0), int(pf.get("peds_materialized") or 0))
    return {
        "t_s": round(t_rel, 2),
        "attach": snap.get("attach_state"),
        "connected": bool(snap.get("server_connected")),
        "game_hb": snap.get("game_heartbeat"),
        "client_hb": snap.get("client_heartbeat"),
        "role": snap.get("assigned_role"),
        "remote_count": int(snap.get("remote_count") or 0),
        "zone_role": int(snap.get("zone_role") or 0),
        "pop_profile": int(snap.get("pop_profile") or 0),
        "pop_epoch": int(snap.get("pop_epoch") or 0),
        "pop_owner": int(pop.get("owner_id") or 0),
        "pop_solo": bool(pop.get("solo")),
        "vehs_reg": int(snap.get("world_pop_vehs_registered") or 0),
        "vehs_live": vehs_live,
        "peds_reg": int(snap.get("world_pop_peds_registered") or 0),
        "peds_live": peds_live,
        "police_det": int(pf.get("police_detected") or 0),
        "police_sync": int(pf.get("police_synced") or 0),
        "script_veh_used": int(snap.get("script_veh_used") or 0),
        "script_veh_cap": int(snap.get("script_veh_cap") or 0),
        "pending_veh_used": int(snap.get("pending_veh_used") or 0),
        "ped_pool_pct": int(snap.get("ped_pool_pct") or 0),
        "veh_pool_pct": int(snap.get("veh_pool_pct") or 0),
        "alloc_frag_pct": int(snap.get("alloc_frag_pct") or 0),
        "defer_rate": int(pf.get("defer_spawn_rate_queued") or 0),
        "defer_parent": int(pf.get("defer_waiting_parent_veh") or 0),
        "defer_headroom": int(pf.get("defer_script_veh_headroom") or 0),
        "create_fail": int(pf.get("create_failures_total") or 0),
        "party_wanted": int(snap.get("party_wanted") or 0),
        "local_wanted": int(loc.get("wanted_level") or 0),
        "g2c_drop": int(q.get("g2c_dropped") or 0),
        "c2g_drop": int(q.get("c2g_dropped") or 0),
        **ent,
    }


def _after_handover_release(mirror_rows: list[dict]) -> list[dict]:
    """Mirror rows from the first one after the host's own population was released."""
    if len(mirror_rows) < 2:
        return mirror_rows
    first = int(mirror_rows[0]["vehs_live"])
    for i, r in enumerate(mirror_rows[1:], start=1):
        if int(r["vehs_live"]) < first:
            rest = mirror_rows[i:]
            if max(int(x["vehs_live"]) for x in rest) < first:
                return rest
            break
    return mirror_rows


def compute_scorecard(samples: list[dict[str, Any]]) -> dict[str, Any]:
    """Compute convergence (`first`/`95%`/`100%`), per-ID, police, and post-exit drain metrics."""
    mirror_rows = [r for r in samples if r.get("zone_role") == 2]
    post_exit_rows = [
        r
        for r in samples
        if mirror_rows and r["t_s"] > mirror_rows[-1]["t_s"] and r.get("zone_role") in (0, 1)
    ]
    t_mirror_start = mirror_rows[0]["t_s"] if mirror_rows else None
    # The first mirror samples can still count the host's own population (before the handover
    # releases it); its size then becomes the "peak" and 95 %/100 % read 0 s. Convergence is
    # measured from the first sample after that release; times still count from mirror start.
    conv_rows = _after_handover_release(mirror_rows)
    peak_vehs_live = max((r["vehs_live"] for r in conv_rows), default=0)
    peak_vehs_reg = max((r["vehs_reg"] for r in mirror_rows), default=0)
    peak_peds_live = max((r["peds_live"] for r in conv_rows), default=0)
    peak_peds_reg = max((r["peds_reg"] for r in mirror_rows), default=0)

    def _milestones(field: str, peak: int) -> tuple[float | None, float | None, float | None]:
        if t_mirror_start is None or peak <= 0:
            return None, None, None
        t_first = t_95 = t_100 = None
        for r in conv_rows:
            val = int(r[field])
            dt = round(float(r["t_s"]) - float(t_mirror_start), 2)
            if t_first is None and val >= 1:
                t_first = dt
            if t_95 is None and val * 100 >= peak * 95:
                t_95 = dt
            if t_100 is None and val >= peak:
                t_100 = dt
        return t_first, t_95, t_100

    v_first, v_95, v_100 = _milestones("vehs_live", peak_vehs_live)
    p_first, p_95, p_100 = _milestones("peds_live", peak_peds_live)

    peak_script_mirror = max((r["script_veh_used"] for r in mirror_rows), default=0)
    post_last = post_exit_rows[-1]["script_veh_used"] if post_exit_rows else None
    post_min = min((r["script_veh_used"] for r in post_exit_rows), default=None)
    return {
        "samples": len(samples),
        "mirror_samples": len(mirror_rows),
        "post_exit_samples": len(post_exit_rows),
        "mirror_first_veh_s": v_first,
        "mirror_95pct_veh_s": v_95,
        "mirror_100pct_veh_s": v_100,
        "mirror_first_ped_s": p_first,
        "mirror_95pct_ped_s": p_95,
        "mirror_100pct_ped_s": p_100,
        "peak_mirror_vehs_live": peak_vehs_live,
        "peak_mirror_vehs_reg": peak_vehs_reg,
        "peak_mirror_peds_live": peak_peds_live,
        "peak_mirror_peds_reg": peak_peds_reg,
        "peak_unique_veh_ids": max((r["unique_veh_ids"] for r in mirror_rows), default=0),
        "peak_unique_ped_ids": max((r["unique_ped_ids"] for r in mirror_rows), default=0),
        "dup_veh_ids_max": max((r["dup_veh_ids"] for r in samples), default=0),
        "dup_ped_ids_max": max((r["dup_ped_ids"] for r in samples), default=0),
        "peak_moving_vehs": max((r["remote_moving_vehs"] for r in mirror_rows), default=0),
        "peak_parked_vehs": max((r["remote_parked_vehs"] for r in mirror_rows), default=0),
        "peak_police_sync": max((r["police_sync"] for r in mirror_rows), default=0),
        "peak_police_vehs_id": max((r["remote_police_vehs"] for r in mirror_rows), default=0),
        "peak_police_peds_id": max((r["remote_police_peds"] for r in mirror_rows), default=0),
        "peak_pending_veh_used": max((r["pending_veh_used"] for r in mirror_rows), default=0),
        "peak_script_veh_mirror": peak_script_mirror,
        "post_exit_script_veh_last": post_last,
        "post_exit_script_veh_min": post_min,
        "post_exit_script_veh_drained": None if post_last is None else (peak_script_mirror - post_last),
        "max_party_wanted": max((r["party_wanted"] for r in samples), default=0),
        "max_local_wanted": max((r["local_wanted"] for r in samples), default=0),
        "create_fail_max": max((r["create_fail"] for r in samples), default=0),
        "g2c_drop_max": max((r["g2c_drop"] for r in samples), default=0),
        "c2g_drop_max": max((r["c2g_drop"] for r in samples), default=0),
    }


def validate_single_game_preflight_snapshot(snap: dict[str, Any]) -> list[str]:
    """Validate one `inspect --json` snapshot for safe single-game Secondary replay preflight."""
    errs: list[str] = []
    loc = snap.get("local") or {}
    story = snap.get("story") or {}
    if snap.get("attach_state") != "Attached":
        errs.append(f"attach_state={snap.get('attach_state')!r} (expected 'Attached')")
    if not snap.get("server_connected"):
        errs.append("server_connected=false")
    role = str(snap.get("assigned_role") or "").lower()
    if role != "secondary":
        errs.append(f"assigned_role={snap.get('assigned_role')!r} (expected 'secondary')")
    if int(snap.get("pop_profile") or 0) != DEFAULT_POP_PROFILE_FULL:
        errs.append(f"pop_profile={snap.get('pop_profile')} (expected {DEFAULT_POP_PROFILE_FULL} Full)")
    if not loc.get("valid"):
        errs.append("local.valid=false")
    if loc.get("in_mission") or loc.get("in_cutscene") or loc.get("paused"):
        errs.append("local in mission/cutscene/paused")
    if story.get("phase") not in (None, "Idle"):
        errs.append(f"story.phase={story.get('phase')!r} (expected 'Idle')")
    if int(snap.get("remote_count") or 0) != 0:
        errs.append(f"remote_count={snap.get('remote_count')} (expected 0 for single-game trial)")
    if int(snap.get("party_wanted") or 0) != 0 or int(loc.get("wanted_level") or 0) != 0:
        errs.append("wanted level must be 0 at preflight")
    ped_pct = int(snap.get("ped_pool_pct") or 0)
    veh_pct = int(snap.get("veh_pool_pct") or 0)
    script_used = int(snap.get("script_veh_used") or 0)
    if ped_pct != 255 and ped_pct >= 75:
        errs.append(f"ped_pool_pct={ped_pct} >= 75")
    if veh_pct != 255 and veh_pct >= 75:
        errs.append(f"veh_pool_pct={veh_pct} >= 75")
    if script_used >= 80:
        errs.append(f"script_veh_used={script_used} >= 80")
    return errs


def verify_package(
    *,
    package_dir: Path | None = None,
    client_bin: Path | None = None,
    server_bin: Path | None = None,
    expected_version: str | None = None,
    config_ini: Path | None = None,
    game_dir: Path | None = None,
    host_ipc: Path | None = None,
    check_live_ipc: bool = False,
    require_server: bool = True,
) -> dict[str, Any]:
    """Verify single-game Beta.4 package readiness without launching game or opening UDP."""
    exp_ver = expected_version or read_workspace_version()
    c_bin, s_bin = resolve_binaries(package_dir=package_dir, client_bin=client_bin, server_bin=server_bin)
    errors: list[str] = []
    checks: dict[str, Any] = {
        "expected_version": exp_ver,
        "client_found": is_executable(c_bin),
        "server_found": is_executable(s_bin),
    }

    if not is_executable(c_bin):
        errors.append("coop-client binary missing or not executable")
    else:
        assert c_bin is not None
        ver = subprocess.check_output([str(c_bin), "--version"], text=True, timeout=5).strip()
        checks["client_version"] = ver
        if exp_ver and ver != f"coop-client {exp_ver}":
            errors.append(f"client version mismatch: got '{ver}', expected 'coop-client {exp_ver}'")
        inspect_help = subprocess.check_output([str(c_bin), "inspect", "--help"], text=True, timeout=5)
        bridge_help = subprocess.check_output([str(c_bin), "bridge", "--help"], text=True, timeout=5)
        checks["has_inspect_entities"] = "--entities" in inspect_help
        checks["has_bridge_full_pop_replay"] = "full-pop-replay" in bridge_help
        if not checks["has_inspect_entities"]:
            errors.append("coop-client inspect lacks --entities support")
        if not checks["has_bridge_full_pop_replay"]:
            errors.append("coop-client bridge lacks full-pop-replay subcommand")

    if require_server:
        if not is_executable(s_bin):
            errors.append("coop-server binary missing or not executable")
        else:
            assert s_bin is not None
            sver = subprocess.check_output([str(s_bin), "--version"], text=True, timeout=5).strip()
            checks["server_version"] = sver
            if exp_ver and sver != f"coop-server {exp_ver}":
                errors.append(f"server version mismatch: got '{sver}', expected 'coop-server {exp_ver}'")

    ini_data: dict[str, str] = {}
    if config_ini is not None:
        if not config_ini.is_file():
            errors.append("launcher config INI not found")
        else:
            mode = stat.S_IMODE(config_ini.stat().st_mode)
            checks["ini_mode"] = f"{mode:04o}"
            if os.name == "posix" and mode != 0o600:
                errors.append(f"launcher INI permissions are {mode:04o}, expected 0600")
            ini_data = parse_ini(config_ini)
            checks["ini_has_secret"] = bool(ini_data.get("secret"))
            checks["ini_port"] = int(ini_data.get("port") or 27060)
            checks["ini_role"] = ini_data.get("role")
            if ini_data.get("ipc_path"):
                checks["ini_ipc_under_mnt"] = is_under_mnt(Path(ini_data["ipc_path"]))
            if not checks["ini_has_secret"]:
                errors.append("launcher INI missing non-empty secret")

    resolved_game_dir = game_dir or (Path(ini_data["larp_folder"]) if ini_data.get("larp_folder") else None)
    if resolved_game_dir is not None:
        hdr = latest_dll_header(resolved_game_dir)
        checks["dll_header_present"] = hdr is not None
        if hdr is not None and exp_ver:
            checks["dll_version_matches"] = exp_ver in hdr
            if exp_ver not in hdr:
                errors.append(f"larp-coop.log latest DLL header does not match {exp_ver}")
        checks["crash_log_exists"] = crash_signature(resolved_game_dir)[0]

    touched_ipc = False
    if check_live_ipc:
        resolved_ipc = host_ipc or (Path(ini_data["ipc_path"]) if ini_data.get("ipc_path") else None)
        if resolved_ipc is None or not resolved_ipc.is_file():
            errors.append("live IPC path not found for --check-live-ipc")
        elif is_executable(c_bin):
            assert c_bin is not None
            touched_ipc = True
            snap = inspect_once(c_bin, resolved_ipc, with_entities=True)
            pf_errs = validate_single_game_preflight_snapshot(snap)
            checks["live_preflight_ok"] = len(pf_errs) == 0
            checks["live_preflight_errors"] = pf_errs
            errors.extend(pf_errs)

    return {
        "mode": "verify-package",
        "ok": len(errors) == 0,
        "touched_live_ipc": touched_ipc,
        "connected_to_active_port": False,
        "zero_mnt_writes": True,
        "checks": checks,
        "errors": errors,
    }


def run_isolated_test(
    *,
    package_dir: Path | None = None,
    client_bin: Path | None = None,
    server_bin: Path | None = None,
) -> dict[str, Any]:
    """Run offline ephemeral-loopback E2E (`port != 27060`) against dev or packaged binaries."""
    c_bin, s_bin = resolve_binaries(package_dir=package_dir, client_bin=client_bin, server_bin=server_bin)
    if not is_executable(c_bin) or not is_executable(s_bin):
        raise RuntimeError("coop-client and coop-server binaries must exist and be executable for isolated-test")
    assert c_bin is not None and s_bin is not None

    env = dict(os.environ)
    env["CARGO_INCREMENTAL"] = "0"
    env["COOP_TEST_CLIENT_BIN"] = str(c_bin.resolve())
    env["COOP_TEST_SERVER_BIN"] = str(s_bin.resolve())

    cmd = [
        "cargo",
        "test",
        "--locked",
        "--offline",
        "-p",
        "coop-client",
        "--test",
        "full_pop_replay",
        "--",
        "--test-threads=1",
    ]
    proc = subprocess.run(cmd, cwd=REPO_ROOT, env=env, capture_output=True, text=True, timeout=180)
    return {
        "mode": "isolated-test",
        "ok": proc.returncode == 0,
        "connected_to_active_port": False,
        "client_version": subprocess.check_output([str(c_bin), "--version"], text=True, timeout=5).strip(),
        "server_version": subprocess.check_output([str(s_bin), "--version"], text=True, timeout=5).strip(),
        "returncode": proc.returncode,
        "tail": (proc.stdout + "\n" + proc.stderr).strip().splitlines()[-20:],
    }


def _strip_secret_env(secret: str) -> dict[str, str]:
    cleaned: dict[str, str] = {}
    for k, v in os.environ.items():
        if "SECRET" in k.upper():
            continue
        if secret and len(secret) >= 4 and v.strip() == secret:
            continue
        cleaned[k] = v
    return cleaned


def run_live(
    *,
    confirm_live: bool,
    package_dir: Path | None,
    client_bin: Path | None,
    config_ini: Path | None,
    host_ipc: Path | None,
    game_dir: Path | None,
    server: str | None,
    secret_file: Path | None,
    capture_secs: int,
    playback_secs: int,
    drain_secs: int,
    expected_version: str | None,
    work_dir: Path | None,
    out_json: Path | None,
    out_trace: Path | None,
) -> dict[str, Any]:
    if not confirm_live:
        raise RuntimeError("--mode live requires explicit --confirm-live confirmation")
    if out_json is not None:
        assert_not_under_mnt(out_json, "--out-json")
    if out_trace is not None:
        assert_not_under_mnt(out_trace, "--out-trace")
    tmp_root = resolve_local_temp_root(work_dir)

    c_bin, _ = resolve_binaries(package_dir=package_dir, client_bin=client_bin)
    if not is_executable(c_bin):
        raise RuntimeError("coop-client binary not found or not executable")
    assert c_bin is not None

    ini_data: dict[str, str] = {}
    if config_ini is not None:
        if os.name == "posix" and stat.S_IMODE(config_ini.stat().st_mode) != 0o600:
            raise RuntimeError("launcher INI permissions must be 0600")
        ini_data = parse_ini(config_ini)

    resolved_ipc = host_ipc or (Path(ini_data["ipc_path"]) if ini_data.get("ipc_path") else None)
    if resolved_ipc is None or not resolved_ipc.is_file():
        raise RuntimeError("live --host-ipc (or ipc_path in --config) not found")
    resolved_game_dir = game_dir or (Path(ini_data["larp_folder"]) if ini_data.get("larp_folder") else None)
    resolved_server = server or f"127.0.0.1:{int(ini_data.get('port') or 27060)}"
    if secret_file is not None:
        secret = secret_file.read_text(encoding="utf-8").strip()
    else:
        secret = ini_data.get("secret", "").strip()
    if not secret:
        raise RuntimeError("session secret required via --secret-file or --config")

    # The package under test defines the expected version (so an older package keeps working
    # against a newer tree); the tree's version is only the last fallback.
    exp_ver = expected_version or binary_version(c_bin) or read_workspace_version()
    dll_hdr = latest_dll_header(resolved_game_dir) if resolved_game_dir else None
    if exp_ver and dll_hdr is not None and exp_ver not in dll_hdr:
        raise RuntimeError(f"live DLL header does not match expected version {exp_ver}")
    crash_before = crash_signature(resolved_game_dir) if resolved_game_dir else (False, 0, 0)

    # 4-sample continuous preflight gate (4.5 s) proving single Secondary game + advancing heartbeats.
    prev_ghb = prev_chb = None
    ready: dict[str, Any] | None = None
    for idx in range(4):
        snap = inspect_once(c_bin, resolved_ipc, with_entities=True)
        errs = validate_single_game_preflight_snapshot(snap)
        if errs:
            raise RuntimeError(f"live preflight failed closed: {'; '.join(errs)}")
        ghb, chb = snap.get("game_heartbeat"), snap.get("client_heartbeat")
        if prev_ghb is not None and (ghb == prev_ghb or chb == prev_chb):
            raise RuntimeError("live preflight failed closed: heartbeats frozen")
        prev_ghb, prev_chb = ghb, chb
        ready = snap
        if idx < 3:
            time.sleep(1.5)
    assert ready is not None
    ff = int(ready.get("feature_flags") or 63999)

    tmp = Path(tempfile.mkdtemp(prefix="coop-fpreplay-live-", dir=str(tmp_root)))
    os.chmod(tmp, 0o700)
    peer_ipc = tmp / f"fpreplay-{os.getpid()}-{secrets.token_hex(4)}.ipc"
    bot_log = tmp / "fpreplay-client.log"
    child_env = _strip_secret_env(secret)
    child_env["TMPDIR"] = str(tmp_root)
    child_env["PYTHONDONTWRITEBYTECODE"] = "1"

    cli_proc = drv_proc = None
    samples: list[dict[str, Any]] = []
    abort_reason: str | None = None
    drv_parsed: dict[str, Any] | None = None
    drv_stderr = ""
    rc = -1

    try:
        cli_proc = subprocess.Popen(
            [
                str(c_bin),
                "--server",
                resolved_server,
                "--secret-stdin",
                "--name",
                "FullPopReplayBot",
                "--role",
                "primary",
                "--ipc",
                str(peer_ipc),
                "--log",
                str(bot_log),
                "--features",
                str(ff),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=child_env,
        )
        assert cli_proc.stdin is not None
        cli_proc.stdin.write((secret + "\n").encode("utf-8"))
        cli_proc.stdin.flush()
        cli_proc.stdin.close()

        peer_ok = False
        for _ in range(48):
            if cli_proc.poll() is not None:
                raise RuntimeError(f"replay bot coop-client exited early rc={cli_proc.returncode}")
            if peer_ipc.is_file():
                ps = inspect_once(c_bin, peer_ipc, with_entities=False)
                if ps.get("server_connected") and str(ps.get("assigned_role") or "").lower() == "primary":
                    peer_ok = True
                    break
            time.sleep(0.25)
        if not peer_ok:
            raise RuntimeError("timed out waiting for Primary replay bot handshake")

        drv_proc = subprocess.Popen(
            [
                str(c_bin),
                "bridge",
                "--ipc",
                str(peer_ipc),
                "full-pop-replay",
                "--host-ipc",
                str(resolved_ipc),
                "--capture-secs",
                str(capture_secs),
                "--playback-secs",
                str(playback_secs),
                "--drain-secs",
                str(drain_secs),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=child_env,
        )
        t0 = time.monotonic()
        last_ghb = ready.get("game_heartbeat")
        last_ghb_t = time.monotonic()
        hard_limit = capture_secs + playback_secs + drain_secs + 30
        while drv_proc.poll() is None:
            s = inspect_once(c_bin, resolved_ipc, with_entities=True)
            row = extract_sample(s, time.monotonic() - t0)
            samples.append(row)
            if row["game_hb"] != last_ghb:
                last_ghb = row["game_hb"]
                last_ghb_t = time.monotonic()
            if resolved_game_dir and crash_signature(resolved_game_dir) != crash_before:
                abort_reason = "crash_log_changed"
                drv_proc.terminate()
                break
            if row["attach"] != "Attached" or time.monotonic() - last_ghb_t > 4.5:
                abort_reason = "game_detached_or_frozen"
                drv_proc.terminate()
                break
            if time.monotonic() - t0 > hard_limit:
                abort_reason = "hard_timeout"
                drv_proc.terminate()
                break
            time.sleep(0.5)

        out_s, err_s = drv_proc.communicate(timeout=15)
        rc = drv_proc.returncode
        out_s = redact_secrets(out_s or "", secret).strip()
        drv_stderr = redact_secrets(err_s or "", secret).strip()[-800:]
        if out_s:
            try:
                drv_parsed = json.loads(out_s.splitlines()[-1])
            except ValueError:
                drv_parsed = {"raw": out_s[-500:]}
    finally:
        for proc in (drv_proc, cli_proc):
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)

    crash_after = crash_signature(resolved_game_dir) if resolved_game_dir else (False, 0, 0)
    scorecard = compute_scorecard(samples)
    report: dict[str, Any] = {
        "mode": "live",
        "ok": rc == 0 and abort_reason is None and crash_after == crash_before,
        "capture_secs": capture_secs,
        "playback_secs": playback_secs,
        "drain_secs": drain_secs,
        "rc": rc,
        "wrapper_abort_reason": abort_reason,
        "crash_log_changed": crash_after != crash_before,
        "scorecard": scorecard,
        "driver_result": drv_parsed,
        "driver_stderr": drv_stderr,
    }
    if out_trace is not None:
        out_trace.parent.mkdir(parents=True, exist_ok=True)
        with out_trace.open("w", encoding="utf-8") as fh:
            for row in samples:
                fh.write(json.dumps(row) + "\n")
    if out_json is not None:
        out_json.parent.mkdir(parents=True, exist_ok=True)
        out_json.write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Single-game Full-Pop real capture -> deferred Mirror replay QA orchestrator",
    )
    ap.add_argument(
        "--mode",
        choices=("verify-package", "isolated-test", "live"),
        required=True,
        help="Execution mode: verify-package (offline readiness), isolated-test (loopback E2E), or live.",
    )
    ap.add_argument("--package-dir", type=Path, default=None, help="Packaged Linux dist directory containing coop-client/coop-server.")
    ap.add_argument("--client", type=Path, default=None, help="Explicit path to coop-client binary.")
    ap.add_argument("--server", type=Path, default=None, help="Explicit path to coop-server binary (verify-package/isolated-test).")
    ap.add_argument("--expected-version", default=None, help="Expected semver string (defaults to Cargo.toml workspace version).")
    ap.add_argument("--config", type=Path, default=None, help="Optional launcher INI path (read-only; secret redacted).")
    ap.add_argument("--game-dir", type=Path, default=None, help="Optional game directory for read-only DLL/crash log checks.")
    ap.add_argument("--host-ipc", type=Path, default=None, help="Read-only path to live Secondary game coop.ipc.")
    ap.add_argument("--check-live-ipc", action="store_true", help="Only for verify-package: opt in to read-only live IPC preflight check.")
    ap.add_argument("--live-server", default=None, help="Override host:port for --mode live.")
    ap.add_argument("--secret-file", type=Path, default=None, help="Read session secret from file (never passed in argv).")
    ap.add_argument("--capture-secs", type=int, default=18, help="Stage 1 Owner capture duration in seconds.")
    ap.add_argument("--playback-secs", type=int, default=120, help="Stage 2 Mirror playback duration in seconds.")
    ap.add_argument("--drain-secs", type=int, default=25, help="Stage 3 post-exit script_veh drain observation window in seconds.")
    ap.add_argument("--confirm-live", action="store_true", help="Explicit confirmation required for --mode live.")
    ap.add_argument("--work-dir", type=Path, default=None, help="Local writable temp directory for bot IPC/logs (never under /mnt).")
    ap.add_argument("--out-json", type=Path, default=None, help="Optional JSON report output path (must be outside /mnt).")
    ap.add_argument("--out-trace", type=Path, default=None, help="Optional per-tick JSONL trace output path (--mode live, outside /mnt).")
    return ap


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.mode == "verify-package":
            res = verify_package(
                package_dir=args.package_dir,
                client_bin=args.client,
                server_bin=args.server,
                expected_version=args.expected_version,
                config_ini=args.config,
                game_dir=args.game_dir,
                host_ipc=args.host_ipc,
                check_live_ipc=args.check_live_ipc,
            )
        elif args.mode == "isolated-test":
            res = run_isolated_test(
                package_dir=args.package_dir,
                client_bin=args.client,
                server_bin=args.server,
            )
        else:
            res = run_live(
                confirm_live=args.confirm_live,
                package_dir=args.package_dir,
                client_bin=args.client,
                config_ini=args.config,
                host_ipc=args.host_ipc,
                game_dir=args.game_dir,
                server=args.live_server,
                secret_file=args.secret_file,
                capture_secs=args.capture_secs,
                playback_secs=args.playback_secs,
                drain_secs=args.drain_secs,
                expected_version=args.expected_version,
                work_dir=args.work_dir,
                out_json=args.out_json,
                out_trace=args.out_trace,
            )
        print(json.dumps(res, indent=2))
        return 0 if res.get("ok") else 1
    except Exception as exc:
        print(json.dumps({"mode": args.mode, "ok": False, "error": redact_secrets(str(exc))}, indent=2))
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
