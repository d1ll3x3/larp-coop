"""Generate and validate isolated RC7 replay profiles. Run from a trusted checkout."""
from pathlib import Path
import argparse
import re
import runpy

import frame_trace_report as frames

legacy = runpy.run_path(str(Path(__file__).with_name("comparar-hibrido.py")))
OPTIONS = {"pose": "HYBRID_POSE", "reposo": "HYBRID_REST",
           "asientos": "SEAT_ONCE", "riesgo": "HYBRID_LOCAL_RISK"}
MODES = ("base", "sintraza", *OPTIONS, "conjunto")


def flags(mode):
    if mode not in MODES:
        raise ValueError(f"Unknown profile. Use {' '.join(MODES)}")
    values = {name: int(mode in (key, "conjunto")) for key, name in OPTIONS.items()}
    values["FRAME_TRACE"] = int(mode != "sintraza")
    return {f"LARP_COOP_SYNC_{k}": v for k, v in values.items()}


def validate(mode, log):
    requested = flags(mode)
    expected = {k for k, v in requested.items() if v and not k.endswith("FRAME_TRACE")}
    actual = re.findall(r"sync_rc8: .*?enabled \((LARP_COOP_SYNC_\w+)=1, experimental\)", log)
    if sorted(actual) != sorted(expected) or log.count("sync_rc8:") != len(expected):
        raise ValueError("Loaded DLL flags do not match the requested profile")
    trace = mode != "sintraza"
    if log.count("sync_frame: per-frame vehicle trace enabled") != int(trace):
        raise ValueError("Trace state mismatch")
    report = frames.report(frames.parse(log.splitlines()))
    if trace and not re.search(r"secs\[[^\]]+=", report["summary"] or ""):
        raise ValueError("Missing vehicle counters")
    if not trace and report["summary"]:
        raise ValueError("Unexpected counters in a trace-disabled run")
    return report


def car_metrics(summary):
    """Use cumulative counters, not the capped number of diagnostic dumps."""
    match = re.search(r"secs\[([^\]]*)\] events\[([^\]]*)\]", summary)
    if not match:
        raise ValueError("Incomplete trace summary")
    secs, events = match.groups()
    seconds = sum(float(x) for x in re.findall(r"\bcar/[^= ]+=([\d.]+)", secs))
    if not seconds:
        raise ValueError("No observed car time")
    metrics = {"Observed car-minutes": round(seconds / 60, 2)}
    for cause, label in (("sink", "Vertical gap"), ("jump", "Jump"), ("frozen", "Freeze")):
        total = sum(int(x) for x in re.findall(rf"\b{cause}/car/[^= ]+=(\d+)", events))
        metrics[label + " per car-minute"] = round(total * 60 / seconds, 4)
    return metrics


def read(folder):
    mode = (folder / "perfil.txt").read_text().strip()
    build, digest, metrics = legacy["read_run"](folder, "hibrido")
    report = validate(mode, (folder / "dll.log").read_text(errors="replace"))
    if mode != "sintraza":
        metrics.update(car_metrics(report["summary"]))
        metrics.update({"Physics handovers beyond 40 m": report["handovers_beyond_40m"],
                        "Stalls within 50 m": report["stalls_lt50"],
                        "Peak potential duplicates within 3 m": report["audit_duplicate_lt3m_max"],
                        "Posture probes": report["seat_posture"] or None})
    return mode, build, digest, metrics


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--flags", choices=MODES)
    parser.add_argument("runs", type=Path, nargs="*")
    args = parser.parse_args()
    if args.flags:
        print(" ".join(f"{k}={v}" for k, v in flags(args.flags).items()))
        return
    if not args.runs:
        parser.error("Specify one or more run directories")
    rows = [read(folder) for folder in args.runs]
    if len({(build, digest) for _, build, digest, _ in rows}) != 1:
        raise ValueError("Build or trace mismatch")
    print("## Completed replay comparison\n")
    print("| Metric | " + " | ".join(row[0] for row in rows) + " |")
    print("|---|" + "---|" * len(rows))
    for label in dict.fromkeys(k for row in rows for k in row[3]):
        vals = [row[3].get(label) for row in rows]
        print("| " + label + " | " + " | ".join("—" if v is None else str(v) for v in vals) + " |")
    print("\nWarp counts include boats. Posture probes do not prove visible animation.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError, TypeError) as err:
        raise SystemExit(f"Incompatible replay: {err}")
