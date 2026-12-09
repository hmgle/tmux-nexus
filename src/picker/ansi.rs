use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Render a single-line plain row into `out`, clipping at `max_width` display
/// columns and highlighting matched char indices (from `nucleo-matcher`).
pub fn write_highlighted_line(
    out: &mut String,
    text: &str,
    max_width: usize,
    highlight_indices: &[u32],
    base_sgr: &str,
    match_sgr: &str,
) -> usize {
    if max_width == 0 {
        return 0;
    }
    let mut used = 0usize;
    let mut char_index = 0u32;
    let mut hl_pos = 0usize;
    let mut in_match = false;

    for grapheme in text.graphemes(true) {
        let g_chars = grapheme.chars().count() as u32;
        let g_start = char_index;
        let g_end = char_index + g_chars;
        char_index = g_end;

        while hl_pos < highlight_indices.len() && highlight_indices[hl_pos] < g_start {
            hl_pos += 1;
        }
        let matched = hl_pos < highlight_indices.len() && highlight_indices[hl_pos] < g_end;

        let display_g = if grapheme.chars().any(|c| c.is_control()) {
            " "
        } else {
            grapheme
        };
        let w = UnicodeWidthStr::width(display_g);
        if used + w > max_width {
            break;
        }
        if matched != in_match {
            if matched {
                out.push_str(match_sgr);
            } else {
                out.push_str("\x1b[0m");
                out.push_str(base_sgr);
            }
            in_match = matched;
        }
        out.push_str(display_g);
        used += w;
    }

    if in_match {
        out.push_str("\x1b[0m");
        out.push_str(base_sgr);
    }
    used
}

/// Soft-wrap ANSI-colored text into display lines of at most `max_width` columns.
/// Preserves SGR (`\x1b[...m`) sequences across wrapped segments and strips any
/// non-SGR escape or control sequences so preview output cannot corrupt the UI.
pub fn wrap_ansi_lines(raw: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut active_sgr = String::new();

    for source_line in raw.split('\n') {
        let source_line = source_line.strip_suffix('\r').unwrap_or(source_line);
        let mut current = String::new();
        if !active_sgr.is_empty() {
            current.push_str(&active_sgr);
        }
        let mut col = 0usize;

        let bytes = source_line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == 0x1b {
                let (seq_end, sgr) = parse_escape_seq(source_line, i);
                if let Some(sgr_seq) = sgr {
                    if sgr_seq == "\x1b[0m" || sgr_seq == "\x1b[m" {
                        active_sgr.clear();
                    } else {
                        // Keep active SGR bounded so pathological input cannot grow unbounded.
                        if active_sgr.len() + sgr_seq.len() <= 128 {
                            active_sgr.push_str(sgr_seq);
                        }
                    }
                    current.push_str(sgr_seq);
                }
                i = seq_end;
                continue;
            }

            // Take plain text chunk until next ESC.
            let next_esc = bytes[i..]
                .iter()
                .position(|&b| b == 0x1b)
                .map(|off| i + off)
                .unwrap_or(bytes.len());
            let chunk = &source_line[i..next_esc];
            i = next_esc;

            for grapheme in chunk.graphemes(true) {
                if grapheme == "\t" {
                    let spaces = (4 - (col % 4)).min(max_width.saturating_sub(col));
                    if spaces == 0 {
                        current.push_str("\x1b[0m");
                        result.push(current);
                        current = active_sgr.clone();
                        col = 0;
                    } else {
                        for _ in 0..spaces {
                            current.push(' ');
                        }
                        col += spaces;
                    }
                    continue;
                }
                if grapheme.chars().any(|c| c.is_control()) {
                    continue;
                }
                let w = UnicodeWidthStr::width(grapheme);
                if w > max_width {
                    continue;
                }
                if col + w > max_width && col > 0 {
                    current.push_str("\x1b[0m");
                    result.push(current);
                    current = active_sgr.clone();
                    col = 0;
                }
                current.push_str(grapheme);
                col += w;
            }
        }

        current.push_str("\x1b[0m");
        result.push(current);
    }

    // Trim trailing empty lines caused by a trailing '\n' in capture output,
    // keeping at least one line when content exists.
    if raw.ends_with('\n') && result.len() > 1 {
        result.pop();
    }
    result
}

/// Parse an escape sequence starting at `start` (`\x1b`).
/// Returns `(next_byte_index, Some(sgr_slice))` for SGR sequences, or
/// `(next_byte_index, None)` for non-SGR sequences (dropped safely).
fn parse_escape_seq(s: &str, start: usize) -> (usize, Option<&str>) {
    let bytes = s.as_bytes();
    if start + 1 >= bytes.len() {
        return (bytes.len(), None);
    }
    match bytes[start + 1] {
        b'[' => {
            let mut j = start + 2;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j >= bytes.len() {
                return (bytes.len(), None);
            }
            let seq = &s[start..=j];
            if bytes[j] == b'm'
                && bytes[start + 2..j]
                    .iter()
                    .all(|b| b.is_ascii_digit() || *b == b';' || *b == b':')
            {
                (j + 1, Some(seq))
            } else {
                (j + 1, None)
            }
        }
        b']' => {
            // OSC sequence terminated by BEL or ST (ESC \)
            let mut j = start + 2;
            while j < bytes.len() {
                if bytes[j] == 0x07 {
                    return (j + 1, None);
                }
                if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                    return (j + 2, None);
                }
                j += 1;
            }
            (bytes.len(), None)
        }
        _ => (start + 2, None),
    }
}

pub fn pad_spaces(out: &mut String, count: usize) {
    for _ in 0..count {
        out.push(' ');
    }
}

pub fn move_to(out: &mut String, row: usize, col: usize) {
    let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
}

#[cfg(test)]
mod tests {
    use super::{wrap_ansi_lines, write_highlighted_line};

    #[test]
    fn wraps_ansi_text_and_strips_dangerous_escapes() {
        let raw = "\x1b[31mhello world\x1b[2J!\x1b[0m\nsecond";
        let wrapped = wrap_ansi_lines(raw, 6);
        assert_eq!(wrapped.len(), 3);
        assert!(wrapped[0].contains("\x1b[31mhello "));
        assert!(wrapped[1].starts_with("\x1b[31mworld!"));
        assert!(!wrapped[1].contains("\x1b[2J"));
        assert_eq!(wrapped[2], "second\x1b[0m");
    }

    #[test]
    fn clips_wide_characters_safely() {
        let mut out = String::new();
        let used = write_highlighted_line(&mut out, "你好世界", 5, &[1], "", "\x1b[1;33m");
        assert_eq!(used, 4);
        assert!(out.contains("你"));
        assert!(out.contains("\x1b[1;33m好\x1b[0m"));
        assert!(!out.contains("世"));
    }
}
