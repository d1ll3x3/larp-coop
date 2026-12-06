#!/usr/bin/env bash
# Status of the file shared by the game and coop-bridge (Ctrl+C to quit).  Usage: ./check-status.sh [--once] [--json]
source "$(dirname "$(readlink -f "$0")")/common.sh"
"$BIN" inspect "$@"
