# Manager popup startup

The pane switcher follows a direct, zero-`fzf` path:

```text
prefix + F -> set-option -gqF @tnx_origin_pane '#{pane_id}'
           -> tmux display-popup -E -> compiled tnx binary
           -> single tmux IPC (show-options + meta + list-panes)
           -> built-in Rust TUI (nucleo-matcher) + async cached preview
```

## Key optimizations

1. **Zero `fzf` / `fzf-tmux` dependency**: `tnx` renders its own native ANSI
   TUI picker (`src/picker/`) powered by `nucleo-matcher` directly inside tmux's
   `display-popup -E` PTY. No Go runtime startup, no FIFO/socket plumbing, no
   `BASH_FUNC_*%%` environment issues, and no `/bin/sh -c` preview wrapper.
2. **Direct popup keybinding**: `tmux_nexus.tmux` resolves the compiled `tnx`
   binary once at plugin load time and binds keys directly to
   `set-option -gqF @tnx_origin_pane '#{pane_id}' \; display-popup -E ...`,
   eliminating both `run-shell -b` and the Bash launcher on every keypress.
3. **Single tmux IPC for pane switching**: `tnx manage pane switch` combines
   `show-options -gq`, originating pane metadata, and `list-panes -a -F`
   (expanding `@tmux_nexus_manager_pane_format` server-side via `#{E:...}`) into
   one `tmux` client invocation.
4. **Non-blocking async previews with coalescing and cache**: The first frame
   (`pane>` and list) renders immediately without waiting for `capture-pane`; a
   dedicated background thread fetches and caches live pane/window/session/buffer
   previews directly via `execvp` (no shell quoting or temp JSON files).
5. **Single persistent popup across multi-step flows**: Category selection,
   action selection, item picking, text prompts (`session new`, `rename`), and
   `y/n` confirmation all stay inside the same popup session without closing and
   reopening.
6. **In-memory previews for history search and CopyQ**: `tnx search` streams
   parallel pane capture asynchronously while the popup is already open and
   renders previews directly from the in-memory `SearchIndex` (< 0.1 ms, zero
   disk writes, zero preview subprocesses).

## Configuration

- `@tmux_nexus_manager_popup_width` / `TNX_MANAGER_POPUP_WIDTH` (default `86%`)
- `@tmux_nexus_manager_popup_height` / `TNX_MANAGER_POPUP_HEIGHT` (default `58%`)
- `@tmux_nexus_manager_preview_width` / `TNX_MANAGER_PREVIEW_WIDTH` (default `50%`, 1–99)

## Terminal verification and measurements

Run the attached-client regression with an isolated tmux server and failing
`fzf`/`fzf-tmux` stubs in `PATH`:

```sh
cargo build --release --locked
TNX_BIN="$PWD/target/release/tnx" TNX_TEST_LAUNCH_MODE=direct \
  TNX_TEST_SAMPLES=20 TNX_TEST_PANES=143 \
  uv run --no-project python tests/manage-popup-integration.py
```

Local Linux measurements with `tmux next-3.9`, 143 panes, a 160x44 terminal,
86%x58% popup, and 50%-wide right preview:

| Path | First | Median | P95 | Max |
| --- | ---: | ---: | ---: | ---: |
| Original `fzf-tmux` wrapper (`0748ddb`) | 258.2 ms | 140.6 ms | — | 258.2 ms |
| Native `fzf --tmux` (`main`, `TNX_BIN` override) | — | 56.8–105.1 ms | 74.9–128.8 ms | — |
| **Native Rust TUI + direct `display-popup -E`** (`pane>`) | **56.4 ms** | **28.1 ms** | **53.3 ms** | **56.4 ms** |
| **Native Rust TUI + direct `display-popup -E`** (with preview) | — | **34.6 ms** | **59.5 ms** | — |
| Empty `display-popup -E` container floor (reference) | — | 19.0 ms | 33.9 ms | — |
