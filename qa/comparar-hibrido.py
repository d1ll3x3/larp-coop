#!/usr/bin/env python3
"""Compare two live runs of the packaged traffic test. No automatic game input."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import time


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def single(folder, pattern):
    files = list(folder.glob(pattern))
    require(len(files) == 1, f"{folder.name}: falta {pattern} o hay más de uno")
    return files[0]


def read_run(folder, mode):
    case = dict(line.split("=", 1) for line in (folder / "case.txt").read_text().splitlines() if "=" in line)
    require(case["mode"] == mode, f"Se esperaba {mode}")
    result = json.loads(single(folder, "[0-9]*.json").read_text())
    bot = result["driver_result"]
    require(result["mode"] == "live" and result["ok"] is True and not result["wrapper_abort_reason"]
            and not result["crash_log_changed"] and bot["status"] == "PASS" and not bot.get("abort_reason"),
            f"{folder.name}: juego o prueba interrumpida")
    require(bot["capture_from_file"] and not bot["loop_trace"] and bot["loop_passes"] == 0
            and (bot.get("trace_end_ms") or 0) >= bot["trace_span_ms"] > 0,
            "Se necesita una captura completa sin bucle")
    trace = single(folder, "trace-*.jsonl")
    require(trace.stat().st_size > 100, "Traza vacía")
    digest = hashlib.sha256(trace.read_bytes()).hexdigest()
    dll = (folder / "dll.log").read_text(errors="replace")
    require("sync_traj: fresh spawn + progress follow enabled" in dll
            and "sync_night: kinematic collision hold enabled" in dll
            and "sync_traj birth id=" in dll and "sync_cont:" not in dll,
            "Faltan datos de Trayectoria o hay otros experimentos activos")
    hybrid = "sync_hybrid: kinematic playback with physics handover enabled" in dll
    require(hybrid == (mode == "hibrido"), "La DLL no confirmó el modo indicado")
    sc = result["scorecard"]
    require(sc["mirror_samples"] > 0 and sc["peak_mirror_vehs_live"] > 0, "Sin tráfico del bot")
    warps = re.findall(r"traffic warp id=\d+ gap=([\d.]+)m[^\n]*? me=(-?\d+)m", dll)
    require(len(warps) == dll.count("traffic warp id="), "Registro de saltos incompleto")
    metrics = {
        "Saltos de tráfico registrados": len(warps),
        "Saltos a menos de 50 m": sum(0 <= int(d) < 50 for _, d in warps),
        "Saltos a menos de 120 m": sum(0 <= int(d) < 120 for _, d in warps),
        "Distancia desconocida": sum(int(d) < 0 for _, d in warps),
        "Salto máximo (m)": max((float(g) for g, _ in warps), default=0),
        "Atascos registrados": dll.count("sync_traj stall id="),
        "Vehículos presentes (pico)": sc["peak_mirror_vehs_live"],
        "Tiempo al 95 % de vehículos (s)": sc.get("mirror_95pct_veh_s"),
        "Tiempo al 95 % de peatones (s)": sc.get("mirror_95pct_ped_s"),
        "Pasos a física registrados": dll.count("sync_hybrid to_physics id="),
    }
    return case["build"], digest, metrics


def compare(control, hybrid):
    build, digest, a = read_run(control, "control")
    other, trace, b = read_run(hybrid, "hibrido")
    require(build == other and digest == trace, "No coinciden versión o traza. No se comparan.")
    lines = ["# Comparativa de tráfico", "", build, "", f"Traza SHA-256 `{digest}`",
             "", control.name, hybrid.name, "", "| Medida | Control | Híbrido |", "|---|---:|---:|"]
    for key in a:
        values = ["sin dato" if v is None else str(v) for v in (a[key], b[key])]
        lines.append(f"| {key} | {values[0]} | {values[1]} |")
    lines += ["", "Incluye barcos. Los atascos del controlador físico no miden los cortes de la reproducción cinemática.",
              "Comprobar visualmente saltos, cruces, ruedas y daños antes de elegir un modo."]
    if not b["Pasos a física registrados"]:
        lines.append("No se observó ninguna transición a física. La prueba no valida ese cambio.")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--leer", nargs=2, type=Path, metavar=("CONTROL", "HIBRIDO"))
    parser.add_argument("--sonido", action="store_true")
    args = parser.parse_args()
    if args.leer:
        print(compare(*args.leer))
        return
    root = Path(__file__).resolve().parent
    script = root / "prueba-hibrido.sh"
    require(script.is_file(), "Ejecuta la copia de la carpeta del paquete.")
    subprocess.run([script, "--check"], cwd=root, check=True)
    require(sys.stdin.isatty(), "Abre una terminal interactiva.")
    runs = []
    for mode in ("control", "hibrido"):
        print(f"Modo {mode}. Ponte a pie en el punto de la captura. Al acabar pulsa S y cierra el juego.")
        if input("Intro para iniciar este modo o Q para cancelar: ").strip().lower() == "q":
            return
        before = set(root.glob(f"run-{mode}-*"))
        subprocess.run([script, mode] + (["--sonido"] if args.sonido else []), cwd=root, check=True)
        created = set(root.glob(f"run-{mode}-*")) - before
        require(created, f"No se generó una prueba de {mode}")
        run = max(created, key=lambda p: (p / "case.txt").stat().st_mtime_ns)
        read_run(run, mode)
        runs.append(run)
    report = compare(*runs)
    out = root / f"COMPARATIVA-{time.time_ns()}.md"
    out.write_text(report)
    print(report, out)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError, EOFError) as exc:
        sys.exit(f"Comparación cancelada. {exc}")
