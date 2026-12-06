#!/usr/bin/env bash
# Solo test: a local host (primary) and a bot (secondary) orbiting the player.
# Start the game with larp and the DLL; within about 10 s you will see the bot. Ctrl+C stops both.
source "$(dirname "$(readlink -f "$0")")/common.sh"
"$BIN" host --bind 127.0.0.1 --port "${LARP_COOP_PORT:-27060}" --secret local-test --name Player1 --role primary &
CHILDREN+=($!)
sleep 1
"$BIN" bot --target "127.0.0.1:${LARP_COOP_PORT:-27060}" --secret local-test --name CoopBot --role secondary "$@" &
CHILDREN+=($!)
echo "Host and bot running. Status: ./check-status.sh   (Ctrl+C here to stop)"
wait -n "${CHILDREN[@]}"
