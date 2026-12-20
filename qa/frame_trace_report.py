#!/usr/bin/env python3
"""Per-frame diagnostic report for mirrored traffic (RC7 sync plan, steps 1-4).

Reads one DLL log and prints a Markdown report:

- where hybrid handovers to physics happen (distance to the player, trigger) and how many
  physics stalls follow a handover (the "first wrong frame" chain);
- per-frame trace dumps (`sync_frame dump`) by cause, vehicle kind, distance band, phase and
  on-screen flag, plus the last session summary (failures per observed minute);
- writer-change continuity (`sync_frame trans`): position hop and speed change at the change;
- seat posture probes (`sync_seat`), when present.

Older logs without the trace still give the handover and stall chain. Nothing here reads paths,
names or addresses; output contains ids and numbers only.

Usage: frame_trace_report.py DLL_LOG [--json]
"""

from __future__ import annotations

import argparse
import json
import re
import statistics
import sys
from collections import Counter, defaultdict
from pathlib import Path

TS = r"\[\s*(?P<t>[\d.]+)\]\s+"
RE_HYB = re.compile(
    TS + r"sync_hybrid (?P<what>to_physics|to_kinematic|reset_\w+) id=(?P<id>\d+) min_dist=(?P<min>[\d.]+|inf)m "
    r"ttc=(?P<ttc>\S+) at=\((?P<x>-?\d+),(?P<y>-?\d+)\)(?: why=(?P<why>\S+) me=(?P<me>-?\d+)m)?"
)
RE_STALL = re.compile(TS + r"sync_traj stall id=(?P<id>\d+) .*? me=(?P<me>-?\d+)m driver=(?P<drv>\d) engine_speed=(?P<es>[\d.]+)")
RE_DUMP = re.compile(
    TS + r"sync_frame dump id=(?P<id>\d+) gen=\d+ kind=(?P<kind>\w+) band=(?P<band>\S+) dist=(?P<dist>\S+)m "
    r"phase=(?P<phase>\w+) cause=(?P<cause>\w+) on_screen=(?P<scr>\S) ctl=(?P<ctl>\w+)"
)
RE_TRANS = re.compile(
    TS + r"sync_frame trans id=(?P<id>\d+) kind=(?P<kind>\w+) band=(?P<band>\S+) to=(?P<to>\w+) "
    r"excess=(?P<ex>[\d.]+)m dv=(?P<dv>[\d.]+)m/s"
)
RE_SUMMARY = re.compile(TS + r"sync_frame summary (?P<body>.*)$")
RE_AUDIT = re.compile(TS + r"sync_audit local_vehicles (?P<body>.*)$")
RE_SEAT = re.compile(TS + r"sync_seat (?P<what>\w+) id=(?P<id>\d+) seat=(?P<seat>-?\d+)(?P<rest>.*)$")

# Approximate player spot of the shared capture (older logs carry no distance on handovers).
CAPTURE_SPOT = (-415.0, 1376.0)


def pct(values: list[float], p: int) -> float | None:
    if not values:
        return None
    v = sorted(values)
    return v[((len(v) - 1) * p) // 100]


def parse(lines: list[str]) -> dict:
    hyb = []
    stalls = []
    dumps = []
    trans = []
    seats = []
    summary = None
    audits: list[dict] = []
    for line in lines:
        if m := RE_HYB.search(line):
            d = m.groupdict()
            x, y = float(d["x"]), float(d["y"])
            me = float(d["me"]) if d.get("me") not in (None, "-1") else None
            hyb.append(
                {
                    "t": float(d["t"]),
                    "what": d["what"],
                    "id": int(d["id"]),
                    "min_dist": float(d["min"]),
                    "why": d.get("why") or "?",
                    "me": me,
                    "spot_dist": ((x - CAPTURE_SPOT[0]) ** 2 + (y - CAPTURE_SPOT[1]) ** 2) ** 0.5,
                }
            )
        elif m := RE_STALL.search(line):
            stalls.append({"t": float(m["t"]), "id": int(m["id"]), "me": float(m["me"]), "driver": m["drv"] == "1", "engine": float(m["es"])})
        elif m := RE_DUMP.search(line):
            dumps.append(m.groupdict())
        elif m := RE_TRANS.search(line):
            trans.append({"kind": m["kind"], "band": m["band"], "to": m["to"], "excess": float(m["ex"]), "dv": float(m["dv"])})
        elif m := RE_SUMMARY.search(line):
            summary = m["body"]
        elif m := RE_AUDIT.search(line):
            audits.append({k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", m["body"])})
        elif m := RE_SEAT.search(line):
            seats.append({"what": m["what"], "id": int(m["id"]), "seat": int(m["seat"]), "rest": m["rest"].strip()})
    return {"hyb": hyb, "stalls": stalls, "dumps": dumps, "trans": trans, "summary": summary, "seats": seats, "audits": audits}


def chain(hyb: list[dict], stalls: list[dict]) -> dict:
    """Stalls that happen while the hybrid arbiter has the body in physics, and when."""
    to_phys = defaultdict(list)
    reasons = Counter()
    to_kin = defaultdict(list)
    for h in hyb:
        if h["what"] == "to_physics":
            to_phys[h["id"]].append(h)
        elif h["what"] == "to_kinematic":
            to_kin[h["id"]].append(h["t"])
    in_phys = []
    for s in stalls:
        p = [h for h in to_phys[s["id"]] if h["t"] <= s["t"]]
        k = [t for t in to_kin[s["id"]] if t <= s["t"]]
        last = max(p, key=lambda h: h["t"], default=None)
        if last and (not k or max(k) < last["t"]):
            in_phys.append(s["t"] - last["t"])
            reasons[last["why"]] += 1
    return {"by_trigger": dict(reasons), "stalls": len(stalls), "in_hybrid_physics": len(in_phys), "since_handover_p10": pct(in_phys, 10), "since_handover_p50": pct(in_phys, 50)}


def report(data: dict) -> dict:
    hyb = data["hyb"]
    phys = [h for h in hyb if h["what"] == "to_physics"]
    dist = [h["me"] if h["me"] is not None else h["spot_dist"] for h in phys]
    out: dict = {
        "handovers": len(phys),
        "handovers_back": sum(h["what"] == "to_kinematic" for h in hyb),
        "handover_dist_source": "logged" if phys and phys[0]["me"] is not None else "capture_spot_estimate",
        "handover_dist_p50": pct(dist, 50),
        "handovers_beyond_40m": sum(d > 40 for d in dist),
        "handovers_beyond_120m": sum(d > 120 for d in dist),
        "handover_why": dict(Counter(h["why"] for h in phys)),
        "handover_vehicles": len({h["id"] for h in phys}),
        "chain": chain(hyb, data["stalls"]),
        "stall_me_p50": pct([s["me"] for s in data["stalls"]], 50),
        "stalls_lt50": sum(s["me"] < 50 for s in data["stalls"]),
        "stalls_without_driver": sum(not s["driver"] for s in data["stalls"]),
    }
    dumps = data["dumps"]
    out["dumps"] = len(dumps)
    out["dumps_by"] = dict(Counter(f'{d["cause"]}/{d["kind"]}/{d["band"]}/{d["phase"]}' for d in dumps))
    out["dumps_on_screen"] = sum(d["scr"] == "1" for d in dumps)
    out["dumps_ctl"] = dict(Counter(f'{d["cause"]}@{d["ctl"]}' for d in dumps))
    tr = data["trans"]
    out["transitions_logged"] = len(tr)
    for to in ("phys", "coords"):
        sel = [t for t in tr if t["to"] == to]
        out[f"trans_{to}"] = {
            "n": len(sel),
            "excess_p95": pct([t["excess"] for t in sel], 95),
            "hops_gt_0_5m": sum(t["excess"] > 0.5 for t in sel),
            "dv_p50": pct([t["dv"] for t in sel], 50),
            "dv_p95": pct([t["dv"] for t in sel], 95),
        }
    out["summary"] = data["summary"]
    au = data.get("audits", [])
    out["audit_samples"] = len(au)
    for k in ("local", "near_mirror_lt14m", "duplicate_lt3m"):
        out[f"audit_{k}_max"] = max((a.get(k, 0) for a in au), default=None)
    seats = data["seats"]
    out["seat_events"] = dict(Counter(s["what"] for s in seats))
    # A reseat repeats the triggering posture in the log. Only probes are observations.
    probes = [(s["seat"], m[1]) for s in seats if s["what"] == "probe"
              and (m := re.search(r"\bposture=(\w+)", s["rest"]))]
    out["seat_posture"] = dict(Counter(value for _, value in probes))
    out["passenger_posture"] = dict(Counter(value for seat, value in probes if seat >= 0))
    return out


def markdown(r: dict, name: str) -> str:
    c = r["chain"]
    lines = [
        f"# Frame trace report: {name}",
        "",
        "Measurements from one log. Not a validation.",
        "",
        "## Handover chain",
        "",
        f"- handovers to physics: {r['handovers']} on {r['handover_vehicles']} vehicles; back to kinematic: {r['handovers_back']}",
        f"- distance to player at handover ({r['handover_dist_source']}): p50 {fmt(r['handover_dist_p50'])} m; beyond 40 m: {r['handovers_beyond_40m']}; beyond 120 m: {r['handovers_beyond_120m']}",
        f"- trigger: {r['handover_why'] or '-'}",
        f"- physics stalls: {c['stalls']}; while the hybrid had the body in physics: {c['in_hybrid_physics']}; time since handover p10/p50: {fmt(c['since_handover_p10'])}/{fmt(c['since_handover_p50'])} s",
        f"- stalls by last physics handover trigger: {c['by_trigger']}",
        f"- stall distance to player p50: {fmt(r['stall_me_p50'])} m; under 50 m: {r['stalls_lt50']}; without driver: {r['stalls_without_driver']}",
        "",
        "## Trace dumps",
        "",
        f"- dumps: {r['dumps']} (on screen: {r['dumps_on_screen']})",
        f"- by cause/kind/band/phase: {r['dumps_by'] or '-'}",
        f"- by cause@writer: {r['dumps_ctl'] or '-'}",
        f"- last summary: {r['summary'] or '-'}",
        f"- local vehicle audit ({r['audit_samples']} samples): local max {r['audit_local_max']}, next to a mirror max {r['audit_near_mirror_lt14m_max']}, possible duplicates max {r['audit_duplicate_lt3m_max']}",
        "",
        "## Writer changes",
        "",
    ]
    for to in ("phys", "coords"):
        t = r[f"trans_{to}"]
        lines.append(
            f"- to {to}: n={t['n']} excess p95 {fmt(t['excess_p95'])} m, hops >0.5 m {t['hops_gt_0_5m']}, speed change p50/p95 {fmt(t['dv_p50'])}/{fmt(t['dv_p95'])} m/s"
        )
    lines += ["", "## Seats", "", f"- events: {r['seat_events'] or '-'}", f"- posture: {r['seat_posture'] or '-'}", f"- passengers only: {r['passenger_posture'] or '-'}", ""]
    return "\n".join(lines)


def fmt(v: float | None) -> str:
    return "-" if v is None else f"{v:.1f}"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("log", type=Path)
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args(argv)
    lines = a.log.read_text(errors="replace").splitlines()
    r = report(parse(lines))
    if a.json:
        print(json.dumps(r, indent=2, sort_keys=True))
    else:
        print(markdown(r, a.log.parent.name or a.log.name))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
