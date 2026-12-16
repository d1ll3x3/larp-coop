#!/usr/bin/env python3
"""Zero-Leak anonymous log digest tool for larp-coop sessions.

Reads one or more log files (or a directory containing `coop-server*.log`,
`coop-client*.log`, and runtime/crash logs) and outputs a concise, scrubbed
summary safe for QA reports and issue triage:

- Strips Unix `/home/<user>` and Windows `<Drive>:\\Users\\<user>` paths.
- Strips IPv4 addresses (`<ip>`).
- Extracts version, duration, `health [final]` / `diag [final]` / `pop_diag`,
  zone ownership changes, wanted transitions, and errors/panics/exceptions.

Usage:
    python3 qa/log_digest.py <log_file_or_dir> [--json]
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
WIN_USER_RE = re.compile(r"(?i)\b([a-z]):\\users\\[^\\\s\"']+")
UNIX_USER_RE = re.compile(r"/(?:home|Users)/[^/\s\"']+")
IPV4_RE = re.compile(r"\b(?:\d{1,3}\.){3}\d{1,3}\b")
EPOCH_TS_RE = re.compile(r"^\[(\d+)\]")

LOG_GLOBS = (
    "coop-server*.log",
    "coop-client*.log",
    "larp-coop*.log",
    "server*.log",
    "client*.log",
)

ALERT_KEYWORDS = (
    "panic",
    "exception",
    "timed out",
    "connection lost",
    "failed",
    "overflow",
    "crash",
)


def scrub_line(line: str) -> str:
    """Removes ANSI codes, host usernames/home paths, and IPv4 addresses."""
    clean = ANSI_RE.sub("", line.rstrip("\r\n"))
    clean = WIN_USER_RE.sub(r"\1:\\Users\\<user>", clean)
    clean = UNIX_USER_RE.sub("/home/<user>", clean)
    clean = IPV4_RE.sub("<ip>", clean)
    return clean


def collect_log_files(target: Path) -> list[Path]:
    """Finds candidate log files from a single file path or directory (depth <= 2)."""
    if target.is_file():
        return [target]
    if not target.is_dir():
        return []
    found: set[Path] = set()
    for root, dirs, files in os.walk(target):
        rel_depth = Path(root).relative_to(target).parts
        if len(rel_depth) > 2:
            dirs.clear()
            continue
        for name in files:
            low = name.lower()
            if low.endswith(".log") or low.endswith(".err"):
                found.add(Path(root) / name)
    return sorted(found)


def digest_text(name: str, text: str) -> dict[str, Any]:
    """Parses scrubbed lines of one log into a compact structured summary."""
    lines = [scrub_line(raw) for raw in text.splitlines()]
    stamps = [int(m.group(1)) for l in lines if (m := EPOCH_TS_RE.match(l))]
    duration_s = (stamps[-1] - stamps[0]) if len(stamps) >= 2 and stamps[-1] >= stamps[0] else None

    version_line = next(
        (l for l in lines if ("listening on " in l or "starting v" in l or "larp-coop" in l.lower())),
        None,
    )
    last_health = next((l for l in reversed(lines) if "health [" in l), None)
    last_server_diag = next((l for l in reversed(lines) if "diag [final]:" in l), None)
    last_pop_diag = next((l for l in reversed(lines) if "pop_diag:" in l), None)
    last_pop_telemetry = next((l for l in reversed(lines) if "pop telemetry" in l), None)
    last_mirror_qual = next((l for l in reversed(lines) if "full_pop (mirror-qual):" in l), None)

    zone_changes = sum(1 for l in lines if "zone (" in l and "owner" in l)
    wanted_events = [l for l in lines if "party wanted level ->" in l]
    dual_mission_events = sum(1 for l in lines if "story: dual local mission active" in l)
    animal_sync_last = None
    animal_keep_last = None
    foreign_prewarm_last = None
    if last_mirror_qual:
        if m := re.search(r"\banimal_sync=(\d+)\b", last_mirror_qual):
            animal_sync_last = int(m.group(1))
        if m := re.search(r"\banimal_keep=(\d+)\b", last_mirror_qual):
            animal_keep_last = int(m.group(1))
        if m := re.search(r"\bforeign=(\d+)\b", last_mirror_qual):
            foreign_prewarm_last = int(m.group(1))
    alerts: list[str] = []
    for l in lines:
        low = l.lower()
        if any(kw in low for kw in ALERT_KEYWORDS):
            alerts.append(l[:320])

    return {
        "file": name,
        "lines": len(lines),
        "duration_s": duration_s,
        "version": version_line[:240] if version_line else None,
        "zone_events": zone_changes,
        "wanted_transitions": len(wanted_events),
        "dual_mission_events": dual_mission_events,
        "last_wanted": wanted_events[-1][:240] if wanted_events else None,
        "health": last_health[:360] if last_health else None,
        "server_diag": last_server_diag[:360] if last_server_diag else None,
        "pop_diag": last_pop_diag[:360] if last_pop_diag else None,
        "pop_telemetry": last_pop_telemetry[:360] if last_pop_telemetry else None,
        "mirror_qual": last_mirror_qual[:360] if last_mirror_qual else None,
        "animal_sync_last": animal_sync_last,
        "animal_keep_last": animal_keep_last,
        "foreign_prewarm_last": foreign_prewarm_last,
        "alert_count": len(alerts),
        "alerts_sample": alerts[-5:],
        "tail": [l[:240] for l in lines[-4:]],
    }


def format_text_report(digests: list[dict[str, Any]]) -> str:
    """Formats structured digests into concise plain text."""
    out: list[str] = []
    for d in digests:
        dur = f"{d['duration_s']}s" if d["duration_s"] is not None else "n/a"
        out.append(f"=== {d['file']} ({d['lines']} lines, duration={dur}) ===")
        if d["version"]:
            out.append(f"  version: {d['version']}")
        out.append(
            f"  events: zone={d['zone_events']} wanted={d['wanted_transitions']} alerts={d['alert_count']}"
        )
        for key in ("health", "server_diag", "pop_diag", "pop_telemetry", "mirror_qual", "last_wanted"):
            if d[key]:
                out.append(f"  {key}: {d[key]}")
        if d["alerts_sample"]:
            out.append("  recent alerts:")
            for a in d["alerts_sample"]:
                out.append(f"    - {a}")
    return "\n".join(out)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Zero-Leak anonymous digest for larp-coop logs")
    parser.add_argument("target", type=Path, help="Log file or directory of logs")
    parser.add_argument("--json", action="store_true", help="Emit JSON output")
    args = parser.parse_args(argv)

    files = collect_log_files(args.target)
    if not files:
        print(f"no log files found at {scrub_line(str(args.target))}", file=sys.stderr)
        return 1

    digests = []
    for path in files:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            digests.append({"file": path.name, "error": scrub_line(str(exc))})
            continue
        label = path.name if args.target.is_file() else str(path.relative_to(args.target))
        digests.append(digest_text(label, text))

    if args.json:
        print(json.dumps({"files": digests}, indent=2))
    else:
        print(format_text_report(digests))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
