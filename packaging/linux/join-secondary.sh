#!/usr/bin/env bash
# Connect your local coop-client to a coop-server.
# Usage: ./join-secondary.sh [server[:port]] [secret]
source "$(dirname "$(readlink -f "$0")")/common.sh"
HOSTIP=${1:-}
SECRET=${2:-}
[ -n "$HOSTIP" ] || read -rp "Server address (Tailscale 100.x.y.z or public IP): " HOSTIP || true
[ -n "$HOSTIP" ] || { echo "The server address is missing."; exit 1; }
[ -n "$SECRET" ] || read -rp "Session secret (the same as the server's): " SECRET || true
[ -n "$SECRET" ] || { echo "The session secret is missing."; exit 1; }
case "$HOSTIP" in *:*) TARGET=$HOSTIP ;; *) TARGET="$HOSTIP:${LARP_COOP_PORT:-27060}" ;; esac
echo "Connecting to $TARGET. Ctrl+C to quit."
"$CLIENT_BIN" --server "$TARGET" --secret "$SECRET" --name "${LARP_COOP_NAME:-Player2}" \
  --role "${LARP_COOP_ROLE:-auto}" --log "$HERE/client.log" &
CHILDREN+=($!)
wait "${CHILDREN[0]}"
