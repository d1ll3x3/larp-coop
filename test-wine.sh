#!/usr/bin/env bash
# Optional extra checks of the Windows build under Wine (no game involved):
#  1. the Windows unit tests of coop-ipc, coop-proto and larp-coop-dll
#     (ride on a stand-in handler with others suspended, PE parsing of a real
#     image, memory checks, the shared file through CreateFileW/MapViewOfFile);
#  2. the shared file across the Linux/Wine boundary: a Linux coop-bridge host
#     writes its IPC file, coop-bridge.exe under Wine reads it via Z:\ and
#     sees the same remote; then a Wine coop-bridge.exe joins the Linux host
#     over UDP and its IPC file (written by Wine) is read by Linux inspect;
#     shared map waypoints (version 4) cross UDP and the file both ways; the
#     version-5 combat/stance fields (protocol v2) cross UDP into the Wine-
#     written file, and the name tags and revive counters are read across;
#     version 6 adds combat mirror NPCs, hit ring, shared mission cash and
#     cutscene hold; version 7 (protocol v3) adds every player's revive and
#     the explosion rings both ways; version 8 (protocol v4) adds the wanted
#     level, the sky (wind, rain, snow), 16 shared people, the street traffic
#     both ways and the party's wanted level.
# Wine is not Proton and not `unshare -rnm`: this does NOT verify larp.exe.
# The Wine prefix lives inside this project (target/wineprefix).
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
source ./env-msvc.sh
export WINEPREFIX="$PWD/target/wineprefix" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml=d"
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine
RUN="$PWD/target/wine-run"; rm -rf "$RUN"; mkdir -p "$RUN"
pids=()
cleanup() { for p in "${pids[@]:-}"; do kill "$p" 2>/dev/null || true; done; wait 2>/dev/null || true; wineserver -k 2>/dev/null || true; }
trap cleanup EXIT

[ -d "$WINEPREFIX" ] || { echo "== creating the Wine prefix (once)"; wineboot -i >/dev/null 2>&1 || true; }

echo "== Windows unit tests under $(wine --version)"
cargo test --offline --locked --target x86_64-pc-windows-msvc -p coop-proto -p coop-ipc -p larp-coop-dll 2>&1 \
  | grep -E "^test |test result|panicked|error" | tee "$RUN/unit.txt"
if grep -qE "FAILED|panicked|^error" "$RUN/unit.txt"; then echo "WINE: FAIL (unit tests)"; exit 1; fi

echo "== shared file across Linux <-> Wine"
cargo build --offline --locked --release --target x86_64-unknown-linux-gnu -p coop-bridge >/dev/null 2>&1
cargo build --offline --locked --release --target x86_64-pc-windows-msvc -p coop-bridge >/dev/null 2>&1
LIN=target/x86_64-unknown-linux-gnu/release/coop-bridge
WIN=target/x86_64-pc-windows-msvc/release/coop-bridge.exe
PORT=27199
$LIN host --bind 127.0.0.1 --port $PORT --secret wine-check --name LinuxHost --fake-pos 1,2,3 --fake-waypoint 100,-200,30 \
  --ipc "$RUN/host.bin" --status-json "$RUN/host.json" --duration 25 2>"$RUN/host.log" & pids+=($!)
sleep 0.5
$LIN bot --target 127.0.0.1:$PORT --secret wine-check --name BotTest --center 0,0,0 --ipc "$RUN/none.bin" --duration 24 2>"$RUN/bot.log" & pids+=($!)
sleep 2
# Wine reads the file Linux maps (Z: is the Linux root).
ZPATH="Z:$(readlink -f "$RUN/host.bin" | tr '/' '\\')"
wine "$WIN" inspect --ipc "$ZPATH" --once --json > "$RUN/wine-reads-linux.json" 2>"$RUN/wine-inspect.log" || true
cat "$RUN/wine-reads-linux.json"
# Wine joins over UDP and writes its own IPC file; Linux reads it.
WJ="Z:$(readlink -f "$RUN" | tr '/' '\\')\\wine-join.bin"
WS="Z:$(readlink -f "$RUN" | tr '/' '\\')\\wine-join.json"
wine "$WIN" join 127.0.0.1:$PORT --secret wine-check --name WineJoin --ipc "$WJ" --fake-pos 4,5,6 --fake-waypoint -40.5,50,6 \
  --status-json "$WS" --duration 12 2>"$RUN/wine-join.log" & pids+=($!)
for _ in $(seq 1 40); do
  sleep 0.5
  [ -s "$RUN/wine-join.bin" ] && $LIN inspect --ipc "$RUN/wine-join.bin" --once --json 2>/dev/null | grep -q '"name":"BotTest"' && break
done
$LIN inspect --ipc "$RUN/wine-join.bin" --once --json > "$RUN/linux-reads-wine.json" || true
cat "$RUN/linux-reads-wine.json"
python3 -I - "$RUN" <<'PY'
import json, sys, pathlib
run = pathlib.Path(sys.argv[1])
ok = True
def check(cond, what):
    global ok
    print(("  ok   " if cond else "  FAIL ") + what)
    ok &= bool(cond)
a = json.loads((run / "wine-reads-linux.json").read_text() or "null")
check(a and a["magic"] == "LARPCOOP" and a["version"] == 9 and a["struct_size"] == 13696, "Wine (MapViewOfFile) reads the Linux-written v9 header (13696 bytes: 48-NPC/24-vehicle focus bubble + pool telemetry)")
rem = (a or {}).get("bridge", {}).get("remotes", [])
check(any(r["name"] == "BotTest" for r in rem), "Wine sees the bot the Linux host wrote")
b = json.loads((run / "linux-reads-wine.json").read_text() or "null")
check(b and b["bridge"]["phase"] == "joined", "Linux (mmap) reads the phase Wine wrote")
names = {r["name"] for r in (b or {}).get("bridge", {}).get("remotes", [])}
check({"LinuxHost", "BotTest"} <= names, f"Wine's file lists the host and the bot: {sorted(names)}")
host = [r for r in (b or {}).get("bridge", {}).get("remotes", []) if r["name"] == "LinuxHost"]
check(host and host[0]["pos"] == [1, 2, 3], "the host's position crossed UDP and the Wine-written file intact")
fl = (a or {}).get("bridge", {}).get("flags", 0)
check(fl == 0b11111001, f"Wine reads the host's default flags SPAWN|MAP_BLIPS|DEDUP_SECONDARY|COMBAT_MIRROR|SHARE_CASH|WORLD_TRAFFIC ({fl:#010b})")
fj = (b or {}).get("bridge", {}).get("flags", 0)
check(fj == 0b11111111, f"Wine's join writes SPAWN|CLOCK_SYNC|BESIDE_HOST|MAP_BLIPS|DEDUP_SECONDARY|COMBAT_MIRROR|SHARE_CASH|WORLD_TRAFFIC ({fj:#010b})")
dl = (b or {}).get("bridge", {}).get("interp_delay_ms", 0)
check(100 <= dl <= 260, f"Wine's join writes its adaptive playback delay ({dl} ms)")
g = (b or {}).get("game") or {}
check(all(k in g for k in ("secondary_parked", "active_vehicles", "blips_active", "role_warning", "local_waypoint")), "the new game-side fields are read across the boundary")
wp = host[0].get("waypoint") if host else None
check(wp == [100, -200, 30], f"the host's map waypoint crossed UDP into the Wine-written file (slot waypoint {wp})")
bot = [r for r in (b or {}).get("bridge", {}).get("remotes", []) if r["name"] == "BotTest"]
check(bot and bot[0].get("waypoint") is None, "a player without a waypoint has none in the file")
check(bot and bot[0].get("health_pct") == 100 and bot[0].get("pose_flags") == 0 and bot[0].get("weapon") == "0x0",
      f"the bot's v2 combat fields crossed UDP and the relay into the Wine-written file: {[(r.get('health_pct'), r.get('pose_flags'), r.get('weapon')) for r in bot]}")
check(host and host[0].get("health_pct") == 100, "the host's health percentage crossed UDP into the Wine-written file")
check("revive_received_seq" in (b or {}).get("bridge", {}) and (b or {}).get("bridge", {}).get("revive_received_seq") == 0, "the revive counter is in the Wine-written file (no revive yet)")
check(all(k in g for k in ("nametags", "revive_target_seq", "revive_target_player")), "the v5 game-side fields (name tags, revives) are read across the boundary")
check(all(k in g for k in ("in_mission", "in_cutscene", "cutscene_hold", "mirror_npcs_count", "npc_hit_seq", "party_reward_seq", "local_cash")),
      "the v6 game-side fields (mission/cutscene, combat mirror, mission cash) are read across the boundary")
br_b = (b or {}).get("bridge", {})
check(all(k in br_b for k in ("mirror_npcs_count", "npc_hit_seq", "party_reward_seq", "party_reward_amount")),
      "the v6 bridge-side fields (combat mirror, hit ring, mission cash) are read across the boundary")
check(all(k in g for k in ("local_revive", "explosion_seq", "explosions")) and g.get("explosion_seq") == 0,
      "the v7 game-side fields (revive line, explosion ring) are read across the boundary")
check(all(k in br_b for k in ("explosion_seq", "explosions")) and br_b.get("explosion_seq") == 0,
      "the v7 bridge-side fields (explosion ring) are read across the boundary")
check(bot and bot[0].get("revive_state") == "alive" and bot[0].get("revive") is None,
      f"the bot's v3 revive state crossed UDP into the Wine-written file: {[(r.get('revive_state'), r.get('revive')) for r in bot]}")
check(all(k in g for k in ("sky", "traffic_seq", "traffic_count", "traffic")) and all(k in (g.get("sky") or {}) for k in ("wind_speed", "wind_dir", "rain_level", "snow_level")),
      "the v8 game-side fields (sky, street traffic) are read across the boundary")
check(all(k in br_b for k in ("party_wanted", "world_traffic", "world_target_sky", "traffic_seq", "traffic_count", "traffic")) and br_b.get("party_wanted") == 0,
      "the v8 bridge-side fields (party wanted, traffic switch, the host's sky, street traffic) are read across the boundary")
check(bot and bot[0].get("wanted") == 0, f"the bot's v4 wanted level crossed UDP into the Wine-written file: {[r.get('wanted') for r in bot]}")
check(bot and bot[0].get("paused") is False and "paused" in (g.get("local") or {}),
      f"the pause bit is read across the boundary (a playing bot is not paused): {[r.get('paused') for r in bot]}")
check(all(k in g for k in ("world_npcs_active", "world_vehs_active", "ped_pool_pct", "veh_pool_pct")),
      "the v9 game-side fields (live bubble counts and pool fill percentages) are read across the boundary")
rem_a = (a or {}).get("bridge", {}).get("remotes", [])
check(any(r["name"] == "BotTest" and r.get("health_pct") == 100 for r in rem_a), "Wine reads the v6 remote slot the Linux host wrote (health percentage)")
hs = json.loads((run / "host.json").read_text() or "null")
wj = [r for r in (hs or {}).get("remotes", []) if r["name"] == "WineJoin"]
check(wj and wj[0].get("waypoint") == [-40.5, 50, 6], f"Wine's waypoint reached the Linux host: {wj[0].get('waypoint') if wj else None}")
sys.exit(0 if ok else 1)
PY

echo "== the Windows package's .bat files under Wine (dist/larp-coop-windows-x86_64.zip)"
[ -f dist/larp-coop-windows-x86_64.zip ] || SKIP_BUILD=0 ./package-all.sh >/dev/null
PKG=$RUN/pkg; rm -rf "$PKG"; mkdir -p "$PKG"
python3 -I -m zipfile -e dist/larp-coop-windows-x86_64.zip "$PKG"
wpath() { echo "Z:$(readlink -f "$1" | tr '/' '\\')"; }
free_port() { python3 -I -c 'import socket,sys; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", int(sys.argv[1]))); print(s.getsockname()[1])' "${1:-0}" 2>/dev/null; }
# a) join-secondary.bat <ip:port> <secret> joins a Linux host.
P2=$(free_port 0)
$LIN host --bind 127.0.0.1 --port "$P2" --secret bat-check --name LinuxHost --fake-pos 1,2,3 \
  --ipc "$RUN/bat-host.bin" --status-json "$RUN/bat-host.json" --duration 40 2>"$RUN/bat-host.log" & pids+=($!)
( cd "$PKG" && LARP_COOP_IPC="$(wpath "$RUN")\\bat-join.bin" wine cmd /c join-secondary.bat "127.0.0.1:$P2" bat-check </dev/null >"$RUN/bat-join.out" 2>&1 ) & pids+=($!)
for _ in $(seq 1 60); do sleep 0.5; grep -q '"name":"Player2"' "$RUN/bat-host.json" 2>/dev/null && break; done
# b) host-primary.bat <secret> hosts on UDP 27060; a Linux bot joins it.
if [ "$(free_port 27060)" = 27060 ]; then
  ( cd "$PKG" && LARP_COOP_IPC="$(wpath "$RUN")\\bat-host-primary.bin" wine cmd /c host-primary.bat bat-check2 </dev/null >"$RUN/bat-host-primary.out" 2>&1 ) & pids+=($!)
  sleep 3
  $LIN bot --target 127.0.0.1:27060 --secret bat-check2 --name LinuxBot --center 0,0,0 --ipc "$RUN/none.bin" \
    --status-json "$RUN/bat-bot.json" --duration 12 2>"$RUN/bat-bot.log" & pids+=($!)
  for _ in $(seq 1 40); do sleep 0.5; grep -q '"role":"primary"' "$RUN/bat-bot.json" 2>/dev/null && grep -q '"phase":"joined"' "$RUN/bat-bot.json" && break; done
  HOST_BAT=ran
else
  HOST_BAT=skipped
fi
if [ -f "$RUN/bat-host-primary.out" ]; then echo "--- host-primary.bat output (first lines)"; head -20 "$RUN/bat-host-primary.out" | tr -d '\r'; fi
python3 -I - "$RUN" "$HOST_BAT" <<'PY'
import json, sys, pathlib
run = pathlib.Path(sys.argv[1]); ok = True
def check(cond, what):
    global ok
    print(("  ok   " if cond else "  FAIL ") + what); ok &= bool(cond)
h = json.loads((run / "bat-host.json").read_text() or "null")
peers = (h or {}).get("peers", [])
check(any(p["name"] == "Player2" and p["role"] == "secondary" for p in peers), f"join-secondary.bat joined the Linux host as Player2/secondary: {[(p['name'], p['role']) for p in peers]}")
check((run / "bat-join.bin").exists(), "the .bat's coop-bridge.exe used LARP_COOP_IPC (file under target/, not /tmp)")
if sys.argv[2] == "ran":
    b = json.loads((run / "bat-bot.json").read_text() or "null")
    rem = (b or {}).get("remotes", [])
    check(b and b["phase"] == "joined" and any(r["name"] == "Player1" and r["role"] == "primary" for r in rem),
          f"host-primary.bat hosted on 27060 as Player1/primary; a Linux bot joined: {[(r['name'], r['role']) for r in rem]}")
    out = (run / "bat-host-primary.out").read_text(errors="replace")
    check("Local network" in out and "27060" in out, "host-primary.bat printed the addresses to give and the port")
else:
    print("  SKIP host-primary.bat: UDP 27060 is in use on this machine")
sys.exit(0 if ok else 1)
PY
echo "WINE: PASS"
