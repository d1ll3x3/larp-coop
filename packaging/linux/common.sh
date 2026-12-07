# Sourced by the larp-coop v2 launch scripts (not run by itself).
set -uo pipefail
HERE=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
SERVER_BIN="$HERE/coop-server"
CLIENT_BIN="$HERE/coop-client"
[ -x "$SERVER_BIN" ] || { echo "Cannot find $SERVER_BIN (extract the whole package)."; exit 1; }
[ -x "$CLIENT_BIN" ] || { echo "Cannot find $CLIENT_BIN (extract the whole package)."; exit 1; }
# The file shared with the game: LARP_COOP_IPC if set, else /tmp/larp-coop-v2.ipc
# (the same file Proton sees as Z:\tmp\larp-coop-v2.ipc). See README-LINUX.md.
if [ -n "${LARP_COOP_IPC:-}" ]; then
  echo "Shared file: $LARP_COOP_IPC (LARP_COOP_IPC)" >&2
else
  echo "Shared file: /tmp/larp-coop-v2.ipc (default)" >&2
fi
CHILDREN=()
cleanup() {
  for p in "${CHILDREN[@]:-}"; do [ -n "$p" ] && kill -TERM "$p" 2>/dev/null; done
  for p in "${CHILDREN[@]:-}"; do [ -n "$p" ] && wait "$p" 2>/dev/null; done
}
trap cleanup EXIT
trap 'exit 130' INT TERM
show_ips() {
  echo "Give the other players ONE of these addresses and the secret:"
  if command -v tailscale >/dev/null 2>&1 && ip4=$(tailscale ip -4 2>/dev/null) && [ -n "$ip4" ]; then
    echo "   Tailscale (recommended): $ip4"
  else
    echo "   Tailscale: not installed or not logged in (recommended: https://tailscale.com)"
  fi
  local lan
  lan=$(ip -4 -o addr show scope global 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | tr '\n' ' ')
  [ -n "$lan" ] && echo "   Local network: $lan"
  echo "   Public IP: your router's (forward UDP ${LARP_COOP_PORT:-27060} to this PC)"
}
