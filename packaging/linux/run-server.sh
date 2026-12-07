#!/usr/bin/env bash
# Run a dedicated headless coop-server (for a PC, LAN box, or VPS).
# Usage: ./run-server.sh [secret] [port]
source "$(dirname "$(readlink -f "$0")")/common.sh"
DEFAULT_SECRET=${LARP_COOP_SECRET:-change-this-secret}
SECRET=${1:-}
PORT=${2:-${LARP_COOP_PORT:-27060}}
if [ -z "$SECRET" ]; then
  read -rp "Session secret [Enter = $DEFAULT_SECRET]: " SECRET || true
  SECRET=${SECRET:-$DEFAULT_SECRET}
fi
show_ips
echo "Dedicated coop-server listening on UDP 0.0.0.0:$PORT (Ctrl+C to quit)."
"$SERVER_BIN" --bind "0.0.0.0:$PORT" --secret "$SECRET" --max-players "${LARP_COOP_MAX_PLAYERS:-4}" \
  --clock-start "${LARP_COOP_CLOCK:-12:00}" --weather "${LARP_COOP_WEATHER:-clear}" --log "$HERE/server.log" &
CHILDREN+=($!)
wait "${CHILDREN[0]}"
