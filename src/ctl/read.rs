use anyhow::{bail, Context, Result};
use clap::Args;
use regex::Regex;
use serde::Serialize;

use crate::{capture, tmux, util};

use super::{validate_pane_id, write_json};

const DEFAULT_TAIL_LINES: usize = 200;
const DEFAULT_MAX_BYTES: usize = 65_536;

#[derive(Clone, Debug, Args)]
pub struct ReadArgs {
    /// Target pane ID (e.g. %42)
    #[arg(value_name = "PANE_ID")]
    pub pane: String,
    /// Capture visible viewport only (no scrollback)
    #[arg(long = "visible", conflicts_with_all = ["since", "lines", "after", "after_regex"])]
    pub visible: bool,
    /// Return only the last N logical lines (0 = unlimited; default 200 when no slice is set)
    #[arg(long = "tail", value_name = "LINES")]
    pub tail: Option<usize>,
    /// 1-based line range, e.g. 100..150 or 100..
    #[arg(long = "lines", value_name = "START..END", conflicts_with_all = ["since", "after", "after_regex"])]
    pub lines: Option<String>,
    /// Return lines starting from 0-based cursor line index (from a prior read/send)
    #[arg(long = "since", value_name = "CURSOR", conflicts_with_all = ["after", "after_regex"])]
    pub since: Option<usize>,
    /// Include K lines before --since cursor (useful for TUI prompts redrawn in place)
    #[arg(long = "overlap", value_name = "LINES", default_value_t = 0)]
    pub overlap: usize,
    /// Return lines starting after the last literal match of PATTERN
    #[arg(long = "after", value_name = "PATTERN", conflicts_with = "after_regex")]
    pub after: Option<String>,
    /// Return lines starting after the last regex match of REGEX
    #[arg(long = "after-regex", value_name = "REGEX")]
    pub after_regex: Option<String>,
    /// Maximum output bytes (0 = unlimited; default 65536)
    #[arg(long = "max-bytes", value_name = "BYTES", default_value_t = DEFAULT_MAX_BYTES)]
    pub max_bytes: usize,
    /// Do not join wrapped terminal lines
    #[arg(long = "no-join")]
    pub no_join: bool,
    /// Preserve ANSI escape sequences
    #[arg(long = "ansi")]
    pub ansi: bool,
    /// Output structured JSON metadata and text
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReadJsonOutput {
    pub pane_id: String,
    pub location: String,
    pub command: String,
    pub history_size: usize,
    pub history_limit: usize,
    pub history_truncated: bool,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub cursor: usize,
    pub screen_hash: String,
    pub truncated: bool,
    pub text: String,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct PaneMeta {
    pub pane_id: String,
    pub location: String,
    pub command: String,
    pub history_size: usize,
    pub history_limit: usize,
}

pub(crate) fn fetch_pane_meta(client: &tmux::TmuxClient, pane_id: &str) -> Result<PaneMeta> {
    let raw = client
        .stdout([
            "display-message",
            "-p",
            "-t",
            pane_id,
            "#{pane_id}\t#{session_name}:#{window_index}.#{pane_index}\t#{pane_current_command}\t#{history_size}\t#{history_limit}",
        ])
        .with_context(|| format!("pane {pane_id} is not reachable"))?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let mut parts = line.split('\t');
    let actual_id = parts.next().unwrap_or_default().to_string();
    if actual_id != pane_id {
        bail!("pane {pane_id} does not exist");
    }
    Ok(PaneMeta {
        pane_id: actual_id,
        location: parts.next().unwrap_or_default().to_string(),
        command: parts.next().unwrap_or_default().to_string(),
        history_size: parts.next().unwrap_or_default().parse().unwrap_or_default(),
        history_limit: parts.next().unwrap_or_default().parse().unwrap_or_default(),
    })
}

pub(crate) fn capture_trimmed_lines(
    client: &tmux::TmuxClient,
    pane_id: &str,
    include_history: bool,
    join_wraps: bool,
    preserve_ansi: bool,
) -> Result<Vec<String>> {
    let mut lines = capture::capture_pane_logical_lines(
        client,
        pane_id,
        include_history,
        None,
        join_wraps,
        preserve_ansi,
    )?;
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    Ok(lines)
}

pub fn run(client: &tmux::TmuxClient, args: ReadArgs) -> Result<()> {
    validate_pane_id(&args.pane)?;
    let meta = fetch_pane_meta(client, &args.pane)?;
    let all_lines =
        capture_trimmed_lines(client, &args.pane, !args.visible, !args.no_join, args.ansi)?;
    let total_lines = all_lines.len();
    let full_joined = all_lines.join("\n");
    let screen_hash = util::fnv1a_64_hex(full_joined.as_bytes());

    let (slice_start, slice_end) = resolve_slice(&all_lines, &args)?;
    let mut selected: Vec<String> = all_lines[slice_start..slice_end].to_vec();
    let mut start_line = slice_start + 1;
    let mut truncated = false;

    if args.max_bytes > 0 {
        let keep_tail = args.tail.is_some()
            || (args.lines.is_none()
                && args.since.is_none()
                && args.after.is_none()
                && args.after_regex.is_none());
        let (capped, dropped_leading, was_truncated) =
            cap_lines_by_bytes(selected, args.max_bytes, keep_tail);
        selected = capped;
        truncated = was_truncated;
        start_line += dropped_leading;
    }

    let end_line = if selected.is_empty() {
        start_line.saturating_sub(1)
    } else {
        start_line + selected.len() - 1
    };
    let text = selected.join("\n");

    if args.json {
        return write_json(&ReadJsonOutput {
            pane_id: meta.pane_id,
            location: meta.location,
            command: meta.command,
            history_size: meta.history_size,
            history_limit: meta.history_limit,
            history_truncated: meta.history_limit > 0 && meta.history_size >= meta.history_limit,
            total_lines,
            start_line: if selected.is_empty() { 0 } else { start_line },
            end_line,
            cursor: total_lines,
            screen_hash,
            truncated,
            text,
            lines: selected,
        });
    }

    if !text.is_empty() {
        println!("{text}");
    }
    Ok(())
}

fn resolve_slice(lines: &[String], args: &ReadArgs) -> Result<(usize, usize)> {
    let total = lines.len();
    if let Some(range) = args.lines.as_deref() {
        let (start_1, end_1) = parse_line_range(range)?;
        let start = start_1.saturating_sub(1).min(total);
        let mut end = end_1.map_or(total, |e| e.min(total));
        if end < start {
            end = start;
        }
        if let Some(tail) = args.tail.filter(|&n| n > 0) {
            let new_start = end.saturating_sub(tail).max(start);
            return Ok((new_start, end));
        }
        return Ok((start, end));
    }

    if let Some(since) = args.since {
        let start = since.saturating_sub(args.overlap).min(total);
        let mut slice_start = start;
        if let Some(tail) = args.tail.filter(|&n| n > 0) {
            slice_start = total.saturating_sub(tail).max(slice_start);
        }
        return Ok((slice_start, total));
    }

    if let Some(pattern) = args.after.as_deref() {
        let found = lines.iter().rposition(|line| line.contains(pattern));
        let Some(idx) = found else {
            return Ok((total, total));
        };
        let mut slice_start = (idx + 1).min(total);
        if let Some(tail) = args.tail.filter(|&n| n > 0) {
            slice_start = total.saturating_sub(tail).max(slice_start);
        }
        return Ok((slice_start, total));
    }

    if let Some(pattern) = args.after_regex.as_deref() {
        let regex = Regex::new(pattern).context("invalid --after-regex pattern")?;
        let found = lines.iter().rposition(|line| regex.is_match(line));
        let Some(idx) = found else {
            return Ok((total, total));
        };
        let mut slice_start = (idx + 1).min(total);
        if let Some(tail) = args.tail.filter(|&n| n > 0) {
            slice_start = total.saturating_sub(tail).max(slice_start);
        }
        return Ok((slice_start, total));
    }

    if args.visible {
        if let Some(tail) = args.tail.filter(|&n| n > 0) {
            return Ok((total.saturating_sub(tail), total));
        }
        return Ok((0, total));
    }

    let tail = args.tail.unwrap_or(DEFAULT_TAIL_LINES);
    if tail == 0 {
        Ok((0, total))
    } else {
        Ok((total.saturating_sub(tail), total))
    }
}

fn parse_line_range(spec: &str) -> Result<(usize, Option<usize>)> {
    let Some((start_str, end_str)) = spec.split_once("..") else {
        bail!("invalid --lines range '{spec}' (expected START..END or START..)");
    };
    let start = if start_str.trim().is_empty() {
        1
    } else {
        let parsed: usize = start_str
            .trim()
            .parse()
            .with_context(|| format!("invalid range start in '{spec}'"))?;
        if parsed == 0 {
            bail!("--lines start is 1-based and must be >= 1");
        }
        parsed
    };
    let end = if end_str.trim().is_empty() {
        None
    } else {
        let parsed: usize = end_str
            .trim()
            .parse()
            .with_context(|| format!("invalid range end in '{spec}'"))?;
        Some(parsed)
    };
    Ok((start, end))
}

fn cap_lines_by_bytes(
    lines: Vec<String>,
    max_bytes: usize,
    keep_tail: bool,
) -> (Vec<String>, usize, bool) {
    let total_bytes: usize = lines
        .iter()
        .enumerate()
        .map(|(i, line)| line.len() + usize::from(i > 0))
        .sum();
    if total_bytes <= max_bytes {
        return (lines, 0, false);
    }

    if keep_tail {
        let mut kept = Vec::new();
        let mut used = 0usize;
        for line in lines.iter().rev() {
            let cost = line.len() + usize::from(!kept.is_empty());
            if used + cost > max_bytes {
                if kept.is_empty() {
                    kept.push(truncate_utf8_tail(line, max_bytes));
                }
                break;
            }
            used += cost;
            kept.push(line.clone());
        }
        kept.reverse();
        let dropped = lines.len().saturating_sub(kept.len());
        (kept, dropped, true)
    } else {
        let mut kept = Vec::new();
        let mut used = 0usize;
        for line in &lines {
            let cost = line.len() + usize::from(!kept.is_empty());
            if used + cost > max_bytes {
                if kept.is_empty() {
                    kept.push(truncate_utf8_head(line, max_bytes));
                }
                break;
            }
            used += cost;
            kept.push(line.clone());
        }
        (kept, 0, true)
    }
}

fn truncate_utf8_head(s: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn truncate_utf8_tail(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::{cap_lines_by_bytes, parse_line_range};

    #[test]
    fn parses_line_ranges() {
        assert_eq!(parse_line_range("10..20").unwrap(), (10, Some(20)));
        assert_eq!(parse_line_range("5..").unwrap(), (5, None));
        assert_eq!(parse_line_range("..15").unwrap(), (1, Some(15)));
        assert!(parse_line_range("0..5").is_err());
        assert!(parse_line_range("10").is_err());
    }

    #[test]
    fn caps_lines_by_bytes_from_tail_or_head() {
        let lines = vec!["aaaa".into(), "bbbb".into(), "cccc".into()];
        let (tail, dropped, trunc) = cap_lines_by_bytes(lines.clone(), 9, true);
        assert!(trunc);
        assert_eq!(dropped, 1);
        assert_eq!(tail, vec!["bbbb", "cccc"]);

        let (head, dropped, trunc) = cap_lines_by_bytes(lines, 9, false);
        assert!(trunc);
        assert_eq!(dropped, 0);
        assert_eq!(head, vec!["aaaa", "bbbb"]);
    }
}
