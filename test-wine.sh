#!/usr/bin/env bash
# Windows build verification under Wine (no game binary involved):
#  1. Windows unit tests + load_dll integration test of coop-proto, coop-ipc,
#     and larp-coop-dll (IPC v28 CreateFileW/MapViewOfFile, VEH crash guard
#     armed on LoadLibraryW, script-thread ride hook with others suspended, PE
#     parsing, memory safety checks).
#  2. Shared-memory IPC v28 across the Linux <-> Wine boundary (protocol v29):
#     Linux coop-server + Linux coop-client <-> Wine coop-client.exe over UDP,
#     verifying Wine reads Linux's IPC v28 file via Z:\ and Linux reads Wine's
#     IPC v28 file, including deterministic roles, positions, waypoints,
#     full-pool population census headers, concurrent layered animation regions,
#     and authoritative server clock/weather.
#  3. Extracted Windows package .bat smoke test under Wine.
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
source ./env-msvc.sh
export WINEPREFIX="$PWD/target/wineprefix" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml=d"
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine
RUN="$PWD/target/wine-run"; rm -rf "$RUN"; mkdir -p "$RUN"
pids=()
cleanup() {
  if [ "${#pids[@]}" -gt 0 ]; then
    kill "${pids[@]}" 2>/dev/null || true
  fi
  wait 2>/dev/null || true
  WINEPREFIX="$WINEPREFIX" wineserver -k 2>/dev/null || true
}
trap cleanup EXIT

[ -d "$WINEPREFIX" ] || { echo "== creating the Wine prefix (once)"; wineboot -i >/dev/null 2>&1 || true; }

echo "== Windows unit tests + load_dll under $(wine --version)"
cargo build --offline --locked --target x86_64-pc-windows-msvc -p larp-coop-dll >/dev/null 2>&1
cargo test --offline --locked --target x86_64-pc-windows-msvc -p coop-proto -p coop-ipc -p larp-coop-dll 2>&1 \
  | grep -E "^test |test result|panicked|error" | tee "$RUN/unit.txt"
if grep -qE "FAILED|panicked|^error" "$RUN/unit.txt"; then echo "WINE: FAIL (unit tests)"; exit 1; fi

echo "== IPC v28 + Client-Server across Linux <-> Wine (protocol v29)"
cargo build --offline --locked --release --target x86_64-unknown-linux-gnu -p coop-server -p coop-client >/dev/null 2>&1
cargo build --offline --locked --release --target x86_64-pc-windows-msvc -p coop-server -p coop-client >/dev/null 2>&1
LSRV=target/x86_64-unknown-linux-gnu/release/coop-server
LCLI=target/x86_64-unknown-linux-gnu/release/coop-client
WCLI=target/x86_64-pc-windows-msvc/release/coop-client.exe

PORT=$(python3 -I -c 'import socket; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
"$LSRV" --bind "127.0.0.1:$PORT" --secret wine-v2 --clock-start 15:30 --weather rain --duration 25 2>"$RUN/srv.log" & pids+=($!)
sleep 0.3
"$LCLI" --server "127.0.0.1:$PORT" --secret wine-v2 --name LinuxPlayer --role primary \
  --ipc "$RUN/linux.ipc" --fake-pos 1,2,3 --fake-waypoint 100,-200,30 --duration 24 2>"$RUN/lcli.log" & pids+=($!)
sleep 0.5

WIPC="Z:$(readlink -f "$RUN" | tr '/' '\\')\\wine.ipc"
wine "$WCLI" --server "127.0.0.1:$PORT" --secret wine-v2 --name WinePlayer --role auto \
  --ipc "$WIPC" --fake-pos 4,5,6 --fake-waypoint -40.5,50,6 --duration 15 2>"$RUN/wcli.log" & pids+=($!)

for _ in $(seq 1 40); do
  sleep 0.3
  [ -s "$RUN/wine.ipc" ] && "$LCLI" inspect --ipc "$RUN/wine.ipc" --once --json 2>/dev/null | grep -q '"name":"LinuxPlayer"' && break
done

ZLIN="Z:$(readlink -f "$RUN/linux.ipc" | tr '/' '\\')"
wine "$WCLI" inspect --ipc "$ZLIN" --once --json > "$RUN/wine-reads-linux.json" 2>"$RUN/wine-inspect.log" || true
"$LCLI" inspect --ipc "$RUN/wine.ipc" --once --json > "$RUN/linux-reads-wine.json" || true

python3 -I - "$RUN" <<'PY'
import json, sys, pathlib
run = pathlib.Path(sys.argv[1])
ok = True
def check(cond, what):
    global ok
    print(("  ok   " if cond else "  FAIL ") + what)
    ok &= bool(cond)

a = json.loads((run / "wine-reads-linux.json").read_text() or "null")
b = json.loads((run / "linux-reads-wine.json").read_text() or "null")
check(a and a["magic"] == "LARPC28" and a["version"] == 28 and a["struct_size"] == 309952,
      "Wine (MapViewOfFile) reads Linux-written IPC v28 header (309952 bytes)")
check(b and b["magic"] == "LARPC28" and b["version"] == 28 and b["struct_size"] == 309952,
      "Linux (mmap) reads Wine-written IPC v28 header (309952 bytes)")
check(isinstance((a or {}).get("story"), dict) and isinstance((b or {}).get("story"), dict),
      "IPC v28 story snapshot region readable across Linux <-> Wine")
check(a and "local_anim" in a and b and "local_anim" in b,
      "IPC v28 layered animation snapshot region exposed across Linux <-> Wine")
check(isinstance((a or {}).get("pop_funnel"), dict) and isinstance((b or {}).get("pop_funnel"), dict),
      "IPC v28 full-pool pop_funnel telemetry exposed across Linux <-> Wine")
check(a and a["server_connected"] is True and a["assigned_role"] == "primary",
      f"Linux client connected as primary (got {a and a.get('assigned_role')})")
check(b and b["server_connected"] is True and b["assigned_role"] == "secondary",
      f"Wine client connected as secondary (got {b and b.get('assigned_role')})")

rem_a = (a or {}).get("remotes", [])
rem_b = (b or {}).get("remotes", [])
wp_peer = [r for r in rem_a if r["name"] == "WinePlayer"]
lp_peer = [r for r in rem_b if r["name"] == "LinuxPlayer"]
check(bool(wp_peer) and wp_peer[0]["pos"] == [4, 5, 6] and wp_peer[0].get("waypoint") == [-40.5, 50, 6],
      f"Wine player pos & waypoint reached Linux IPC v28: {wp_peer}")
check(bool(lp_peer) and lp_peer[0]["pos"] == [1, 2, 3] and lp_peer[0].get("waypoint") == [100, -200, 30],
      f"Linux player pos & waypoint reached Wine IPC v28: {lp_peer}")
wb = (b or {}).get("world") or {}
check(wb.get("valid") is True and wb.get("clock", "").startswith("15:") and wb.get("rain", 0) > 0.5,
      f"Authoritative WorldTick (15:30 rain) reached Wine IPC v28: {wb}")
sys.exit(0 if ok else 1)
PY

echo "== Windows package .bat smoke test under Wine"
[ -f dist/larp-coop-windows-x86_64.zip ] || SKIP_BUILD=0 ./package-all.sh >/dev/null
PKG=$RUN/pkg; rm -rf "$PKG"; mkdir -p "$PKG"
python3 -I -m zipfile -e dist/larp-coop-windows-x86_64.zip "$PKG"
wpath() { echo "Z:$(readlink -f "$1" | tr '/' '\\')"; }
P2=$(python3 -I -c 'import socket; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
"$LSRV" --bind "127.0.0.1:$P2" --secret bat-v2 --duration 25 2>"$RUN/bat-srv.log" & pids+=($!)
sleep 0.25
( cd "$PKG" && LARP_COOP_IPC="$(wpath "$RUN")\\bat-join.ipc" wine cmd /c join-secondary.bat "127.0.0.1:$P2" bat-v2 </dev/null >"$RUN/bat-join.out" 2>&1 ) & pids+=($!)
for _ in $(seq 1 50); do
  sleep 0.3
  [ -s "$RUN/bat-join.ipc" ] && "$LCLI" inspect --ipc "$RUN/bat-join.ipc" --once --json 2>/dev/null | grep -q '"server_connected":true' && break
done
"$LCLI" inspect --ipc "$RUN/bat-join.ipc" --once --json > "$RUN/bat-join-inspect.json" || true
python3 -I - "$RUN/bat-join-inspect.json" <<'PY'
import json, sys, pathlib
j = json.loads(pathlib.Path(sys.argv[1]).read_text() or "null")
assert j and j["server_connected"] is True and j["magic"] == "LARPC28" and j["version"] == 28 and j["struct_size"] == 309952 and isinstance(j.get("pop_funnel"), dict) and isinstance(j.get("story"), dict) and "local_anim" in j, f"join-secondary.bat did not connect: {j}"
print("  ok   join-secondary.bat connected to Linux coop-server and wrote v28 IPC (309952 bytes)")
PY
echo "WINE: PASS"
