use std::collections::HashSet;

use unicode_width::UnicodeWidthStr;

use super::{
    ansi::{move_to, pad_spaces, wrap_ansi_lines, write_highlighted_line},
    matcher::{FuzzyEngine, PickerItem},
    preview::PreviewContent,
    terminal::TermSize,
};

const HEADER_SGR: &str = "\x1b[2m";
const PROMPT_SGR: &str = "\x1b[1;36m";
const COUNT_SGR: &str = "\x1b[33m";
const BORDER_SGR: &str = "\x1b[2;37m";
const ACTIVE_BG_SGR: &str = "\x1b[48;5;237m";
const ACTIVE_MARKER_SGR: &str = "\x1b[1;35m";
const SELECTED_MARKER_SGR: &str = "\x1b[1;32m";
const MATCH_SGR: &str = "\x1b[1;36m";
const MATCH_ACTIVE_SGR: &str = "\x1b[1;36;48;5;237m";

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub rows: usize,
    pub list_width: usize,
    pub divider_col: Option<usize>,
    pub preview_col: usize,
    pub preview_width: usize,
    pub header_row: Option<usize>,
    pub prompt_row: usize,
    pub list_start_row: usize,
    pub list_height: usize,
}

impl Layout {
    pub fn compute(
        size: TermSize,
        show_preview: bool,
        preview_percent: u8,
        has_header: bool,
    ) -> Self {
        let cols = size.cols.max(10);
        let rows = size.rows.max(4);
        let (list_width, divider_col, preview_col, preview_width) = if show_preview && cols >= 24 {
            let pct = usize::from(preview_percent.clamp(10, 85));
            let pw = ((cols.saturating_sub(1)) * pct / 100).max(8);
            let lw = cols.saturating_sub(1 + pw).max(10);
            let pw = cols.saturating_sub(1 + lw);
            (lw, Some(lw), lw + 1, pw)
        } else {
            (cols, None, cols, 0)
        };

        let (header_row, prompt_row, list_start_row) = if has_header && rows >= 5 {
            (Some(0), 1, 2)
        } else {
            (None, 0, 1)
        };
        let list_height = rows.saturating_sub(list_start_row);

        Self {
            rows,
            list_width,
            divider_col,
            preview_col,
            preview_width,
            header_row,
            prompt_row,
            list_start_row,
            list_height,
        }
    }
}

pub struct RenderParams<'a> {
    pub size: TermSize,
    pub prompt: &'a str,
    pub header: &'a str,
    pub query: &'a str,
    pub query_cursor: usize,
    pub items: &'a [PickerItem],
    pub filtered: &'a [usize],
    pub active: usize,
    pub list_scroll: usize,
    pub selected: &'a HashSet<usize>,
    pub loading: bool,
    pub show_preview: bool,
    pub preview_percent: u8,
    pub preview_follow: bool,
    pub preview_scroll_offset: isize,
    pub preview_content: &'a PreviewContent,
    pub preview_loading: bool,
}

/// Render the picker frame into `frame` and return the cursor position `(row, col)`.
pub fn render_picker_frame(
    frame: &mut String,
    params: &RenderParams<'_>,
    engine: &mut FuzzyEngine,
    hl_scratch: &mut Vec<u32>,
) -> (Layout, Option<(usize, usize)>) {
    frame.clear();
    let layout = Layout::compute(
        params.size,
        params.show_preview,
        params.preview_percent,
        !params.header.is_empty(),
    );

    // 1. Header line (spans list width so preview gets full height)
    if let Some(row) = layout.header_row {
        move_to(frame, row, 0);
        frame.push_str(HEADER_SGR);
        let used = write_highlighted_line(
            frame,
            params.header,
            layout.list_width,
            &[],
            HEADER_SGR,
            HEADER_SGR,
        );
        pad_spaces(frame, layout.list_width.saturating_sub(used));
        frame.push_str("\x1b[0m");
    }

    // 2. Prompt line: `<prompt><query>   <count>`
    let count_text = if params.loading {
        " loading... ".to_string()
    } else if !params.selected.is_empty() {
        format!(
            " {}/{} [{}] ",
            params.filtered.len(),
            params.items.len(),
            params.selected.len()
        )
    } else {
        format!(" {}/{} ", params.filtered.len(), params.items.len())
    };
    let count_width = UnicodeWidthStr::width(count_text.as_str());
    let prompt_width = UnicodeWidthStr::width(params.prompt);
    let query_max = layout
        .list_width
        .saturating_sub(prompt_width + count_width + 1);

    // Compute visible query window around cursor.
    let (visible_query, cursor_display_offset) =
        slice_query_window(params.query, params.query_cursor, query_max);

    move_to(frame, layout.prompt_row, 0);
    frame.push_str(PROMPT_SGR);
    let p_used = write_highlighted_line(
        frame,
        params.prompt,
        layout.list_width,
        &[],
        PROMPT_SGR,
        PROMPT_SGR,
    );
    frame.push_str("\x1b[0m");
    let q_used = write_highlighted_line(
        frame,
        &visible_query,
        layout.list_width.saturating_sub(p_used),
        &[],
        "",
        "",
    );
    let used_left = p_used + q_used;
    if used_left + count_width <= layout.list_width {
        pad_spaces(frame, layout.list_width - used_left - count_width);
        frame.push_str(COUNT_SGR);
        frame.push_str(&count_text);
        frame.push_str("\x1b[0m");
    } else {
        pad_spaces(frame, layout.list_width.saturating_sub(used_left));
    }

    let cursor_col = (p_used + cursor_display_offset).min(layout.list_width.saturating_sub(1));
    let cursor_pos = Some((layout.prompt_row, cursor_col));

    // 3. List rows
    let text_width = layout.list_width.saturating_sub(2);
    for vis_row in 0..layout.list_height {
        let term_row = layout.list_start_row + vis_row;
        move_to(frame, term_row, 0);
        let filtered_idx = params.list_scroll + vis_row;
        if let Some(&item_pos) = params.filtered.get(filtered_idx) {
            let item = &params.items[item_pos];
            let is_active = filtered_idx == params.active;
            let is_selected = params.selected.contains(&item.index);
            let base_sgr = if is_active { ACTIVE_BG_SGR } else { "" };
            let match_sgr = if is_active {
                MATCH_ACTIVE_SGR
            } else {
                MATCH_SGR
            };

            frame.push_str(base_sgr);
            if is_active {
                frame.push_str(ACTIVE_MARKER_SGR);
                frame.push_str(if is_selected { "● " } else { "▸ " });
                frame.push_str("\x1b[0m");
                frame.push_str(base_sgr);
            } else if is_selected {
                frame.push_str(SELECTED_MARKER_SGR);
                frame.push_str("● ");
                frame.push_str("\x1b[0m");
            } else {
                frame.push_str("  ");
            }

            engine.highlight_indices(params.query, &item.display, hl_scratch);
            let used = write_highlighted_line(
                frame,
                &item.display,
                text_width,
                hl_scratch,
                base_sgr,
                match_sgr,
            );
            pad_spaces(frame, text_width.saturating_sub(used));
            frame.push_str("\x1b[0m");
        } else {
            pad_spaces(frame, layout.list_width);
        }
    }

    // 4. Divider + Preview pane
    if let Some(div_col) = layout.divider_col {
        let preview_lines = if params.preview_loading && params.preview_content.text.is_empty() {
            vec!["\x1b[2m(loading preview...)\x1b[0m".to_string()]
        } else {
            wrap_ansi_lines(&params.preview_content.text, layout.preview_width)
        };

        let total_lines = preview_lines.len();
        let view_height = layout.rows;
        let base_start = if let Some(focus) = params.preview_content.focus_line {
            focus.saturating_sub(view_height / 2)
        } else if params.preview_follow {
            total_lines.saturating_sub(view_height)
        } else {
            0
        };
        let max_start = total_lines.saturating_sub(view_height);
        let start_line = (base_start as isize + params.preview_scroll_offset)
            .clamp(0, max_start as isize) as usize;

        for row in 0..layout.rows {
            move_to(frame, row, div_col);
            frame.push_str(BORDER_SGR);
            frame.push('│');
            frame.push_str("\x1b[0m");

            if layout.preview_width > 0 {
                // Erase to end of line from preview start to keep preview crisp.
                frame.push_str("\x1b[K");
                if let Some(line) = preview_lines.get(start_line + row) {
                    frame.push_str(line);
                }
                frame.push_str("\x1b[0m");
            }
        }
    }

    (layout, cursor_pos)
}

pub fn render_prompt_frame(
    frame: &mut String,
    size: TermSize,
    prompt: &str,
    header: &str,
    value: &str,
    cursor_byte: usize,
) -> Option<(usize, usize)> {
    frame.clear();
    let cols = size.cols.max(10);
    let rows = size.rows.max(3);

    for row in 0..rows {
        move_to(frame, row, 0);
        frame.push_str("\x1b[2K");
    }

    let prompt_row = if !header.is_empty() {
        move_to(frame, 0, 0);
        frame.push_str(HEADER_SGR);
        let _ = write_highlighted_line(frame, header, cols, &[], HEADER_SGR, HEADER_SGR);
        frame.push_str("\x1b[0m");
        1
    } else {
        0
    };

    let prompt_width = UnicodeWidthStr::width(prompt);
    let max_val = cols.saturating_sub(prompt_width + 1);
    let (visible, cursor_off) = slice_query_window(value, cursor_byte, max_val);

    move_to(frame, prompt_row, 0);
    frame.push_str(PROMPT_SGR);
    let p_used = write_highlighted_line(frame, prompt, cols, &[], PROMPT_SGR, PROMPT_SGR);
    frame.push_str("\x1b[0m");
    let _ = write_highlighted_line(frame, &visible, cols.saturating_sub(p_used), &[], "", "");

    if prompt_row + 2 < rows {
        move_to(frame, prompt_row + 2, 0);
        frame.push_str(HEADER_SGR);
        let _ = write_highlighted_line(
            frame,
            "Enter to confirm | ESC to cancel",
            cols,
            &[],
            HEADER_SGR,
            HEADER_SGR,
        );
        frame.push_str("\x1b[0m");
    }

    Some((
        prompt_row,
        (p_used + cursor_off).min(cols.saturating_sub(1)),
    ))
}

pub fn render_confirm_frame(frame: &mut String, size: TermSize, prompt: &str) {
    frame.clear();
    let cols = size.cols.max(10);
    let rows = size.rows.max(3);
    for row in 0..rows {
        move_to(frame, row, 0);
        frame.push_str("\x1b[2K");
    }
    move_to(frame, 0, 0);
    frame.push_str(PROMPT_SGR);
    let _ = write_highlighted_line(frame, prompt, cols, &[], PROMPT_SGR, PROMPT_SGR);
    frame.push_str("\x1b[0m");

    move_to(frame, 2.min(rows - 1), 0);
    frame.push_str(HEADER_SGR);
    let _ = write_highlighted_line(
        frame,
        "[y] Confirm   [n / ESC] Cancel",
        cols,
        &[],
        HEADER_SGR,
        HEADER_SGR,
    );
    frame.push_str("\x1b[0m");
}

fn slice_query_window(query: &str, cursor_byte: usize, max_width: usize) -> (String, usize) {
    if max_width == 0 {
        return (String::new(), 0);
    }
    let cursor_byte = cursor_byte.min(query.len());
    let prefix = &query[..cursor_byte];
    let prefix_w = UnicodeWidthStr::width(prefix);
    let total_w = UnicodeWidthStr::width(query);
    if total_w <= max_width {
        return (query.to_string(), prefix_w);
    }

    // Keep cursor visible near the right edge when typing long queries.
    let start_col = prefix_w.saturating_sub(max_width.saturating_sub(1));
    let mut col = 0usize;
    let mut visible = String::new();
    let mut cursor_off = 0usize;
    let mut vis_w = 0usize;
    for (byte_idx, ch) in query.char_indices() {
        let ch_w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if byte_idx == cursor_byte {
            cursor_off = vis_w;
        }
        if col + ch_w <= start_col {
            col += ch_w;
            continue;
        }
        if vis_w + ch_w > max_width {
            break;
        }
        visible.push(ch);
        vis_w += ch_w;
        col += ch_w;
    }
    if cursor_byte == query.len() {
        cursor_off = vis_w;
    }
    (visible, cursor_off)
}
