#!/usr/bin/env bash

set -euo pipefail
unset TMUX TMUX_PANE

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/tnx-shell-test.XXXXXX")"
SOCKET="tnx-shell-test-$$"
REAL_TMUX="$(command -v tmux)"
cleanup() {
    "$REAL_TMUX" -L "$SOCKET" kill-server >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT

plugin="$TMP/plugin space'quote"
mkdir -p "$plugin/scripts" "$TMP/bin"
cp "$ROOT/tmux_nexus.tmux" "$plugin/tmux_nexus.tmux"
cp "$ROOT/tnx" "$plugin/tnx"
cp "$ROOT/scripts/"*.sh "$plugin/scripts/"

cat > "$TMP/bin/tmux" <<'EOF'
#!/usr/bin/env bash
exec "$TNX_TEST_REAL_TMUX" -L "$TNX_TEST_SOCKET" "$@"
EOF
chmod +x "$TMP/bin/tmux"
export TNX_TEST_REAL_TMUX="$REAL_TMUX"
export TNX_TEST_SOCKET="$SOCKET"
export PATH="$TMP/bin:$PATH"

"$REAL_TMUX" -L "$SOCKET" -f /dev/null new-session -d -s quote 'sleep 60'
"$REAL_TMUX" -L "$SOCKET" set-option -g @tmux_nexus_pane_key /
TNX_LAUNCH_KEY=G TNX_MOTION_KEY=M TNX_MOTION2_KEY=N bash "$plugin/tmux_nexus.tmux"

bindings="$("$REAL_TMUX" -L "$SOCKET" list-keys -T prefix)"
search_binding="$(printf '%s\n' "$bindings" | grep -E 'prefix[[:space:]]+G[[:space:]].*display-popup.*search --in-popup')"
pane_binding="$(printf '%s\n' "$bindings" | grep -E 'prefix[[:space:]]+/[[:space:]].*display-popup.*search --in-popup --scope pane')"
motion_binding="$(printf '%s\n' "$bindings" | grep -E 'prefix[[:space:]]+M[[:space:]].*motion-s.sh')"
motion2_binding="$(printf '%s\n' "$bindings" | grep -E 'prefix[[:space:]]+N[[:space:]].*motion-s2.sh')"
manager_binding="$(printf '%s\n' "$bindings" | grep -E 'prefix[[:space:]]+F[[:space:]].*display-popup.*manage --in-popup')"
printf '%s\n' "$search_binding" | grep -Fq "plugin space'quote/tnx"
printf '%s\n' "$search_binding" | grep -Fq '@tnx_origin_pane'
printf '%s\n' "$pane_binding" | grep -Fq "plugin space'quote/tnx"
printf '%s\n' "$pane_binding" | grep -Fq 'search --in-popup --scope pane'
printf '%s\n' "$motion_binding" | grep -Fq 'plugin\\ space'
printf '%s\n' "$motion_binding" | grep -Fq 'quote/scripts/motion-s.sh'
printf '%s\n' "$motion2_binding" | grep -Fq 'plugin\\ space'
printf '%s\n' "$motion2_binding" | grep -Fq 'quote/scripts/motion-s2.sh'
printf '%s\n' "$manager_binding" | grep -Fq "plugin space'quote/tnx"
printf '%s\n' "$manager_binding" | grep -Fq 'manage --in-popup'

TNX_PANE_KEY=P bash "$plugin/tmux_nexus.tmux"
pane_env_binding="$("$REAL_TMUX" -L "$SOCKET" list-keys -T prefix |
    grep -E 'prefix[[:space:]]+P[[:space:]].*display-popup.*search --in-popup --scope pane')"
printf '%s\n' "$pane_env_binding" | grep -Fq "plugin space'quote/tnx"

TNX_PROMPT_QUERY=1 TNX_LAUNCH_KEY=Q TNX_PANE_KEY=W bash "$plugin/tmux_nexus.tmux"
prompt_bindings="$("$REAL_TMUX" -L "$SOCKET" list-keys -T prefix)"
prompt_search_binding="$(printf '%s\n' "$prompt_bindings" |
    grep -E 'prefix[[:space:]]+Q[[:space:]].*run-shell.*@tmux_nexus_prompt_script')"
pane_prompt_binding="$(printf '%s\n' "$prompt_bindings" |
    grep -E 'prefix[[:space:]]+W[[:space:]].*run-shell.*@tmux_nexus_prompt_script')"
[ "$("$REAL_TMUX" -L "$SOCKET" show-option -gqv @tmux_nexus_bin)" = "$plugin/tnx" ]
[ "$("$REAL_TMUX" -L "$SOCKET" show-option -gqv @tmux_nexus_prompt_script)" = "$plugin/scripts/search-prompt.sh" ]
printf '%s\n' "$prompt_search_binding" | grep -Fq 'all #{client_pid}'
printf '%s\n' "$pane_prompt_binding" | grep -Fq 'pane #{client_pid} #{pane_id}'

"$REAL_TMUX" -L "$SOCKET" unbind-key F
"$REAL_TMUX" -L "$SOCKET" set-option -g @tmux_nexus_manager_key ''
bash "$plugin/tmux_nexus.tmux"
if "$REAL_TMUX" -L "$SOCKET" list-keys -T prefix | \
    grep -Eq 'prefix[[:space:]]+F[[:space:]].*tnx manage'; then
    echo "shell quoting: empty manager key still created a binding" >&2
    exit 1
fi

# Verify tmux_nexus.tmux binds directly to a fresh matching binary and falls back
# to the tnx launcher when the binary is stale or has a mismatched version.
"$REAL_TMUX" -L "$SOCKET" set-option -gu @tmux_nexus_manager_key
mkdir -p "$plugin/src" "$plugin/target/release"
printf 'version = "9.9.9"\n' > "$plugin/Cargo.toml"
printf 'pub fn stub() {}\n' > "$plugin/src/main.rs"
touch -t 202501010000 "$plugin/src/main.rs" "$plugin/Cargo.toml"
cat > "$plugin/target/release/tnx" <<'EOF'
#!/bin/sh
echo "tnx 9.9.9"
EOF
chmod +x "$plugin/target/release/tnx"
touch -t 202501020000 "$plugin/target/release/tnx"
bash "$plugin/tmux_nexus.tmux"
fresh_binding="$("$REAL_TMUX" -L "$SOCKET" list-keys -T prefix |
    grep -E 'prefix[[:space:]]+F[[:space:]].*display-popup.*manage --in-popup')"
printf '%s\n' "$fresh_binding" | grep -Fq "target/release/tnx"

# Newer source invalidates the direct binary binding and falls back to the launcher.
touch -t 202501030000 "$plugin/src/main.rs"
bash "$plugin/tmux_nexus.tmux"
stale_binding="$("$REAL_TMUX" -L "$SOCKET" list-keys -T prefix |
    grep -E 'prefix[[:space:]]+F[[:space:]].*display-popup.*manage --in-popup')"
if printf '%s\n' "$stale_binding" | grep -Fq "target/release/tnx"; then
    echo "shell quoting: stale binary was bound directly instead of falling back to launcher" >&2
    exit 1
fi
printf '%s\n' "$stale_binding" | grep -Fq "plugin space'quote/tnx"

# Version mismatch also falls back to the launcher even with a newer timestamp.
cat > "$plugin/target/release/tnx" <<'EOF'
#!/bin/sh
echo "tnx 0.1.0"
EOF
chmod +x "$plugin/target/release/tnx"
touch -t 202501040000 "$plugin/target/release/tnx"
bash "$plugin/tmux_nexus.tmux"
mismatch_binding="$("$REAL_TMUX" -L "$SOCKET" list-keys -T prefix |
    grep -E 'prefix[[:space:]]+F[[:space:]].*display-popup.*manage --in-popup')"
if printf '%s\n' "$mismatch_binding" | grep -Fq "target/release/tnx"; then
    echo "shell quoting: version-mismatched binary was bound directly" >&2
    exit 1
fi
printf '%s\n' "$mismatch_binding" | grep -Fq "plugin space'quote/tnx"

command_path="$TMP/command space'quote"
cat > "$command_path" <<'EOF'
#!/bin/sh
printf 'quoted command ran\n'
EOF
chmod +x "$command_path"
# shellcheck source=../scripts/utils.sh
source "$ROOT/scripts/utils.sh"
quoted="$(tnx_shell_quote "$command_path")"
[ "$(sh -c "$quoted")" = "quoted command ran" ]

echo "shell quoting tests passed"
