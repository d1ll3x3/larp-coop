#!/usr/bin/env bash
# Host a local coop-server and connect your local coop-client in 1 step.
# Usage: ./host-primary.sh [secret]
source "$(dirname "$(readlink -f "$0")")/common.sh"
PORT=${LARP_COOP_PORT:-27060}
DEFAULT_SECRET=${LARP_COOP_SECRET:-change-this-secret}
SECRET=${1:-}
if [ -z "$SECRET" ]; then
  read -rp "Session secret [Enter = $DEFAULT_SECRET]: " SECRET || true
  SECRET=${SECRET:-$DEFAULT_SECRET}
fi
show_ips
echo "UDP port $PORT. Starting coop-server + coop-client (Ctrl+C to quit)."
"$SERVER_BIN" --bind "0.0.0.0:$PORT" --secret "$SECRET" --max-players "${LARP_COOP_MAX_PLAYERS:-4}" \
  --clock-start "${LARP_COOP_CLOCK:-12:00}" --weather "${LARP_COOP_WEATHER:-clear}" --log "$HERE/server.log" &
CHILDREN+=($!)
sleep 0.3
"$CLIENT_BIN" --server "127.0.0.1:$PORT" --secret "$SECRET" --name "${LARP_COOP_NAME:-Player1}" \
  --role "${LARP_COOP_ROLE:-primary}" --log "$HERE/client.log" &
CHILDREN+=($!)
wait "${CHILDREN[1]}"
