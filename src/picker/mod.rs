pub mod ansi;
pub mod input;
pub mod matcher;
pub mod preview;
pub mod render;
pub mod terminal;

use std::{
    collections::HashSet,
    env,
    ffi::OsString,
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use self::{
    input::{InputParser, KeyEvent},
    matcher::FuzzyEngine,
    preview::{PreviewController, PreviewProvider},
    render::{
        render_confirm_frame, render_picker_frame, render_prompt_frame, Layout, RenderParams,
    },
    terminal::{stdin_is_tty, TerminalGuard},
};
use crate::tmux;

pub use self::{matcher::PickerItem, preview::PreviewContent};

#[derive(Clone, Debug)]
pub struct PopupGeometry {
    pub width: String,
    pub height: String,
    pub x: Option<String>,
    pub y: Option<String>,
    pub title: Option<String>,
}

impl PopupGeometry {
    pub fn centered(width: impl Into<String>, height: impl Into<String>) -> Self {
        Self {
            width: width.into(),
            height: height.into(),
            x: None,
            y: None,
            title: None,
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// If running inside tmux without an interactive TTY (e.g., via `tmux run-shell`),
/// re-execute the current binary inside `tmux display-popup -E` with `--in-popup`.
/// Returns `Ok(true)` if the popup was spawned and finished, or `Ok(false)` if we
/// should continue executing in-process.
pub fn reexec_in_popup_if_needed(
    in_popup: bool,
    geometry: &PopupGeometry,
    extra_args: &[OsString],
    client: &tmux::TmuxClient,
) -> Result<bool> {
    if in_popup || stdin_is_tty() || env::var_os("TMUX").is_none() {
        return Ok(false);
    }

    let exe = env::current_exe().context("failed to resolve current executable")?;
    let mut popup_args: Vec<OsString> = vec![
        "display-popup".into(),
        "-E".into(),
        "-w".into(),
        geometry.width.clone().into(),
        "-h".into(),
        geometry.height.clone().into(),
    ];
    if let Some(x) = geometry.x.as_deref() {
        popup_args.push("-x".into());
        popup_args.push(x.into());
    }
    if let Some(y) = geometry.y.as_deref() {
        popup_args.push("-y".into());
        popup_args.push(y.into());
    }
    if let Some(title) = geometry.title.as_deref() {
        popup_args.push("-T".into());
        popup_args.push(title.into());
    }

    // Pass command + arguments directly to tmux display-popup (no intermediate /bin/sh!).
    popup_args.push(exe.into_os_string());
    popup_args.extend(extra_args.iter().cloned());
    popup_args.push("--in-popup".into());

    client.run(popup_args)?;
    Ok(true)
}

pub enum ItemSource {
    Ready(Vec<PickerItem>),
    Async(mpsc::Receiver<Result<Vec<PickerItem>>>),
}

pub struct PickerRequest {
    pub prompt: String,
    pub header: String,
    pub multi: bool,
    pub preview_visible: bool,
    pub preview_width: u8,
    pub preview_follow: bool,
    pub expect_ctrl_keys: Vec<char>,
    pub exit_if_empty: bool,
    pub items: ItemSource,
    pub preview: PreviewProvider,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PickerOutcome {
    Selected {
        ctrl_key: Option<char>,
        indices: Vec<usize>,
    },
    Cancelled,
}

/// Persistent TUI session that stays alive inside a single tmux popup across
/// multi-step manager flows (category -> action -> target -> prompt/confirm).
pub struct PickerSession {
    term: TerminalGuard,
    parser: InputParser,
    engine: FuzzyEngine,
    frame_buf: String,
    hl_scratch: Vec<u32>,
}

impl PickerSession {
    pub fn enter() -> Result<Self> {
        Ok(Self {
            term: TerminalGuard::enter()?,
            parser: InputParser::new(),
            engine: FuzzyEngine::new(),
            frame_buf: String::with_capacity(16384),
            hl_scratch: Vec::with_capacity(64),
        })
    }

    pub fn leave(&mut self) {
        self.term.leave();
    }

    pub fn choose(&mut self, req: PickerRequest) -> Result<PickerOutcome> {
        let mut items = Vec::new();
        let mut async_rx = None;
        match req.items {
            ItemSource::Ready(ready) => items = ready,
            ItemSource::Async(rx) => async_rx = Some(rx),
        }

        let mut query = String::new();
        let mut cursor = 0usize;
        let mut filtered: Vec<usize> = (0..items.len()).collect();
        let mut active = 0usize;
        let mut list_scroll = 0usize;
        let mut selected: HashSet<usize> = HashSet::new();
        let mut selected_order: Vec<usize> = Vec::new();

        let mut preview = PreviewController::new(req.preview);
        let mut show_preview = req.preview_visible && preview.has_provider();
        let mut preview_scroll_offset: isize = 0;

        if let Some(&first_pos) = filtered.first() {
            if show_preview {
                preview.select(Some(items[first_pos].index));
            }
        }

        let mut last_click: Option<(Instant, usize)> = None;
        let mut dirty = true;
        let mut layout = Layout::compute(
            self.term.size(),
            show_preview,
            req.preview_width,
            !req.header.is_empty(),
        );

        loop {
            // Check async item load completion.
            if let Some(rx) = async_rx.as_ref() {
                match rx.try_recv() {
                    Ok(Ok(loaded)) => {
                        if req.exit_if_empty && loaded.is_empty() {
                            return Ok(PickerOutcome::Cancelled);
                        }
                        items = loaded;
                        async_rx = None;
                        filtered = self.engine.filter(&query, &items);
                        active = 0;
                        list_scroll = 0;
                        preview_scroll_offset = 0;
                        if show_preview {
                            let target = filtered.first().map(|&p| items[p].index);
                            preview.select(target);
                        }
                        dirty = true;
                    }
                    Ok(Err(err)) => return Err(err),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        async_rx = None;
                        dirty = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }

            // Check async preview completion.
            if preview.poll_ready() {
                dirty = true;
            }

            if self.term.take_resized() {
                dirty = true;
            }

            if dirty {
                let size = self.term.size();
                layout = Layout::compute(
                    size,
                    show_preview,
                    req.preview_width,
                    !req.header.is_empty(),
                );
                adjust_scroll(active, &mut list_scroll, layout.list_height);
                let params = RenderParams {
                    size,
                    prompt: &req.prompt,
                    header: &req.header,
                    query: &query,
                    query_cursor: cursor,
                    items: &items,
                    filtered: &filtered,
                    active,
                    list_scroll,
                    selected: &selected,
                    loading: async_rx.is_some(),
                    show_preview,
                    preview_percent: req.preview_width,
                    preview_follow: req.preview_follow,
                    preview_scroll_offset,
                    preview_content: preview.content(),
                    preview_loading: preview.is_in_flight(),
                };
                let (new_layout, cursor_pos) = render_picker_frame(
                    &mut self.frame_buf,
                    &params,
                    &mut self.engine,
                    &mut self.hl_scratch,
                );
                layout = new_layout;
                self.term.write_frame(&self.frame_buf, cursor_pos)?;
                dirty = false;
            }

            // Wait for input (short poll when async items or preview are in flight).
            if !self.parser.has_ready_bytes() {
                let timeout = if async_rx.is_some() || preview.is_in_flight() {
                    8
                } else {
                    100
                };
                if !self.term.poll_readable(timeout)? {
                    continue;
                }
                let n = self.parser.read_more(&self.term)?;
                if n == 0 {
                    return Ok(PickerOutcome::Cancelled);
                }
            }

            let Some(event) = self.parser.next_event(&self.term)? else {
                continue;
            };

            let prev_active_item = filtered.get(active).map(|&p| items[p].index);
            let mut query_changed = false;

            match event {
                KeyEvent::Esc | KeyEvent::Ctrl('c') | KeyEvent::Ctrl('g') => {
                    return Ok(PickerOutcome::Cancelled);
                }
                KeyEvent::Enter => {
                    let indices =
                        collect_selection(&selected_order, &filtered, &items, active, req.multi);
                    if indices.is_empty() && async_rx.is_none() {
                        return Ok(PickerOutcome::Cancelled);
                    }
                    if !indices.is_empty() {
                        return Ok(PickerOutcome::Selected {
                            ctrl_key: None,
                            indices,
                        });
                    }
                }
                KeyEvent::Ctrl(ch) if req.expect_ctrl_keys.contains(&ch) => {
                    let indices =
                        collect_selection(&selected_order, &filtered, &items, active, req.multi);
                    if !indices.is_empty() {
                        return Ok(PickerOutcome::Selected {
                            ctrl_key: Some(ch),
                            indices,
                        });
                    }
                }
                KeyEvent::Ctrl('/') | KeyEvent::Alt('p') if preview.has_provider() => {
                    show_preview = !show_preview;
                    if show_preview {
                        preview.select(filtered.get(active).map(|&p| items[p].index));
                    }
                    dirty = true;
                }
                KeyEvent::Down | KeyEvent::Ctrl('j') | KeyEvent::Ctrl('n') => {
                    if !filtered.is_empty() {
                        active = (active + 1).min(filtered.len() - 1);
                        dirty = true;
                    }
                }
                KeyEvent::Up | KeyEvent::Ctrl('k') | KeyEvent::Ctrl('p') => {
                    if active > 0 {
                        active -= 1;
                        dirty = true;
                    }
                }
                KeyEvent::PageDown => {
                    if !filtered.is_empty() {
                        let step = layout.list_height.saturating_sub(1).max(1);
                        active = (active + step).min(filtered.len() - 1);
                        dirty = true;
                    }
                }
                KeyEvent::PageUp => {
                    let step = layout.list_height.saturating_sub(1).max(1);
                    active = active.saturating_sub(step);
                    dirty = true;
                }
                KeyEvent::Tab if req.multi => {
                    if let Some(&item_pos) = filtered.get(active) {
                        toggle_selected(&mut selected, &mut selected_order, items[item_pos].index);
                        if active + 1 < filtered.len() {
                            active += 1;
                        }
                        dirty = true;
                    }
                }
                KeyEvent::BackTab if req.multi => {
                    if let Some(&item_pos) = filtered.get(active) {
                        toggle_selected(&mut selected, &mut selected_order, items[item_pos].index);
                        active = active.saturating_sub(1);
                        dirty = true;
                    }
                }
                KeyEvent::Ctrl('d') | KeyEvent::Alt('j') | KeyEvent::ShiftDown => {
                    if show_preview {
                        preview_scroll_offset += (layout.rows / 4).max(1) as isize;
                        dirty = true;
                    }
                }
                KeyEvent::Ctrl('u') => {
                    if !query.is_empty() {
                        query.drain(..cursor);
                        cursor = 0;
                        query_changed = true;
                    } else if show_preview {
                        preview_scroll_offset -= (layout.rows / 4).max(1) as isize;
                        dirty = true;
                    }
                }
                KeyEvent::Alt('k') | KeyEvent::ShiftUp => {
                    if show_preview {
                        preview_scroll_offset -= (layout.rows / 4).max(1) as isize;
                        dirty = true;
                    }
                }
                KeyEvent::Left | KeyEvent::Ctrl('b') => {
                    cursor = prev_char_boundary(&query, cursor);
                    dirty = true;
                }
                KeyEvent::Right | KeyEvent::Ctrl('f') => {
                    cursor = next_char_boundary(&query, cursor);
                    dirty = true;
                }
                KeyEvent::Home | KeyEvent::Ctrl('a') => {
                    cursor = 0;
                    dirty = true;
                }
                KeyEvent::End | KeyEvent::Ctrl('e') => {
                    cursor = query.len();
                    dirty = true;
                }
                KeyEvent::Backspace => {
                    if cursor > 0 {
                        let prev = prev_char_boundary(&query, cursor);
                        query.drain(prev..cursor);
                        cursor = prev;
                        query_changed = true;
                    }
                }
                KeyEvent::Delete => {
                    if cursor < query.len() {
                        let next = next_char_boundary(&query, cursor);
                        query.drain(cursor..next);
                        query_changed = true;
                    }
                }
                KeyEvent::Ctrl('w') => {
                    let new_cursor = prev_word_boundary(&query, cursor);
                    if new_cursor < cursor {
                        query.drain(new_cursor..cursor);
                        cursor = new_cursor;
                        query_changed = true;
                    }
                }
                KeyEvent::Char(ch) => {
                    query.insert(cursor, ch);
                    cursor += ch.len_utf8();
                    query_changed = true;
                }
                KeyEvent::MouseClick { col, row } => {
                    if col < layout.list_width && row >= layout.list_start_row {
                        let clicked = list_scroll + (row - layout.list_start_row);
                        if clicked < filtered.len() {
                            let now = Instant::now();
                            let double_click = last_click.is_some_and(|(t, prev)| {
                                prev == clicked
                                    && now.duration_since(t) <= Duration::from_millis(350)
                            });
                            active = clicked;
                            last_click = Some((now, clicked));
                            dirty = true;
                            if double_click {
                                let indices = collect_selection(
                                    &selected_order,
                                    &filtered,
                                    &items,
                                    active,
                                    req.multi,
                                );
                                if !indices.is_empty() {
                                    return Ok(PickerOutcome::Selected {
                                        ctrl_key: None,
                                        indices,
                                    });
                                }
                            }
                        }
                    }
                }
                KeyEvent::MouseWheelUp { col, .. } => {
                    if show_preview && col >= layout.preview_col {
                        preview_scroll_offset -= 3;
                        dirty = true;
                    } else if active > 0 {
                        active = active.saturating_sub(1);
                        dirty = true;
                    }
                }
                KeyEvent::MouseWheelDown { col, .. } => {
                    if show_preview && col >= layout.preview_col {
                        preview_scroll_offset += 3;
                        dirty = true;
                    } else if !filtered.is_empty() {
                        active = (active + 1).min(filtered.len() - 1);
                        dirty = true;
                    }
                }
                _ => {}
            }

            if query_changed {
                filtered = self.engine.filter(&query, &items);
                active = 0;
                list_scroll = 0;
                dirty = true;
            }

            let next_active_item = filtered.get(active).map(|&p| items[p].index);
            if next_active_item != prev_active_item {
                preview_scroll_offset = 0;
                if show_preview {
                    preview.select(next_active_item);
                }
            }
        }
    }

    pub fn prompt_text(&mut self, prompt: &str, header: &str) -> Result<Option<String>> {
        let mut value = String::new();
        let mut cursor = 0usize;
        let mut dirty = true;

        loop {
            if self.term.take_resized() {
                dirty = true;
            }
            if dirty {
                let size = self.term.size();
                let cursor_pos =
                    render_prompt_frame(&mut self.frame_buf, size, prompt, header, &value, cursor);
                self.term.write_frame(&self.frame_buf, cursor_pos)?;
                dirty = false;
            }

            if !self.parser.has_ready_bytes() {
                if !self.term.poll_readable(100)? {
                    continue;
                }
                if self.parser.read_more(&self.term)? == 0 {
                    return Ok(None);
                }
            }
            let Some(event) = self.parser.next_event(&self.term)? else {
                continue;
            };
            match event {
                KeyEvent::Esc | KeyEvent::Ctrl('c') | KeyEvent::Ctrl('g') => {
                    return Ok(None);
                }
                KeyEvent::Enter => {
                    let trimmed = value.trim().to_string();
                    return Ok((!trimmed.is_empty()).then_some(trimmed));
                }
                KeyEvent::Left | KeyEvent::Ctrl('b') => {
                    cursor = prev_char_boundary(&value, cursor);
                    dirty = true;
                }
                KeyEvent::Right | KeyEvent::Ctrl('f') => {
                    cursor = next_char_boundary(&value, cursor);
                    dirty = true;
                }
                KeyEvent::Home | KeyEvent::Ctrl('a') => {
                    cursor = 0;
                    dirty = true;
                }
                KeyEvent::End | KeyEvent::Ctrl('e') => {
                    cursor = value.len();
                    dirty = true;
                }
                KeyEvent::Backspace => {
                    if cursor > 0 {
                        let prev = prev_char_boundary(&value, cursor);
                        value.drain(prev..cursor);
                        cursor = prev;
                        dirty = true;
                    }
                }
                KeyEvent::Delete => {
                    if cursor < value.len() {
                        let next = next_char_boundary(&value, cursor);
                        value.drain(cursor..next);
                        dirty = true;
                    }
                }
                KeyEvent::Ctrl('u') => {
                    value.drain(..cursor);
                    cursor = 0;
                    dirty = true;
                }
                KeyEvent::Ctrl('w') => {
                    let prev = prev_word_boundary(&value, cursor);
                    if prev < cursor {
                        value.drain(prev..cursor);
                        cursor = prev;
                        dirty = true;
                    }
                }
                KeyEvent::Char(ch) => {
                    value.insert(cursor, ch);
                    cursor += ch.len_utf8();
                    dirty = true;
                }
                _ => {}
            }
        }
    }

    pub fn confirm(&mut self, prompt: &str) -> Result<bool> {
        let mut dirty = true;
        loop {
            if self.term.take_resized() {
                dirty = true;
            }
            if dirty {
                let size = self.term.size();
                render_confirm_frame(&mut self.frame_buf, size, prompt);
                self.term.write_frame(&self.frame_buf, None)?;
                dirty = false;
            }
            if !self.parser.has_ready_bytes() {
                if !self.term.poll_readable(100)? {
                    continue;
                }
                if self.parser.read_more(&self.term)? == 0 {
                    return Ok(false);
                }
            }
            let Some(event) = self.parser.next_event(&self.term)? else {
                continue;
            };
            match event {
                KeyEvent::Char('y') | KeyEvent::Char('Y') => return Ok(true),
                KeyEvent::Char('n') | KeyEvent::Char('N') | KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                    return Ok(false)
                }
                _ => {}
            }
        }
    }
}

fn adjust_scroll(active: usize, scroll: &mut usize, list_height: usize) {
    if list_height == 0 {
        *scroll = 0;
        return;
    }
    if active < *scroll {
        *scroll = active;
    } else if active >= *scroll + list_height {
        *scroll = active + 1 - list_height;
    }
}

fn toggle_selected(set: &mut HashSet<usize>, order: &mut Vec<usize>, idx: usize) {
    if set.insert(idx) {
        order.push(idx);
    } else {
        set.remove(&idx);
        order.retain(|&existing| existing != idx);
    }
}

fn collect_selection(
    selected_order: &[usize],
    filtered: &[usize],
    items: &[PickerItem],
    active: usize,
    multi: bool,
) -> Vec<usize> {
    if multi && !selected_order.is_empty() {
        return selected_order.to_vec();
    }
    filtered
        .get(active)
        .map(|&pos| vec![items[pos].index])
        .unwrap_or_default()
}

fn prev_char_boundary(s: &str, mut byte: usize) -> usize {
    if byte == 0 {
        return 0;
    }
    byte -= 1;
    while byte > 0 && !s.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

fn next_char_boundary(s: &str, mut byte: usize) -> usize {
    if byte >= s.len() {
        return s.len();
    }
    byte += 1;
    while byte < s.len() && !s.is_char_boundary(byte) {
        byte += 1;
    }
    byte
}

fn prev_word_boundary(s: &str, cursor: usize) -> usize {
    let prefix = &s[..cursor];
    let trimmed = prefix.trim_end_matches(|c: char| c.is_whitespace());
    match trimmed.rfind(|c: char| c.is_whitespace()) {
        Some(pos) => pos + trimmed[pos..].chars().next().map_or(0, char::len_utf8),
        None => 0,
    }
}
