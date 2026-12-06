#!/usr/bin/env bash
# Network chaos QA for coop-bridge, through coop-anything/tools/chaos (read only; run with -I -B so
# Python writes no __pycache__ there). Real UDP end to end on loopback:
#
#   coop-bridge host (127.0.0.1:P) <-- chaos.py relay --> coop-bridge bot  (BotTest, on foot, orbit r=6 m about 0,0,0)
#                                                    |--> coop-bridge bot  (CarBot, --vehicle-demo: walk 2 s, run 2 s,
#                                                    |                      drive 4 s at 8 m/s; orbit r=10 m about 50,0,0)
#                                                    \--> coop-bridge join (Joiner, standing at 3,4,0)
# All bridges use the default adaptive playback delay (100..260 ms).
#
# Scenarios:
#   1. high_latency_130ms: latency 65 +- 10 ms per direction (~130 ms RTT, +-20 ms jitter), 1 % loss, 0.5 % reorder,
#      0.2 % duplicate, seed 42
#   2. transatlantic (90 +- 8 ms, seed 1005), then bad_wifi (bursty loss, seed 1003), then 2.5 s of 5 % bit flips
#   3. outage: 3000 ms disconnect (ridden out), then a 9000 ms disconnect (> LOST_MS: re-handshake)
#
# Each phase is judged by qa/chaos_check.py from: chaos `stats`, the bridges' --status-json, two
# `coop-bridge inspect` reads of the host's shared file, and `coop-bridge qa-track` (the bot as shown
# against its true orbit). Prints RESULT: PASS only if every assertion holds; exit code != 0 otherwise.
set -uo pipefail
cd "$(dirname "$(readlink -f "$0")")"
ROOT=$PWD
# The network chaos tool (coop-anything/tools/chaos); override with CHAOS_PY=/path/to/chaos.py.
CHAOS_PY="${CHAOS_PY:-../coop-anything/tools/chaos/chaos.py}"
BIN=$ROOT/dist/linux/coop-bridge
[ -x "$BIN" ] || { echo "no $BIN: run ./build-all.sh first"; exit 2; }
[ -f "$CHAOS_PY" ] || { echo "error: chaos.py not found at $CHAOS_PY. Set CHAOS_PY to coop-anything/tools/chaos/chaos.py."; exit 2; }
CHAOS_PY=$(readlink -f "$CHAOS_PY")
CHAOS=(python3 -I -B "$CHAOS_PY")
CHECK=(python3 -I -B "$ROOT/qa/chaos_check.py")
SECRET="chaos-$RANDOM-$RANDOM"
RUN=$ROOT/target/chaos-run/$(date +%Y%m%d-%H%M%S)
mkdir -p "$RUN"
echo "run dir: $RUN"

PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill -TERM "$p" 2>/dev/null || true; done
  sleep 0.5
  for p in "${PIDS[@]:-}"; do kill -KILL "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM

ms() { date +%s%3N; }
free_port() { python3 -I -c 'import socket; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
call() { "${CHAOS[@]}" call --rpc-port "$RPC" "$@"; }
call_quiet() { call "$@" >/dev/null; }

FAILED=()
RESULTS=()

# start_session <dir> <profile> [seed]: host + relay + bot + join; sets LISTEN, RPC, HP, SESSION_PIDS
start_session() {
  local dir=$1 profile=$2 seed=${3:-}
  mkdir -p "$dir"
  HP=$(free_port)
  "$BIN" host --bind 127.0.0.1 --port "$HP" --secret "$SECRET" --name Host --role primary --fake-pos 0,0,0 --fake-waypoint 10,20,0 \
    --ipc "$dir/host.bin" --status-json "$dir/host-live.json" --track-log "$dir/host-track.jsonl" 2>"$dir/host.log" &
  local h=$!
  local seed_args=(); [ -n "$seed" ] && seed_args=(--seed "$seed")
  "${CHAOS[@]}" relay --target "127.0.0.1:$HP" --profile "$profile" "${seed_args[@]}" \
    --info-file "$dir/relay-info.json" --log "$dir/relay.jsonl" >"$dir/relay.out" 2>"$dir/relay.err" &
  local r=$!
  for _ in $(seq 1 100); do [ -s "$dir/relay-info.json" ] && break; sleep 0.05; done
  LISTEN=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["listen"])' "$dir/relay-info.json")
  RPC=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["rpc"])' "$dir/relay-info.json")
  SESSION_PIDS=("$h" "$r")
  PIDS+=("$h" "$r")
}

start_clients() {
  local dir=$1
  "$BIN" bot --target "127.0.0.1:$LISTEN" --secret "$SECRET" --name BotTest --center 0,0,0 --orbit-radius 6 --speed 2.2 \
    --ipc "$dir/none.bin" --status-json "$dir/bot-live.json" 2>"$dir/bot.log" &
  local b=$!
  "$BIN" join "127.0.0.1:$LISTEN" --secret "$SECRET" --name Joiner --role auto --fake-pos 3,4,0 --fake-waypoint -30,40,0 \
    --ipc "$dir/join.bin" --status-json "$dir/join-live.json" --track-log "$dir/join-track.jsonl" 2>"$dir/join.log" &
  local j=$!
  "$BIN" bot --target "127.0.0.1:$LISTEN" --secret "$SECRET" --name CarBot --vehicle-demo --center 50,0,0 --orbit-radius 10 \
    --speed 2.2 --car-speed 8 --vehicle-model 0x1234 --ipc "$dir/none.bin" --status-json "$dir/carbot-live.json" 2>"$dir/carbot.log" &
  local c=$!
  SESSION_PIDS+=("$b" "$j" "$c")
  PIDS+=("$b" "$j" "$c")
}

stop_session() {
  local dir=$1
  call_quiet shutdown 2>/dev/null || true
  for p in "${SESSION_PIDS[@]}"; do kill -TERM "$p" 2>/dev/null || true; done
  for p in "${SESSION_PIDS[@]}"; do wait "$p" 2>/dev/null || true; done
}

# snapshot <session dir> <phase dir> <from unix ms>: everything the checker reads
snapshot() {
  local dir=$1 phase=$2 from=$3
  mkdir -p "$phase"
  "$BIN" inspect --ipc "$dir/host.bin" --once --json >"$phase/ipc1.json" 2>/dev/null
  sleep 1.5
  "$BIN" inspect --ipc "$dir/host.bin" --once --json >"$phase/ipc2.json" 2>/dev/null
  local to; to=$(ms)
  for w in host bot join carbot; do cp "$dir/$w-live.json" "$phase/$w.json" 2>/dev/null || true; done
  call stats >"$phase/stats.json"
  "$BIN" qa-track --log "$dir/host-track.jsonl" --from-unix-ms "$from" --to-unix-ms "$to" --center 0,0,0 \
    --orbit-radius 6 --speed 2.2 --max-median-m 1000 --max-p90-m 1000 >"$phase/track-host.json" 2>/dev/null || true
  "$BIN" qa-track --log "$dir/join-track.jsonl" --from-unix-ms "$from" --to-unix-ms "$to" --center 0,0,0 \
    --orbit-radius 6 --speed 2.2 --max-median-m 1000 --max-p90-m 1000 >"$phase/track-join.json" 2>/dev/null || true
  for who in host join; do
    "$BIN" qa-track --log "$dir/$who-track.jsonl" --name CarBot --vehicle-demo --car-speed 8 --from-unix-ms "$from" --to-unix-ms "$to" \
      --center 50,0,0 --orbit-radius 10 --speed 2.2 --max-median-m 1000 --max-p90-m 1000 >"$phase/track-$who-car.json" 2>/dev/null || true
  done
  echo "$from $to" >"$phase/window.txt"
}

judge() { # <phase dir> <kind>
  echo
  if "${CHECK[@]}" "$1" "$2" | tee "$1/check.txt"; then RESULTS+=("$2: PASS"); else RESULTS+=("$2: FAIL"); FAILED+=("$2"); fi
  python3 -I -c 'import json,sys; s=json.load(open(sys.argv[1])); print("  relay stats:", {d: {k: s[d][k] for k in ("seen","forwarded","dropped","duplicated")} | {"reasons": s[d]["reasons"]} for d in ("c2s","s2c")})' "$1/stats.json" 2>/dev/null || true
}

HIGH_LATENCY_130MS='{"params":{"latency_ms":65,"jitter_ms":10,"loss":0.01,"reorder":0.005,"duplicate":0.002}}'

# ---------------------------------------------------------------- 1. high_latency_130ms
echo "=== 1. high_latency_130ms (65+-10 ms per direction, 1 % loss, seed 42)"
S1=$RUN/1-high-latency-130ms
start_session "$S1" lan 42
call_quiet set_params "$HIGH_LATENCY_130MS"
call_quiet reset_stats
start_clients "$S1"
sleep 3            # handshake and playback buffer
T0=$(ms)
sleep 5
snapshot "$S1" "$S1/phase" "$T0"
stop_session "$S1"
judge "$S1/phase" high_latency_130ms

# ---------------------------------------------------------------- 2. transatlantic, bad_wifi, corruption
echo
echo "=== 2. transatlantic (90+-8 ms) then bad_wifi (bursty loss), then 5 % bit flips"
S2=$RUN/2-profiles
start_session "$S2" transatlantic
start_clients "$S2"
sleep 3
call_quiet reset_stats
T0=$(ms)
sleep 5
snapshot "$S2" "$S2/transatlantic" "$T0"
judge "$S2/transatlantic" transatlantic

call_quiet set_profile '{"profile":"bad_wifi"}'
sleep 2.5           # the playback buffer re-fills at the new latency
call_quiet reset_stats
T0=$(ms)
sleep 5
snapshot "$S2" "$S2/bad_wifi" "$T0"
judge "$S2/bad_wifi" bad_wifi

mkdir -p "$S2/corrupt"
cp "$S2/host-live.json" "$S2/corrupt/before-host.json"
call_quiet set_profile '{"profile":"lan"}'
call_quiet set_params '{"params":{"corrupt":0.05}}'
sleep 2.5
call_quiet set_params '{"params":{"corrupt":0.0}}'
sleep 1
for w in host bot join carbot; do cp "$S2/$w-live.json" "$S2/corrupt/$w.json"; done
alive=""; for p in "${SESSION_PIDS[@]:0:1}" "${SESSION_PIDS[@]:2:3}"; do kill -0 "$p" 2>/dev/null && alive+="alive " || alive+="dead "; done
echo "$alive" >"$S2/corrupt/alive.txt"
call stats >"$S2/corrupt/stats.json"
stop_session "$S2"
judge "$S2/corrupt" corrupt

# ---------------------------------------------------------------- 3. outages
echo
echo "=== 3. outage: 3000 ms disconnect, then 9000 ms disconnect (130 ms RTT link)"
S3=$RUN/3-outage
start_session "$S3" lan 42
call_quiet set_params "$HIGH_LATENCY_130MS"
start_clients "$S3"
sleep 4
call_quiet reset_stats
call_quiet disconnect '{"duration_ms":3000}'
sleep 2.5
mkdir -p "$S3/short"
for w in host bot join carbot; do cp "$S3/$w-live.json" "$S3/short/outage-$w.json"; done
sleep 0.5          # the link comes back at 3.0 s
sleep 2            # playback buffer re-fills
T0=$(ms)
sleep 4
snapshot "$S3" "$S3/short" "$T0"
judge "$S3/short" outage_short

call_quiet reset_stats
call_quiet disconnect '{"duration_ms":9000}'
sleep 8.7          # past LOST_MS (8 s): clients go 'lost', the host forgets them
mkdir -p "$S3/long"
for w in host bot join carbot; do cp "$S3/$w-live.json" "$S3/long/outage-$w.json"; done
sleep 0.3          # link back at 9.0 s; Hello every 500 ms
sleep 3.5
T0=$(ms)
sleep 4
snapshot "$S3" "$S3/long" "$T0"
stop_session "$S3"
judge "$S3/long" outage_long

# ---------------------------------------------------------------- summary
echo
echo "=== summary ($RUN)"
for r in "${RESULTS[@]}"; do echo "  $r"; done
if [ "${#FAILED[@]}" -eq 0 ] && [ "${#RESULTS[@]}" -eq 6 ]; then
  echo "RESULT: PASS"
  exit 0
fi
echo "RESULT: FAIL (${FAILED[*]:-incomplete})"
exit 1
