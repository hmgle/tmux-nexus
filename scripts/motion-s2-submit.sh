#!/usr/bin/env bash
# Combine prompted motion characters and launch two-character motion mode.

set -o pipefail

CURRENT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
client_pid="${1:-}"
target_window="${2:-}"
target_client="${3:-}"

if [ -z "$client_pid" ] || [ -z "$target_window" ]; then
    exit 0
fi

query_option="@tmux_nexus_motion_query_$client_pid"
second_option="@tmux_nexus_motion_query_second_$client_pid"
first=$(tmux show-option -gqv "$query_option" 2>/dev/null)
second=$(tmux show-option -gqv "$second_option" 2>/dev/null)

tmux set-option -gu "$second_option" 2>/dev/null || :

if [ -z "$first" ] || [ -z "$second" ]; then
    exit 0
fi

combined="$first$second"
# tmux treats a trailing unescaped ';' on a CLI argument as a command separator.
case "$combined" in
    *';') combined="${combined%;}\\;" ;;
esac
tmux set-option -gq "$query_option" "$combined"
"$CURRENT_DIR/scripts/motion-run.sh" s2 "$client_pid" "$target_window" "$target_client"
