#!/usr/bin/env bash

set -euo pipefail
unset TMUX TMUX_PANE
unset TNX_MANAGER_PREVIEW_WIDTH TNX_MANAGER_POPUP_WIDTH TNX_MANAGER_POPUP_HEIGHT

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${TNX_BIN:-$ROOT/target/debug/tnx}"
[ -x "$BIN" ] || { echo "manager integration: build tnx first" >&2; exit 1; }

SOCKET="tnx-manager-$$-$RANDOM"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/tnx-manager.XXXXXX")"
cleanup() {
    tmux -L "$SOCKET" kill-server >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT

mkdir -p "$TMP/bin"
# Failing stubs prove zero runtime dependency on fzf or fzf-tmux.
for tool in fzf fzf-tmux; do
    cat > "$TMP/bin/$tool" <<EOF
#!/usr/bin/env bash
echo "unexpected $tool invocation" >&2
exit 99
EOF
    chmod +x "$TMP/bin/$tool"
done

cat > "$TMP/bin/copyq" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$TNX_TEST_COPYQ_LOG"
case "${1:-}" in
    count)
        printf '2\n'
        ;;
    read)
        case "${2:-}" in
            0) printf 'copyq-line-one\ncopyq-line-two' ;;
            1) printf 'copyq-other' ;;
            *) exit 2 ;;
        esac
        ;;
    *) exit 2 ;;
esac
EOF
chmod +x "$TMP/bin/copyq"

pane_one="$(tmux -L "$SOCKET" -f /dev/null new-session -d -s manager -P -F '#{pane_id}' \
    "bash -lc 'printf ready-one; sleep 60'")"
pane_two="$(tmux -L "$SOCKET" split-window -d -t "$pane_one" -P -F '#{pane_id}' \
    "bash -lc 'printf ready-two; sleep 60'")"

run_manage_keys() {
    local keys="$1"
    shift
    printf '%b' "$keys" | PATH="$TMP/bin:$PATH" \
        TNX_TMUX_ARGS="-L $SOCKET" \
        TNX_TEST_COPYQ_LOG="$TMP/copyq.log" \
        TNX_MANAGER_PREVIEW=1 TNX_MANAGER_PREVIEW_FOLLOW=1 \
        TNX_MANAGER_CONFIRM="${TNX_MANAGER_CONFIRM:-0}" \
        "$BIN" manage "$@" >/dev/null
}

tmux -L "$SOCKET" select-pane -t "$pane_one"
run_manage_keys '\r' pane switch
[ "$(tmux -L "$SOCKET" display-message -p '#{pane_id}')" = "$pane_two" ]

# Preview width & popup size validation
tmux -L "$SOCKET" set-option -g @tmux_nexus_manager_preview_width '40%'
run_manage_keys '\x1b' pane switch
TNX_MANAGER_PREVIEW_WIDTH=60 run_manage_keys '\x1b' pane switch
if TNX_MANAGER_PREVIEW_WIDTH=100 run_manage_keys '\x1b' pane switch 2>"$TMP/width-error"; then
    echo "manager integration: accepted an invalid preview width" >&2
    exit 1
fi
grep -Fq 'TNX_MANAGER_PREVIEW_WIDTH' "$TMP/width-error"
tmux -L "$SOCKET" set-option -gu @tmux_nexus_manager_preview_width

if TNX_MANAGER_POPUP_WIDTH=bad run_manage_keys '\x1b' pane switch 2>"$TMP/popup-error"; then
    echo "manager integration: accepted an invalid popup width" >&2
    exit 1
fi
grep -Fq 'invalid manager popup size' "$TMP/popup-error"

pane_remote="$(tmux -L "$SOCKET" split-window -d -t "$pane_one" -P -F '#{pane_id}' \
    "env -i /bin/sh -c 'printf \"\\033]7;file://remote.example/path%%20B\\033\\\\\"; sleep 60'")"
sleep 0.2

tmux -L "$SOCKET" copy-mode -t "$pane_two"
run_manage_keys '' copy-mode cancel
[ "$(tmux -L "$SOCKET" display-message -p -t "$pane_two" '#{pane_in_mode}')" = 0 ]

tmux -L "$SOCKET" set-buffer -b manager-test 'manager-clipboard'
run_manage_keys 'manager-clipboard\r' clipboard buffer
sleep 0.1
tmux -L "$SOCKET" capture-pane -p -t "$pane_two" | grep -Fq manager-clipboard

run_manage_keys 'copyq-line-one\r' clipboard system
sleep 0.1
tmux -L "$SOCKET" capture-pane -p -t "$pane_two" | grep -Fq copyq-line-one
test "$(cat "$TMP/copyq.log")" = "$(printf 'count\nread 0\nread 1')"

run_manage_keys 'remote.example:/path B\r' pane switch
[ "$(tmux -L "$SOCKET" display-message -p '#{pane_id}')" = "$pane_remote" ]

tmux -L "$SOCKET" bind-key -T prefix C-g set-option -g @manager_binding_ran yes
run_manage_keys '@manager_binding_ran\r' keybinding
[ "$(tmux -L "$SOCKET" show-option -gqv @manager_binding_ran)" = yes ]

# Cancel leaves active pane unchanged
run_manage_keys '\x1b' pane switch
[ "$(tmux -L "$SOCKET" display-message -p '#{pane_id}')" = "$pane_remote" ]

# Multi-step session create + kill (with in-popup confirm tested too!)
run_manage_keys 'created-manager-session\r' session new
tmux -L "$SOCKET" has-session -t created-manager-session
TNX_MANAGER_CONFIRM=1 run_manage_keys 'created-manager-session\rn' session kill
tmux -L "$SOCKET" has-session -t created-manager-session
TNX_MANAGER_CONFIRM=1 run_manage_keys 'created-manager-session\ry' session kill
if tmux -L "$SOCKET" has-session -t created-manager-session 2>/dev/null; then
    echo "manager integration: session kill left the selected session alive" >&2
    exit 1
fi

tmux -L "$SOCKET" new-window -d -t manager -n old-manager-window 'sleep 60'
run_manage_keys 'old-manager-window\rrenamed-manager-window\r' window rename
[ "$(tmux -L "$SOCKET" list-windows -t manager -F '#{window_name}' | grep -c '^renamed-manager-window$')" = 1 ]
run_manage_keys 'renamed-manager-window\r' window kill
if tmux -L "$SOCKET" list-windows -t manager -F '#{window_name}' | \
    grep -q '^renamed-manager-window$'; then
    echo "manager integration: window kill left the selected window alive" >&2
    exit 1
fi

linked_window="$(tmux -L "$SOCKET" new-window -d -t manager \
    -n linked-manager-window -P -F '#{window_id}' 'sleep 60')"
tmux -L "$SOCKET" new-session -d -s linked-other 'sleep 60'
tmux -L "$SOCKET" link-window -s "$linked_window" -t linked-other:
linked_index="$(tmux -L "$SOCKET" display-message -p \
    -t "manager:$linked_window" '#{window_index}')"
run_manage_keys "manager:$linked_index: linked-manager-window\r" window kill
if tmux -L "$SOCKET" list-windows -t manager -F '#{window_name}' | \
    grep -q '^linked-manager-window$'; then
    echo "manager integration: selected window link was not removed" >&2
    exit 1
fi
if ! tmux -L "$SOCKET" list-windows -t linked-other -F '#{window_name}' | \
    grep -q '^linked-manager-window$'; then
    echo "manager integration: window kill removed the wrong linked window" >&2
    exit 1
fi
tmux -L "$SOCKET" kill-session -t linked-other

marker="$TMP/menu-ran"
TNX_MANAGER_MENU="mark\nprintf '%s' done > '$marker'\n" run_manage_keys 'mark\r' menu
for _ in $(seq 1 50); do
    [ -f "$marker" ] && break
    sleep 0.02
done
[ "$(cat "$marker")" = "done" ]

sleep 60 &
child_pid=$!
run_manage_keys " $child_pid \r" process terminate
for _ in $(seq 1 50); do
    ! kill -0 "$child_pid" 2>/dev/null && break
    sleep 0.02
done
if kill -0 "$child_pid" 2>/dev/null; then
    echo "manager integration: process signal did not terminate $child_pid" >&2
    exit 1
fi

tmux -L "$SOCKET" set-option -g @tmux_nexus_manager_key ''
doctor_out="$(PATH="$TMP/bin:$PATH" TNX_TMUX_ARGS="-L $SOCKET" "$BIN" doctor)"
printf '%s\n' "$doctor_out" | grep -Fq 'picker: native'
printf '%s\n' "$doctor_out" | grep -Fq 'manager: key= order='

echo "manager integration tests passed"
