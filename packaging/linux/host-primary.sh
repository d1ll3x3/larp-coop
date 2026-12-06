#!/usr/bin/env bash
# Host the session (you play the primary protagonist).  Usage: ./host-primary.sh [secret]
source "$(dirname "$(readlink -f "$0")")/common.sh"
DEFAULT_SECRET=${LARP_COOP_SECRET:-change-this-secret}
SECRET=${1:-}
if [ -z "$SECRET" ]; then
  read -rp "Session secret [Enter = $DEFAULT_SECRET]: " SECRET || true
  SECRET=${SECRET:-$DEFAULT_SECRET}
fi
show_ips
echo "UDP port 27060. Ctrl+C to quit."
"$BIN" host --port 27060 --secret "$SECRET" --name "${LARP_COOP_NAME:-Player1}" --role primary &
CHILDREN+=($!)
wait "${CHILDREN[0]}"
