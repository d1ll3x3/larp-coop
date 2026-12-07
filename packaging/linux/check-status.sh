#!/usr/bin/env bash
# Status of the v21 shared file between larp_coop.dll and coop-client.
# Usage: ./check-status.sh [--once] [--json]
source "$(dirname "$(readlink -f "$0")")/common.sh"
"$CLIENT_BIN" inspect "$@"
