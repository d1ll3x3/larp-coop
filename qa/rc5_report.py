#!/usr/bin/env python3
"""Sync v3 S0: reproducible report of one recorded mirror replay (read-only).

Usage:
  python3 -I -B qa/rc5_report.py SAMPLES.jsonl [DLL_LOG_SEGMENT]

SAMPLES.jsonl is the bot's sampler output (one JSON object per sample; samples are
irregular, not one per second). DLL_LOG_SEGMENT is the DLL log from its "loaded in
pid" line to the end of that run. Prints Markdown. Missing fields print "sin dato".
Never subtracts counters that measure different populations.
"""

import json
import re
import statistics
import sys

FIELDS = [
    "vehs_reg",
    "vehs_live",
    "script_veh_used",
    "pending_veh_used",
    "defer_headroom",
    "defer_rate",
    "defer_parent",
    "veh_pool_pct",
    "remote_moving_vehs",
    "remote_parked_vehs",
    "peds_reg",
    "peds_live",
]


def med(rows, key):
    vals = [r[key] for r in rows if isinstance(r.get(key), (int, float))]
    return statistics.median(vals) if vals else None


def fmt(v):
    if v is None:
        return "sin dato"
    return f"{v:g}" if isinstance(v, float) else str(v)


def segments(rows):
    """Contiguous runs of identical (zone_role, pop_owner, pop_epoch)."""
    out, cur, key = [], [], None
    for r in rows:
        k = (r.get("zone_role"), r.get("pop_owner"), r.get("pop_epoch"))
        if k != key and cur:
            out.append((key, cur))
            cur = []
        key = k
        cur.append(r)
    if cur:
        out.append((key, cur))
    return out


def report_samples(path):
    rows = [json.loads(line) for line in open(path, encoding="utf-8") if line.strip()]
    print(f"## Muestras ({path.split('/')[-1]})\n")
    print(f"- Total: {len(rows)} muestras (intervalo irregular; no son una por segundo).")
    ts = [r["t_s"] for r in rows if "t_s" in r]
    if len(ts) > 1:
        gaps = [b - a for a, b in zip(ts, ts[1:])]
        print(f"- t_s {ts[0]:.2f} .. {ts[-1]:.2f}; intervalo mediano {statistics.median(gaps):.3f} s, max {max(gaps):.3f} s.\n")
    print("### Segmentos de autoridad (zone_role, pop_owner, pop_epoch)\n")
    print("| zone_role | owner | epoch | muestras | t_s inicio | t_s fin |")
    print("|---:|---:|---:|---:|---:|---:|")
    segs = segments(rows)
    for (zr, own, ep), seg in segs:
        print(f"| {fmt(zr)} | {fmt(own)} | {fmt(ep)} | {len(seg)} | {seg[0]['t_s']:.2f} | {seg[-1]['t_s']:.2f} |")
    mirror = [r for r in rows if r.get("zone_role") == 2]
    if mirror:
        n = min(30, len(mirror) // 2) or 1
        print(f"\n### Espejo (zone_role=2): medianas de las primeras y últimas {n} muestras\n")
        print("| campo | primeras | últimas |")
        print("|---|---:|---:|")
        for k in FIELDS:
            print(f"| {k} | {fmt(med(mirror[:n], k))} | {fmt(med(mirror[-n:], k))} |")
        peak = max((r.get("script_veh_used", -1), r["t_s"]) for r in mirror)
        print(f"\n- Pico script_veh_used en espejo: {peak[0]} (t_s {peak[1]:.2f}).")
    allpeak = max((r.get("script_veh_used", -1), r["t_s"]) for r in rows)
    print(f"- Pico script_veh_used en toda la sesión: {allpeak[0]} (t_s {allpeak[1]:.2f}).")
    for (zr, own, ep), seg in segs[1:]:
        before = rows[rows.index(seg[0]) - 1]
        print(
            f"- Transición a zone_role={zr} epoch={ep} en t_s {seg[0]['t_s']:.2f}: "
            f"script_veh_used {fmt(before.get('script_veh_used'))} -> {fmt(seg[0].get('script_veh_used'))}, "
            f"vehs_live {fmt(before.get('vehs_live'))} -> {fmt(seg[0].get('vehs_live'))}; "
            f"última muestra del segmento: script_veh_used {fmt(seg[-1].get('script_veh_used'))}."
        )
    print()


FULL_POP = re.compile(r"^\[\s*([\d.]+)\] full_pop \((mirror|owner-local)\): vehs reg=(\d+)/elig=\d+/det=\d+ mat=(\d+) pend=(\d+).*?script_veh=(\d+)/(\d+) pend_veh=(\d+)/\d+ \| defer\(sc_cap=(\d+)")
QUAL = re.compile(r"^\[\s*([\d.]+)\] full_pop \(mirror-qual\):.*?rot\(behind=(\d+) far=(\d+) reced=(\d+) wait=(\d+) evict_q_veh=(\d+)\)")
HEALTH = re.compile(r"^\[\s*([\d.]+)\] health \[periodic.*?peaks script_veh=(\d+)/\d+\(cur (\d+),\+(\d+)req\) veh=(\d+)/(\d+)\(cur (\d+)\)")
ADOPT = re.compile(r"^\[\s*([\d.]+)\] full_pop: adopted (\d+) vehicles \((\d+) script-released\)")
WARP = re.compile(r"^\[\s*([\d.]+)\] traffic warp id=(\d+) gap=([\d.]+)m")


def report_dll(path):
    lines = open(path, encoding="utf-8", errors="replace").read().splitlines()
    print(f"## Registro de la DLL ({len(lines)} líneas)\n")
    print("| t DLL (s) | modo | registrados | materializados | pendientes | contador script | aplazados por capacidad |")
    print("|---:|---|---:|---:|---:|---:|---:|")
    for ln in lines:
        m = FULL_POP.match(ln)
        if m:
            t, mode, reg, mat, pend, sv, cap, pv, sc = m.groups()
            print(f"| {t} | {mode} | {reg} | {mat} | {pend} | {sv}/{cap} | {sc} |")
    print("\n| t DLL (s) | rotación behind | far | reced | espera | cola retirada vehículos |")
    print("|---:|---:|---:|---:|---:|---:|")
    for ln in lines:
        m = QUAL.match(ln)
        if m:
            print("| " + " | ".join(m.groups()) + " |")
    for ln in lines:
        m = HEALTH.match(ln)
        if m:
            t, peak, cur, req, vpeak, vcap, vcur = m.groups()
            print(f"\n- health t={t}: script pico {peak} actual {cur} (+{req} peticiones); pool vehículos actual {vcur}/{vcap} (pico {vpeak}).")
        m = ADOPT.match(ln)
        if m:
            t, adopted, released = m.groups()
            print(f"- t={t}: adoptados {adopted} vehículos, {released} con liberación *solicitada* (no confirmada).")
    warps = [WARP.match(ln) for ln in lines]
    warps = [w for w in warps if w]
    if warps:
        gaps = sorted(float(w.group(3)) for w in warps)
        print(
            f"- Correcciones bruscas (traffic warp): {len(warps)}, IDs distintos {len({w.group(2) for w in warps})}, "
            f"gap mediano {statistics.median(gaps):.1f} m, min {gaps[0]:.1f} m, max {gaps[-1]:.1f} m."
        )
    print()


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    report_samples(sys.argv[1])
    if len(sys.argv) > 2:
        report_dll(sys.argv[2])
    return 0


if __name__ == "__main__":
    sys.exit(main())
