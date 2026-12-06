#!/usr/bin/env bash
# Join the host's session (you play the secondary protagonist).  Usage: ./join-secondary.sh [host[:port]] [secret]
source "$(dirname "$(readlink -f "$0")")/common.sh"
HOSTIP=${1:-}
SECRET=${2:-}
[ -n "$HOSTIP" ] || read -rp "Host address (Tailscale 100.x.y.z or public IP): " HOSTIP || true
[ -n "$HOSTIP" ] || { echo "The host address is missing."; exit 1; }
[ -n "$SECRET" ] || read -rp "Session secret (the same as the host's): " SECRET || true
[ -n "$SECRET" ] || { echo "The session secret is missing."; exit 1; }
case "$HOSTIP" in *:*) TARGET=$HOSTIP ;; *) TARGET="$HOSTIP:27060" ;; esac
echo "Connecting to $TARGET as the secondary protagonist. Ctrl+C to quit."
"$BIN" join "$TARGET" --secret "$SECRET" --name "${LARP_COOP_NAME:-Player2}" --role secondary &
CHILDREN+=($!)
wait "${CHILDREN[0]}"
