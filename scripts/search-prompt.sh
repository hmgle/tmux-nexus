#!/usr/bin/env bash
# Prompt for a search query with an isolated option and originating pane target.

set -euo pipefail

scope="${1:-all}"
client_pid="${2:-}"
target_pane="${3:-}"
target_client="${4:-}"
[ -n "$client_pid" ] || exit 0

query_option="@tmux_nexus_last_query_${client_pid}_$$_${RANDOM}"

case "$scope" in
    pane)
        prompt="pane history search:"
        case "$target_pane" in
            %[0-9]*)
                # Split '%' from the digits so command-prompt never treats '%1'..'%'9
                # as a prompt-response placeholder.
                scope_args="--scope pane --target '%'${target_pane#%}"
                ;;
            *)
                exit 0
                ;;
        esac
        ;;
    all)
        prompt="history search:"
        scope_args=""
        ;;
    *)
        exit 0
        ;;
esac

# Read @tmux_nexus_bin inside run-shell instead of embedding the path in the
# prompt template or using #{q:}, so '%1', '#W', quotes, and newlines stay intact.
# Unset the per-submission option on EXIT so startup or config errors cannot leak it.
template="set-option -gq $query_option \"%%%\"; run-shell -b \"trap 'tmux set-option -gu $query_option >/dev/null 2>&1 || :' EXIT; bin=\\\$(tmux show-option -gqv @tmux_nexus_bin) && \\\"\\\$bin\\\" search ${scope_args:+$scope_args }--query-option $query_option --require-query\""

cmd=(tmux command-prompt)
if [ -n "$target_client" ]; then
    cmd+=(-t "$target_client")
fi
cmd+=(-p "$prompt" -T search "$template")
exec "${cmd[@]}"
