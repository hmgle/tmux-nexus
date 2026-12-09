#!/usr/bin/env bash
# tmux-nexus plugin entry point.

CURRENT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/utils.sh
source "$CURRENT_DIR/scripts/utils.sh"

tnx_set_option_literal() {
    local option="$1"
    local value="$2"
    # tmux treats a trailing unescaped ';' on a CLI argument as a command separator.
    case "$value" in
        *';') value="${value%;}\\;" ;;
    esac
    tmux set-option -gq "$option" "$value"
}

tnx_expected_version() {
    local manifest="$CURRENT_DIR/Cargo.toml"
    [ -r "$manifest" ] || return 1
    local line
    while IFS= read -r line; do
        if [[ "$line" =~ ^version[[:space:]]*=[[:space:]]*\"([^\"]+)\" ]]; then
            printf '%s\n' "${BASH_REMATCH[1]}"
            return 0
        fi
    done < "$manifest"
    return 1
}

tnx_source_is_newer() {
    local bin="$1"
    [ -d "$CURRENT_DIR/src" ] || return 1
    find "$CURRENT_DIR/src" "$CURRENT_DIR/Cargo.toml" "$CURRENT_DIR/Cargo.lock" \
        -type f -newer "$bin" -print -quit 2>/dev/null | grep -q .
}

tnx_is_current_exec() {
    local bin="$1"
    local expected_version="$2"
    local version_output
    [ -n "$bin" ] && [ -x "$bin" ] || return 1
    [ -n "$expected_version" ] || return 1
    version_output="$("$bin" --version 2>/dev/null)" || return 1
    [ "${version_output##* }" = "$expected_version" ] || return 1
    ! tnx_source_is_newer "$bin"
}

tnx_resolve_exec() {
    if [ -n "${TNX_BIN:-}" ] && [ -x "$TNX_BIN" ]; then
        printf '%s\n' "$TNX_BIN"
        return
    fi
    local expected_version=""
    expected_version="$(tnx_expected_version 2>/dev/null || true)"
    local candidate
    for candidate in \
        "$CURRENT_DIR/target/release/tnx" \
        "$CURRENT_DIR/target/debug/tnx" \
        "$CURRENT_DIR/bin/tnx"; do
        if tnx_is_current_exec "$candidate" "$expected_version"; then
            printf '%s\n' "$candidate"
            return
        fi
    done
    printf '%s\n' "$CURRENT_DIR/tnx"
}

tnx_exec="$(tnx_resolve_exec)"

# shellcheck disable=SC2016
prompt_search_command='s=$(tmux show-option -gqv @tmux_nexus_prompt_script) && exec "$s" all #{client_pid} "" #{q:client_name}'
# shellcheck disable=SC2016
pane_prompt_search_command='s=$(tmux show-option -gqv @tmux_nexus_prompt_script) && exec "$s" pane #{client_pid} #{pane_id} #{q:client_name}'
motion_command="$(tnx_shell_quote "$CURRENT_DIR/scripts/motion-s.sh") #{client_pid} #{window_id} #{q:client_name}"
motion2_command="$(tnx_shell_quote "$CURRENT_DIR/scripts/motion-s2.sh") #{client_pid} #{window_id} #{q:client_name}"

launch_key=$(tmux show-option -gqv "@tmux_nexus_launch_key" 2>/dev/null)
launch_key="${TNX_LAUNCH_KEY:-${launch_key:-g}}"
pane_key=$(tmux show-option -gqv "@tmux_nexus_pane_key" 2>/dev/null)
pane_key="${TNX_PANE_KEY:-$pane_key}"
motion_key=$(tmux show-option -gqv "@tmux_nexus_motion_key" 2>/dev/null)
motion_key="${TNX_MOTION_KEY:-${motion_key:-s}}"
motion2_key=$(tmux show-option -gqv "@tmux_nexus_motion2_key" 2>/dev/null)
motion2_key="${TNX_MOTION2_KEY:-${motion2_key:-}}"
if [ "${TNX_MANAGER_KEY+x}" = x ]; then
    manager_key="$TNX_MANAGER_KEY"
elif tmux show-option -g "@tmux_nexus_manager_key" >/dev/null 2>&1; then
    manager_key=$(tmux show-option -gqv "@tmux_nexus_manager_key" 2>/dev/null)
else
    manager_key="F"
fi

popup_width=$(tmux show-option -gqv "@tmux_nexus_popup_width" 2>/dev/null)
popup_width="${TNX_POPUP_WIDTH:-${popup_width:-80%}}"
popup_height=$(tmux show-option -gqv "@tmux_nexus_popup_height" 2>/dev/null)
popup_height="${TNX_POPUP_HEIGHT:-${popup_height:-60%}}"
manager_popup_width=$(tmux show-option -gqv "@tmux_nexus_manager_popup_width" 2>/dev/null)
manager_popup_width="${TNX_MANAGER_POPUP_WIDTH:-${manager_popup_width:-86%}}"
manager_popup_height=$(tmux show-option -gqv "@tmux_nexus_manager_popup_height" 2>/dev/null)
manager_popup_height="${TNX_MANAGER_POPUP_HEIGHT:-${manager_popup_height:-58%}}"

motion_copy_mode_no_prefix=$(tmux show-option -gqv "@tmux_nexus_motion_copy_mode_no_prefix" 2>/dev/null)
motion_copy_mode_no_prefix="${motion_copy_mode_no_prefix:-${TNX_MOTION_COPY_MODE_NO_PREFIX:-0}}"
prompt_query=$(tmux show-option -gqv "@tmux_nexus_prompt_query" 2>/dev/null)
prompt_query="${prompt_query:-${TNX_PROMPT_QUERY:-0}}"

case "$prompt_query" in
    1|true|yes|on)
        tnx_set_option_literal "@tmux_nexus_bin" "$CURRENT_DIR/tnx"
        tnx_set_option_literal "@tmux_nexus_prompt_script" "$CURRENT_DIR/scripts/search-prompt.sh"
        tmux bind-key "$launch_key" run-shell "$prompt_search_command"
        ;;
    *)
        tmux bind-key "$launch_key" \
            set-option -gqF @tnx_origin_pane '#{pane_id}' '\;' \
            display-popup -E \
            -w "$popup_width" -h "$popup_height" \
            -T " tmux-nexus search " \
            "$tnx_exec" search --in-popup
        ;;
esac

if [ -n "$pane_key" ]; then
    case "$prompt_query" in
        1|true|yes|on)
            tmux bind-key "$pane_key" run-shell "$pane_prompt_search_command"
            ;;
        *)
            tmux bind-key "$pane_key" \
                set-option -gqF @tnx_origin_pane '#{pane_id}' '\;' \
                display-popup -E \
                -w "$popup_width" -h "$popup_height" \
                -T " tmux-nexus search " \
                "$tnx_exec" search --in-popup --scope pane
            ;;
    esac
fi

if [ -n "$motion_key" ]; then
    tmux bind-key "$motion_key" run-shell "$motion_command"
fi

if [ -n "$motion2_key" ]; then
    tmux bind-key "$motion2_key" run-shell "$motion2_command"
fi

if [ -n "$manager_key" ]; then
    tmux bind-key "$manager_key" \
        set-option -gqF @tnx_origin_pane '#{pane_id}' '\;' \
        display-popup -E \
        -w "$manager_popup_width" -h "$manager_popup_height" \
        -T " tmux-nexus " \
        "$tnx_exec" manage --in-popup
fi

case "$motion_copy_mode_no_prefix" in
    1|true|yes|on)
        mode_keys=$(tmux show-option -gqv mode-keys 2>/dev/null)
        if [ "$mode_keys" = "vi" ]; then
            copy_mode_table="copy-mode-vi"
        else
            copy_mode_table="copy-mode"
        fi
        if [ -n "$motion_key" ]; then
            tmux bind-key -T "$copy_mode_table" "$motion_key" run-shell "$motion_command"
        fi
        if [ -n "$motion2_key" ]; then
            tmux bind-key -T "$copy_mode_table" "$motion2_key" run-shell "$motion2_command"
        fi
        ;;
esac

if [ -z "$(tmux show-option -gqv "@tnx_loaded")" ]; then
    tmux set-option -g "@tnx_loaded" "1"
    loaded_message="tmux-nexus loaded: Prefix+$launch_key search"
    if [ -n "$manager_key" ]; then
        loaded_message="$loaded_message, Prefix+$manager_key manage"
    fi
    if [ -n "$motion_key" ]; then
        loaded_message="$loaded_message, Prefix+$motion_key motion"
    fi
    tmux display-message "$loaded_message" 2>/dev/null || :
fi
