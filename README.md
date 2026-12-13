# tmux-nexus

[![ci](https://github.com/hmgle/tmux-nexus/actions/workflows/shellcheck.yml/badge.svg)](https://github.com/hmgle/tmux-nexus/actions/workflows/shellcheck.yml)

A unified tmux search, motion, and workspace manager. Search visible text and
scrollback across panes, jump with on-screen motion hints, and manage sessions,
windows, panes, buffers, processes, commands, and key bindings from a built-in
Rust TUI picker running directly inside tmux popups — with **zero dependency on
`fzf`**.

The `tnx` Rust backend handles capture, indexing, search, preview, actions,
motion, and workspace management. The repository-level `tnx` launcher selects
a local build or installs a checksum-verified release binary when needed.

## Requirements

- `tmux` 3.3+ (uses `display-popup -E` directly; no `fzf` or `fzf-tmux` needed).
- `curl` or `wget` to download the prebuilt backend (only on first run). No Rust
  toolchain is required to use the plugin; install one only to build from source.
- Optional: `rg` for user workflows, and one clipboard helper (`pbcopy`,
  `wl-copy`, `xclip`, `xsel`, or `clip.exe`).
- Optional manager integrations: `copyq` for system clipboard history and
  `pstree` for process trees. Without CopyQ, the manager uses tmux buffers.

## Install

With TPM:

```tmux
set -g @plugin 'hmgle/tmux-nexus'
```

The wrapper `tnx` resolves the `tnx` backend in this order:

1. `$TNX_BIN`, if set to an executable.
2. A locally built binary (`target/release/tnx` or `target/debug/tnx`).
3. A current, previously downloaded binary (`bin/tnx`).
4. An optimized `cargo run --release` build when a Rust toolchain is present.
5. Otherwise, a prebuilt release binary is downloaded for your platform via
   `scripts/install-binary.sh` (checksum-verified) into `bin/tnx`.

Local and downloaded binaries are used only when their version matches
`Cargo.toml` and they are newer than the Rust sources. A plain tagged TPM
install therefore needs no toolchain: the first launch fetches the matching
prebuilt binary and caches it. Untagged source checkouts are never paired with a
release binary automatically; build those with Cargo instead. To prefetch a
tagged release explicitly (or in a post-install hook):

```sh
bash ~/.tmux/plugins/tmux-nexus/scripts/install-binary.sh
```

Set `TNX_AUTO_DOWNLOAD=0` to disable the download fallback, or `TNX_BIN=/path/to/tnx`
to use your own binary. For development, build the backend once:

```sh
cargo build --release
```

Manual install:

```tmux
run-shell /path/to/tmux-nexus/tmux_nexus.tmux
```

## Update

When installed with TPM, `prefix + U` or `update_plugins` updates the Git
checkout. The wrapper ignores stale local or cached binaries on the next run,
then rebuilds an optimized release binary with Cargo or downloads the binary
for an exact release tag. To avoid compilation latency on the first shortcut,
build the backend immediately after updating:

```sh
~/.tmux/plugins/tpm/bin/update_plugins tmux-nexus
cargo build --release --manifest-path ~/.tmux/plugins/tmux-nexus/Cargo.toml
```

If you use the prebuilt release binary, refresh the cached binary explicitly:

```sh
~/.tmux/plugins/tpm/bin/update_plugins tmux-nexus
rm -f ~/.tmux/plugins/tmux-nexus/target/release/tnx \
      ~/.tmux/plugins/tmux-nexus/target/debug/tnx
bash ~/.tmux/plugins/tmux-nexus/scripts/install-binary.sh --force
```

Reloading `~/.tmux.conf` is usually not required unless the tmux plugin entry
script or tmux options changed.

## Usage

Use `tnx` as the standalone CLI entry point. From the plugin or source
directory, run it as `./tnx`; from elsewhere, pass the full path. The tmux
binding calls the same launcher internally.

```sh
./tnx                       # interactive, all panes
./tnx error                 # pre-filter to matching records
./tnx --scope session error # current session only
./tnx --scope pane          # current pane only
./tnx --history-lines 5000  # limit scrollback captured per pane
./tnx --action copy token   # copy selected text
./tnx --print panic         # non-interactive print
./tnx --regex 'error|panic' # regex search
./tnx motion s a            # visible-pane 1-char jump
./tnx motion s2 he          # visible-pane 2-char jump
./tnx manage                # full tmux workspace manager
./tnx manage pane switch    # direct pane switcher
./tnx manage clipboard      # CopyQ/tmux buffer history
./tnx search --json -C 2 error          # headless structured search with context
./tnx ctl panes --procs --tail 5 --json # inspect panes, OSC 7 paths, processes, tags
./tnx ctl read %42 --tail 80 --json     # bounded/incremental pane capture
./tnx ctl send %42 --submit --json      # safe bracketed-paste delivery with guards
./tnx ctl wait %42 --until DONE --json  # wait for output, hook signal, idle, or exit
./tnx doctor                # dependency/config diagnostics
```

### Headless control (`tnx ctl` & `tnx search --json`)

For scripts and AI agents working inside tmux panes, `tnx` provides non-interactive,
structured commands that never open a popup or post tmux status messages:

| Command | Purpose |
| --- | --- |
| `tnx search --json [-C N] [--limit N] [--exclude-self] [--command CMD] [QUERY]` | Parallel cross-pane literal/regex search returning JSON hits with surrounding context lines |
| `tnx ctl panes [--scope all\|session\|window\|pane] [--command CMD] [--cwd SUBSTR] [--role ROLE] [--exclude-self] [--procs] [--tail N] [--json]` | List panes with local cwd, OSC 7 remote host/path, safety flags, `@tnx_role`/`@tnx_note` tags, `@tnj_*` hook state, optional process subtrees, and tail lines |
| `tnx ctl read <pane_id> [--tail N\|--visible\|--lines A..B\|--since CURSOR\|--after PAT] [--max-bytes N] [--json]` | Bounded or cursor-based incremental logical-line capture with `cursor` and `screen_hash` |
| `tnx ctl buffers <list\|get\|set\|delete>` | Inspect or exchange data through tmux paste buffers |
| `tnx ctl send <pane_id> [--text STR\|--file PATH\|--enter-only] [--submit] [--expect-cmd CMD] [--match-procs] [--expect-bracket-paste] [--dry-run] [--json]` | Guarded UTF-8 delivery via temporary named buffer + bracketed paste; rejects self-send, copy mode, dead/floating panes, `synchronize-panes`, and control characters by default |
| `tnx ctl wait <pane_id> [--until PAT\|--until-regex RE] [--hook] [--idle SEC] [--require-no-children] [--exit] [--since CURSOR] [--timeout SEC] [--json]` | Wait for output, `tmux-notify-jump` pane hook signals (`@tnj_seq` + `tmux wait-for`), screen stability, or pane exit. Exits `0` when satisfied, `1` on timeout (with diagnostic JSON), `2` on error |
| `tnx ctl spawn [--cwd DIR] [--window] [--horizontal\|--vertical] [--role ROLE] [--note NOTE] [--json] [-- CMD...]` | Spawn a detached pane/window without stealing focus, safely escaping `#` in directory paths |
| `tnx ctl tag <pane_id> [--role ROLE\|--clear-role] [--note NOTE\|--clear-note] [--json]` | Set or clear semantic `@tnx_role` / `@tnx_note` pane tags |

For agent input, use `--expect-cmd codex --match-procs --expect-bracket-paste`.
Only foreground jobs qualify, including common interpreter wrappers.
The paste check refuses delivery when tmux cannot report `bracket_paste_flag`
(as on tmux 3.4 and 3.5a). A dry run checks the same conditions.

Inside the native picker:

| Key | Action |
| --- | --- |
| `Enter` | Run the configured default action / confirm selection |
| `TAB` / `Shift-TAB` | Multi-select toggle (when multi-select is enabled) |
| `Up`/`Down`, `Ctrl-k`/`Ctrl-j`, `Ctrl-p`/`Ctrl-n` | Move selection (`PageUp`/`PageDown` to jump) |
| `Ctrl-/` or `Alt-p` | Toggle preview pane |
| `Ctrl-d`/`Ctrl-u`, `Alt-j`/`Alt-k`, `Shift-Up`/`Shift-Down` | Scroll preview pane (mouse wheel also works) |
| `Ctrl-y` | Copy selected history result text |
| `Ctrl-s` | Send selected history text to the originating pane |
| `Ctrl-p` | Print selected history text to stdout |
| `ESC` / `Ctrl-c` / `Ctrl-g` | Cancel |

Fuzzy queries support `nucleo-matcher` syntax (multi-term AND, `'exact`, `^prefix`, `suffix$`, `!negate`, smart case, and Unicode).

Motion mode:

| Key                      | Action                                                                                  |
| ------------------------ | --------------------------------------------------------------------------------------- |
| `Prefix+s`               | Prompt for one character, draw hints over visible panes, then jump to the selected hint |
| configured `motion2_key` | Prompt for two characters and jump to the selected matching pair                        |

The two-character binding is disabled by default. Set
`@tmux_nexus_motion2_key` to enable it.

Workspace manager:

| Category | Actions |
| --- | --- |
| `session` | switch, new, rename, detach, kill |
| `window` | switch, link, move, swap, rename, unlink/kill |
| `pane` | switch, break, join, swap, layout, kill, resize |
| `copy-mode` | select and execute copy-mode commands |
| `command` | insert a tmux command into `command-prompt` |
| `keybinding` | inspect and execute a configured key binding |
| `clipboard` | preview and paste CopyQ history or tmux buffers |
| `process` | top, pstree, TERM, KILL, INT, CONT, STOP, QUIT, HUP |
| `menu` | execute user-defined commands, optionally in a popup |

`Prefix+F` opens the manager. Destructive actions require confirmation by
default. TAB selects multiple targets for detach, kill, join, clipboard paste,
and process signals. Object actions use hidden tmux IDs, so custom formats may
contain spaces, colons, quotes, and duplicate display text safely.

## Configuration

Set options in tmux:

```tmux
set -g @tmux_nexus_launch_key "g"
set -g @tmux_nexus_pane_key "/"
set -g @tmux_nexus_default_action "jump"
set -g @tmux_nexus_scope "all"
set -g @tmux_nexus_prompt_query "0"
set -g @tmux_nexus_history_lines "0"
set -g @tmux_nexus_motion_key "s"
set -g @tmux_nexus_motion2_key "S"
set -g @tmux_nexus_motion_hints "asdghklqwertyuiopzxcvbnmfj;"
set -g @tmux_nexus_manager_key "F"
set -g @tmux_nexus_manager_popup_width "86%"
set -g @tmux_nexus_manager_popup_height "58%"
set -g @tmux_nexus_manager_confirm "1"
```

Or use environment variables:

```sh
TNX_DEFAULT_ACTION=copy ./tnx token
TNX_TMUX_ARGS='-L work' ./tnx --scope session error
```

Supported values:

| Option / env var                                                | Default                       | Values                                                  |
| --------------------------------------------------------------- | ----------------------------- | ------------------------------------------------------- |
| `launch_key` / `TNX_LAUNCH_KEY`                                 | `g`                           | tmux prefix binding                                     |
| `pane_key` / `TNX_PANE_KEY`                                     | empty                         | tmux prefix binding for current-pane search             |
| `scope` / `TNX_SCOPE`                                           | `all`                         | `all`, `session`, `pane`                                |
| `include_history` / `TNX_INCLUDE_HISTORY`                       | `1`                           | `1` or `0`                                              |
| `history_lines` / `TNX_HISTORY_LINES`                           | `0`                           | `0` for all history, or a positive line count           |
| `case` / `TNX_CASE`                                             | `smart`                       | `smart`, `sensitive`, `insensitive`                     |
| `join_wraps` / `TNX_JOIN_WRAPS`                                 | `1`                           | `1` or `0`                                              |
| `skip_blank` / `TNX_SKIP_BLANK`                                 | `1`                           | `1` or `0`                                              |
| `preview` / `TNX_PREVIEW`                                       | `1`                           | `1` or `0`                                              |
| `prompt_query` / `TNX_PROMPT_QUERY`                             | `0`                           | `1` asks for a query before capturing panes             |
| `default_action` / `TNX_DEFAULT_ACTION`                         | `jump`                        | `jump`, `copy`, `send`, `print`                         |
| `popup_width` / `TNX_POPUP_WIDTH`                               | `80%`                         | search popup width (cells or `%`)                       |
| `popup_height` / `TNX_POPUP_HEIGHT`                             | `60%`                         | search popup height (cells or `%`)                      |
| `preview_width` / `TNX_PREVIEW_WIDTH`                           | `55`                          | right preview width percentage (`1`–`99`)               |
| `motion_key` / `TNX_MOTION_KEY`                                 | `s`                           | tmux prefix binding for 1-character visible-pane motion |
| `motion2_key` / `TNX_MOTION2_KEY`                               | empty                         | tmux prefix binding for 2-character visible-pane motion |
| `motion_hints` / `TNX_MOTION_HINTS`                             | `asdghklqwertyuiopzxcvbnmfj;` | characters used for motion hints                        |
| `motion_case` / `TNX_MOTION_CASE`                               | `insensitive`                 | `smart`, `sensitive`, `insensitive`                     |
| `motion_smartsign` / `TNX_MOTION_SMARTSIGN`                     | `0`                           | `1` also matches shifted symbols such as `1` -> `!`     |
| `motion_copy_mode_no_prefix` / `TNX_MOTION_COPY_MODE_NO_PREFIX` | `0`                           | bind motion keys directly in copy-mode tables           |
| `motion_vertical_border` / `TNX_MOTION_VERTICAL_BORDER`         | `|`                           | vertical border used by the motion overlay               |
| `motion_horizontal_border` / `TNX_MOTION_HORIZONTAL_BORDER`     | `-`                           | horizontal border used by the motion overlay             |
| `motion_hint1_fg` / `TNX_MOTION_HINT1_FG`                       | `1;31`                        | SGR color for the first hint character                  |
| `motion_hint2_fg` / `TNX_MOTION_HINT2_FG`                       | `1;32`                        | SGR color for the second hint character                 |
| `motion_dim` / `TNX_MOTION_DIM`                                 | `2`                           | SGR color for dimmed pane borders                       |

Manager settings use `@tmux_nexus_manager_*` tmux options or
`TNX_MANAGER_*` environment variables:

| Setting | Default | Purpose |
| --- | --- | --- |
| `key` | `F` | tmux prefix binding; set it to an empty value to disable |
| `order` | `history|copy-mode|session|window|pane|command|keybinding|clipboard|process` | category order and visibility |
| `popup_width`, `popup_height` | `86%`, `58%` | manager popup width and height (cells or `%`) |
| `preview`, `preview_follow` | `1`, `1` | preview visibility and follow mode |
| `preview_width` | `50%` | right preview width, 1–99%; list uses the remaining width |
| `confirm` | `1` | confirm destructive actions inside the popup |
| `switch_current` | `0` | include the current object in switch lists |
| `session_format`, `window_format`, `pane_format` | tmux-aware defaults | custom list formats |
| `pane_remote` | `auto` | append an OSC 7 remote context to pane rows: `auto`, `always`, or `off` |
| `window_filter` | empty | tmux `list-windows -f` filter |
| `menu` | empty | label/command pairs |
| `menu_popup` | `0` | run menu commands in a popup |
| `menu_popup_width`, `menu_popup_height` | `50%`, `50%` | menu popup size |

### Remote pane directories over SSH

The pane picker can show the working directory reported by the application in
the pane through OSC 7. This is useful for SSH sessions, where
`#{pane_current_path}` remains the local directory in which `ssh` was started.
When `#{pane_path}` contains a `file://host/path` URI whose host differs from
the tmux host, the default `pane_remote=auto` mode appends a compact context such
as `[server:/path-B]`. The context is part of the picker display row, so it is
searchable. Local OSC 7 paths are hidden in `auto` mode; use
`@tmux_nexus_manager_pane_remote always` to show them or `off` to disable this
automatic context.

The automatic context is appended even when a custom `pane_format` is set. If
that custom format already includes `#{pane_path}`, the same information can
appear twice; set `@tmux_nexus_manager_pane_remote off` when the format manages
remote paths itself.

OSC 7 must be emitted by the shell running inside the pane. Configure it on the
local machine and on remote machines so the value is refreshed after entering
and leaving SSH. The value updates when a prompt is rendered and may otherwise
be stale. In particular, if only the remote shell emits OSC 7, the remote path
can remain visible after SSH exits until the local shell emits its next update.

The plugin and binary installer do not modify shell startup files. Add the
appropriate hook below to `~/.bashrc` or `~/.zshrc` yourself if your shell or
terminal integration does not already emit OSC 7. After changing a hook, reload
that shell's startup file or open a new shell; updating the plugin alone does
not update copied hooks.

For bash, the following hook preserves an existing `PROMPT_COMMAND` and URL
encodes the path:

```bash
__tmux_nexus_urlencode() {
    local LC_ALL=C value="$1" out= char i encoded
    for ((i = 0; i < ${#value}; i++)); do
        char=${value:i:1}
        case "$char" in
            [a-zA-Z0-9.~_-]|/) out+=$char ;;
            *) printf -v encoded '%%%02X' "'$char"; out+=$encoded ;;
        esac
    done
    printf '%s' "$out"
}

__tmux_nexus_osc7() {
    local status=$?
    printf '\033]7;file://%s%s\033\\' "$HOSTNAME" \
        "$(__tmux_nexus_urlencode "$PWD")"
    return "$status"
}

if declare -p PROMPT_COMMAND 2>/dev/null | grep -q 'declare -a'; then
    PROMPT_COMMAND+=(__tmux_nexus_osc7)
else
    PROMPT_COMMAND="__tmux_nexus_osc7${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi
```

For zsh, add this hook to `~/.zshrc`. It uses `zsh/system`'s `syswrite` to retry
interrupted and partial terminal writes, avoiding occasional
`__tmux_nexus_osc7:printf:2: write error: interrupt` diagnostics from `printf`.
If `zsh/system` is unavailable, directory reporting is skipped.

```zsh
autoload -Uz add-zsh-hook
__tmux_nexus_urlencode() {
    emulate -L zsh
    local LC_ALL=C value="$1" out= char i encoded
    for ((i = 1; i <= ${#value}; i++)); do
        char=${value[i]}
        case "$char" in
            [a-zA-Z0-9.~_-]|/) out+=$char ;;
            *) builtin printf -v encoded '%%%02X' "'$char"; out+=$encoded ;;
        esac
    done
    REPLY=$out
}

__tmux_nexus_osc7() {
    local exit_status=$?
    emulate -L zsh
    [[ -t 1 ]] || return "$exit_status"
    local REPLY
    __tmux_nexus_urlencode "$PWD"
    # syswrite retries EINTR and partial writes without forking a subprocess.
    syswrite -- $'\e]7;file://'"$HOST$REPLY"$'\e\\' || :
    return "$exit_status"
}

# Re-sourcing refreshes the functions; add-zsh-hook avoids duplicate entries.
if zmodload -F zsh/system b:syswrite 2>/dev/null; then
    add-zsh-hook precmd __tmux_nexus_osc7
else
    add-zsh-hook -d precmd __tmux_nexus_osc7
fi
```

This hook preserves the previous command's exit status, encodes paths byte by
byte regardless of the caller's shell options, and writes only when standard
output is a terminal. When replacing an older snippet, remove any surrounding
`if (( ! $+functions[__tmux_nexus_osc7] )); then ... fi` guard so reloading
`~/.zshrc` replaces the existing functions.

Fish and several terminal integrations emit OSC 7 on `fish_prompt` already;
enable that integration on both sides of an SSH connection if it is disabled.
The payload should be a percent-encoded `file://host/path` URI.

OSC 7 is application-controlled text. tmux-nexus uses it only for display and
search; it is never passed to a shell or used as a local working directory.
Nested tmux sessions consume OSC 7 unless the inner tmux is configured to
forward it. On tmux 3.3 or newer, opt in with:

```tmux
set -as terminal-features ',*:osc7'
```

Only the active pane's path is forwarded by nested tmux. Other terminal
multiplexers may not forward OSC 7.

Menu entries use the tmux-fzf-compatible format:

```tmux
set -g @tmux_nexus_manager_menu "foo\necho Hello\n\nstatus\ntmux display-message ready\n"
```

Direct bindings do not need compatibility scripts:

```tmux
bind-key f run-shell -b "~/.tmux/plugins/tmux-nexus/tnx manage pane switch"
bind-key y run-shell -b "~/.tmux/plugins/tmux-nexus/tnx manage clipboard"
```

### Direct manager bindings

For the lowest possible latency (skipping `run-shell` and the bash launcher),
bind directly to `display-popup -E` against the compiled binary:

```tmux
bind-key f set-option -gqF @tnx_origin_pane '#{pane_id}' \; \
  display-popup -E -w 86% -h 58% \
  "$HOME/.tmux/plugins/tmux-nexus/target/release/tnx" manage pane switch --in-popup
```

Manager pickers default to equal widths for the list and preview (50% / 50%).
Preview content wraps within the right-hand region.
To give the list 60% and the preview 40%, set:

```tmux
set -g @tmux_nexus_manager_preview_width "40%"
```

The equivalent environment variable is `TNX_MANAGER_PREVIEW_WIDTH=40%`, which
overrides the tmux option. Values from 1 to 99 are accepted, with or without `%`.
Changes take effect the next time a manager picker opens.

CLI flags override configuration for that run.

`pane_key` is disabled by default so the plugin does not replace tmux's existing
binding. When enabled, the plugin resolves `tnx` relative to its
own installation directory, so the binding does not depend on TPM's path.

Motion hints use the configured characters as a prefix-free key set. When a
common match produces more targets than one- or two-character hints can cover,
farther targets use longer hints instead of being dropped.

When `prompt_query` is enabled for the tmux binding, pressing the launch key
opens a tmux prompt first. Empty input cancels without capturing pane history.
This is useful for large tmux servers where opening an unfiltered all-pane
picker would capture and index more scrollback than needed.

## How It Works

1. `capture` lists panes in scope and captures them in parallel, using
   `history_lines` when a scrollback limit is configured.
2. The Rust backend builds a structured temporary index: pane snapshots plus
   record IDs for searchable lines. Joined wrapped text retains the physical
   grid coordinate used by tmux copy mode.
3. Search filters the in-memory index using literal matching by default, or
   regex matching with `--regex`.
4. The built-in Rust TUI picker (`nucleo-matcher`) displays compact rows inside
   a tmux `display-popup` and renders previews directly from the in-memory
   `SearchIndex` with zero temp files and zero preview subprocesses.
5. Actions call tmux directly to jump, copy, send, or print. Jump actions
   translate the snapshot's absolute history line into tmux copy-mode's
   bottom-relative position, avoiding ambiguity when text is duplicated.

Exact positions reflect the pane geometry captured when the picker opens.
Output appended afterward does not shift those coordinates, but scrollback
truncation or a resize that reflows wrapped lines before selection can invalidate
the snapshot. tmux copy mode scrolls without moving the cursor row, so jumps
scroll relative to the row the pane is already using and then walk the remaining
rows. On tmux versions before 3.7, joined wrapped lines use text-based
positioning because capture wrap flags are unavailable.

Motion mode uses a separate visible-screen path. It lists the panes in the
current tmux window once, starts their independent `capture-pane` commands
concurrently, and preserves pane order while collecting the results. It then
searches the visible text and draws an ANSI hint overlay in a borderless tmux
popup. On tmux versions with floating panes (detected via `new-pane`), motion
uses a temporary window to avoid popup-induced unzoom and content reflow. On
affected tmux master builds this can permanently discard lower rows, even when
the final pane dimensions and zoom flag are unchanged. See the
[tmux compatibility notes](docs/tmux-compatibility.md) for reproduction details
and the related upstream zoom rework. The temporary window is displayed only
after tmux has received its complete hint screen. It is removed after selection,
cancellation, client detachment, or switching to another window, without
renumbering existing windows or pulling the client back from another window.
Normal completion signals the supervisor immediately; switching back and
removing the hint window share one command sequence so the positioned cursor
is rendered without a second source-window redraw.
Motion refreshes the original panes before drawing the hints: after popup
creation on older tmux, or while the hint window is still hidden on newer tmux.
Selecting a target sends
the ordered window, pane, copy-mode, and cursor operations to tmux as one
command sequence instead of starting a tmux process for every cursor step.
Positioning keeps physical rows stable across wrapped continuations and tmux's
position-aware tab and wide-character cells, including when leading empty or
space/tab-only rows would otherwise make tmux snap to a later line's end.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
env -u TMUX -u TMUX_PANE cargo test --locked
cargo build --locked
shellcheck -x --source-path=SCRIPTDIR \
  tnx tmux_nexus.tmux scripts/*.sh tests/*.sh
bash tests/launcher.sh
bash tests/install-binary.sh
env -u TMUX -u TMUX_PANE bash tests/shell-quoting.sh
env -u TMUX -u TMUX_PANE bash tests/tmux-integration.sh
uv run --no-project python tests/motion-integration.py
env -u TMUX -u TMUX_PANE bash tests/manage-integration.sh
uv run --no-project python tests/manage-popup-integration.py
uv run --no-project python tests/ctl-integration.py
```

The tmux integration tests require only `tmux` (no `fzf` dependency; tests even
place failing `fzf`/`fzf-tmux` stubs first in `PATH`). Terminal tests use `uv`
and Python's standard library. Every test server uses its own explicit tmux
socket.

On tmux with floating panes, also run
`uv run --no-project python tests/motion-lifecycle.py` to exercise startup
failure, pane termination, detachment, and first-frame readiness. CI tests both
the system tmux popup backend and the window backend on pinned tmux 3.7c.

Use `./tnx doctor` to verify local dependencies and resolved
configuration.

## Inspired by

- [tmux-fzf](https://github.com/sainnhe/tmux-fzf)
- [tmux-easymotion](https://github.com/ddzero2c/tmux-easymotion)

## License

MIT. See [LICENSE](LICENSE).
