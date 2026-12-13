use std::env;

use anyhow::Result;
use clap::Args;
use rayon::prelude::*;
use serde::Serialize;

use crate::{capture, tmux, util};

use super::{
    non_empty, parse_csv,
    procs::{matches_command, ProcessInfo, ProcessTable},
    validate_pane_id, write_json, CtlScope, HookState,
};

const FIELD_SEP: char = '\x1f';

#[derive(Clone, Debug, Args)]
pub struct PanesArgs {
    /// Scope of panes to list
    #[arg(short = 's', long = "scope", value_enum, default_value_t = CtlScope::All)]
    pub scope: CtlScope,
    /// Filter to a specific pane ID (e.g. %42)
    #[arg(short = 't', long = "target", value_name = "PANE_ID")]
    pub target: Option<String>,
    /// Comma-separated foreground commands (or wrapped process names when --procs is set)
    #[arg(long = "command", value_name = "COMMANDS")]
    pub command: Option<String>,
    /// Match substring against local cwd or OSC 7 remote path
    #[arg(long = "cwd", value_name = "SUBSTR")]
    pub cwd: Option<String>,
    /// Match exact @tnx_role pane tag
    #[arg(long = "role", value_name = "ROLE")]
    pub role: Option<String>,
    /// Exclude the caller's own $TMUX_PANE
    #[arg(long = "exclude-self")]
    pub exclude_self: bool,
    /// Include pane process subtree (also lets --command match wrapped processes)
    #[arg(long = "procs")]
    pub procs: bool,
    /// Include last N logical lines from each matched pane
    #[arg(long = "tail", value_name = "LINES")]
    pub tail: Option<usize>,
    /// Output JSON instead of compact tab-separated text
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PaneRecord {
    pub pane_id: String,
    pub session_id: String,
    pub session: String,
    pub window_id: String,
    pub window_index: String,
    pub window_name: String,
    pub pane_index: String,
    pub location: String,
    pub pid: u32,
    pub command: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_path: Option<String>,
    pub title: String,
    pub width: usize,
    pub height: usize,
    pub history_size: usize,
    pub active: bool,
    pub dead: bool,
    pub in_mode: bool,
    pub input_off: bool,
    pub sync_panes: bool,
    pub bracket_paste: bool,
    pub floating: bool,
    pub modal: bool,
    pub is_self: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook: Option<HookState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processes: Option<Vec<ProcessInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail: Option<Vec<String>>,
}

#[derive(Serialize)]
struct PanesJsonOutput {
    self_pane: Option<String>,
    count: usize,
    panes: Vec<PaneRecord>,
}

pub fn run(client: &tmux::TmuxClient, args: PanesArgs) -> Result<()> {
    if let Some(target) = args.target.as_deref() {
        validate_pane_id(target)?;
    }
    let self_pane = env::var("TMUX_PANE").ok().filter(|v| !v.is_empty());
    let mut panes = list_panes(
        client,
        args.scope,
        args.target.as_deref(),
        self_pane.as_deref(),
    )?;

    let proc_table = if args.procs {
        Some(ProcessTable::snapshot()?)
    } else {
        None
    };

    if let Some(table) = proc_table.as_ref() {
        for pane in &mut panes {
            if pane.pid > 0 {
                pane.processes = Some(table.subtree(pane.pid));
            } else {
                pane.processes = Some(Vec::new());
            }
        }
    }

    if args.exclude_self {
        panes.retain(|pane| !pane.is_self);
    }
    if let Some(target) = args.target.as_deref() {
        panes.retain(|pane| pane.pane_id == target);
    }
    let commands = parse_csv(args.command.as_deref());
    if !commands.is_empty() {
        panes.retain(|pane| {
            let empty = Vec::new();
            let procs = pane.processes.as_ref().unwrap_or(&empty);
            matches_command(&pane.command, procs, &commands, args.procs)
        });
    }
    if let Some(cwd_filter) = args.cwd.as_deref().filter(|v| !v.is_empty()) {
        let needle = cwd_filter.to_ascii_lowercase();
        panes.retain(|pane| {
            pane.cwd.to_ascii_lowercase().contains(&needle)
                || pane
                    .remote_path
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
                || pane
                    .remote_host
                    .as_deref()
                    .is_some_and(|h| h.to_ascii_lowercase().contains(&needle))
        });
    }
    if let Some(role) = args.role.as_deref().filter(|v| !v.is_empty()) {
        panes.retain(|pane| pane.role.as_deref() == Some(role));
    }

    if let Some(tail_lines) = args.tail {
        if tail_lines > 0 {
            let tails: Vec<Result<Vec<String>>> = panes
                .par_iter()
                .map(|pane| {
                    let history_window = tail_lines.saturating_add(64);
                    let mut lines = capture::capture_pane_logical_lines(
                        client,
                        &pane.pane_id,
                        true,
                        Some(history_window),
                        true,
                        false,
                    )?;
                    while lines.last().is_some_and(|line| line.trim().is_empty()) {
                        lines.pop();
                    }
                    let start = lines.len().saturating_sub(tail_lines);
                    Ok(lines.split_off(start))
                })
                .collect();
            for (pane, tail_res) in panes.iter_mut().zip(tails) {
                pane.tail = Some(tail_res?);
            }
        }
    }

    if args.json {
        return write_json(&PanesJsonOutput {
            self_pane,
            count: panes.len(),
            panes,
        });
    }

    for pane in &panes {
        let path_display = match (&pane.remote_host, &pane.remote_path) {
            (Some(host), Some(path)) => format!("{host}:{path}"),
            _ => pane.cwd.clone(),
        };
        let role = pane.role.as_deref().unwrap_or("-");
        let hook_summary = pane
            .hook
            .as_ref()
            .and_then(|h| match (&h.agent, &h.kind, &h.event) {
                (Some(a), Some(k), Some(e)) => Some(format!("{a}:{k}:{e}")),
                (Some(a), Some(k), None) => Some(format!("{a}:{k}")),
                (_, Some(k), _) => Some(k.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            pane.pane_id, pane.location, pane.command, path_display, role, hook_summary, pane.title
        );
    }
    Ok(())
}

pub(crate) fn pane_format_string() -> String {
    let fields = [
        "#{session_id}",
        "#{session_name}",
        "#{window_id}",
        "#{window_index}",
        "#{window_name}",
        "#{pane_id}",
        "#{pane_index}",
        "#{pane_pid}",
        "#{pane_current_command}",
        "#{pane_current_path}",
        "#{pane_path}",
        "#{host}",
        "#{pane_title}",
        "#{pane_width}",
        "#{pane_height}",
        "#{history_size}",
        "#{pane_active}",
        "#{pane_dead}",
        "#{pane_in_mode}",
        "#{pane_input_off}",
        "#{synchronize-panes}",
        "#{bracket_paste_flag}",
        "#{pane_floating_flag}",
        "#{pane_modal_flag}",
        "#{@tnx_role}",
        "#{@tnx_note}",
        "#{@tnj_seq}",
        "#{@tnj_ts}",
        "#{@tnj_agent}",
        "#{@tnj_kind}",
        "#{@tnj_event}",
        "#{@tnj_summary}",
    ];
    fields.join(&FIELD_SEP.to_string())
}

fn list_panes(
    client: &tmux::TmuxClient,
    scope: CtlScope,
    target: Option<&str>,
    self_pane: Option<&str>,
) -> Result<Vec<PaneRecord>> {
    let fmt = pane_format_string();
    let output = match scope {
        CtlScope::All => client.stdout(["list-panes", "-a", "-F", fmt.as_str()])?,
        CtlScope::Session => {
            if let Some(pane) = target.or(self_pane) {
                client.stdout(["list-panes", "-s", "-t", pane, "-F", fmt.as_str()])?
            } else {
                client.stdout(["list-panes", "-s", "-F", fmt.as_str()])?
            }
        }
        CtlScope::Window => {
            if let Some(pane) = target.or(self_pane) {
                client.stdout(["list-panes", "-t", pane, "-F", fmt.as_str()])?
            } else {
                client.stdout(["list-panes", "-F", fmt.as_str()])?
            }
        }
        CtlScope::Pane => {
            let pane = target
                .map(ToOwned::to_owned)
                .or_else(|| self_pane.map(ToOwned::to_owned))
                .or_else(|| client.try_stdout(["display-message", "-p", "#{pane_id}"]));
            let Some(pane) = pane else {
                return Ok(Vec::new());
            };
            let all = client.stdout(["list-panes", "-a", "-F", fmt.as_str()])?;
            return Ok(parse_pane_rows(&all, self_pane)
                .into_iter()
                .filter(|record| record.pane_id == pane)
                .collect());
        }
    };
    Ok(parse_pane_rows(&output, self_pane))
}

pub(crate) fn parse_pane_rows(output: &str, self_pane: Option<&str>) -> Vec<PaneRecord> {
    output
        .lines()
        .filter_map(|line| parse_pane_row(line, self_pane))
        .collect()
}

pub(crate) fn parse_pane_row(line: &str, self_pane: Option<&str>) -> Option<PaneRecord> {
    let mut parts = line.split(FIELD_SEP);
    let session_id = parts.next()?.to_string();
    let session = parts.next()?.to_string();
    let window_id = parts.next()?.to_string();
    let window_index = parts.next()?.to_string();
    let window_name = parts.next()?.to_string();
    let pane_id = parts.next()?.to_string();
    if pane_id.is_empty() {
        return None;
    }
    let pane_index = parts.next().unwrap_or_default().to_string();
    let pid = parts.next().unwrap_or_default().parse().unwrap_or_default();
    let command = parts.next().unwrap_or_default().to_string();
    let cwd = parts.next().unwrap_or_default().to_string();
    let pane_path = parts.next().unwrap_or_default();
    let host = parts.next().unwrap_or_default();
    let title = parts.next().unwrap_or_default().to_string();
    let width = parts.next().unwrap_or_default().parse().unwrap_or_default();
    let height = parts.next().unwrap_or_default().parse().unwrap_or_default();
    let history_size = parts.next().unwrap_or_default().parse().unwrap_or_default();
    let active = parts.next() == Some("1");
    let dead = parts.next() == Some("1");
    let in_mode = parts.next() == Some("1");
    let input_off = parts.next() == Some("1");
    let sync_panes = parts.next() == Some("1");
    let bracket_paste = parts.next() == Some("1");
    let floating = parts.next() == Some("1");
    let modal = parts.next() == Some("1");
    let role = non_empty(parts.next().unwrap_or_default()).map(ToOwned::to_owned);
    let note = non_empty(parts.next().unwrap_or_default()).map(ToOwned::to_owned);
    let tnj_seq = parts.next().unwrap_or_default();
    let tnj_ts = parts.next().unwrap_or_default();
    let tnj_agent = parts.next().unwrap_or_default();
    let tnj_kind = parts.next().unwrap_or_default();
    let tnj_event = parts.next().unwrap_or_default();
    let tnj_summary = parts.next().unwrap_or_default();

    let (remote_host, remote_path) = match util::resolve_remote_pane_path(pane_path, host) {
        Some((h, p)) => (Some(h), Some(p)),
        None => (None, None),
    };
    let location = format!("{session}:{window_index}.{pane_index}");
    let is_self = self_pane == Some(pane_id.as_str());
    let hook = HookState::from_fields(tnj_seq, tnj_ts, tnj_agent, tnj_kind, tnj_event, tnj_summary);

    Some(PaneRecord {
        pane_id,
        session_id,
        session,
        window_id,
        window_index,
        window_name,
        pane_index,
        location,
        pid,
        command,
        cwd,
        remote_host,
        remote_path,
        title,
        width,
        height,
        history_size,
        active,
        dead,
        in_mode,
        input_off,
        sync_panes,
        bracket_paste,
        floating,
        modal,
        is_self,
        role,
        note,
        hook,
        processes: None,
        tail: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_pane_row, FIELD_SEP};

    #[test]
    fn parses_pane_row_with_osc7_tags_and_hook_state() {
        let fields = [
            "$1",
            "work",
            "@2",
            "1",
            "editor",
            "%42",
            "0",
            "1234",
            "ssh",
            "/home/local",
            "file://remote-box/srv/my%20repo",
            "local-host",
            "title\twith\ttab",
            "120",
            "40",
            "500",
            "1",
            "0",
            "0",
            "0",
            "0",
            "1",
            "0",
            "0",
            "reviewer",
            "code review",
            "9",
            "1700000123",
            "codex",
            "complete",
            "Stop",
            "All checks passed",
        ];
        let row = fields.join(&FIELD_SEP.to_string());
        let parsed = parse_pane_row(&row, Some("%42")).expect("parsed pane");
        assert_eq!(parsed.pane_id, "%42");
        assert_eq!(parsed.location, "work:1.0");
        assert_eq!(parsed.remote_host.as_deref(), Some("remote-box"));
        assert_eq!(parsed.remote_path.as_deref(), Some("/srv/my repo"));
        assert_eq!(parsed.title, "title\twith\ttab");
        assert!(parsed.is_self);
        assert!(parsed.bracket_paste);
        assert_eq!(parsed.role.as_deref(), Some("reviewer"));
        assert_eq!(parsed.note.as_deref(), Some("code review"));
        let hook = parsed.hook.expect("hook state");
        assert_eq!(hook.seq, Some(9));
        assert_eq!(hook.agent.as_deref(), Some("codex"));
        assert_eq!(hook.kind.as_deref(), Some("complete"));
        assert_eq!(hook.event.as_deref(), Some("Stop"));
    }
}
