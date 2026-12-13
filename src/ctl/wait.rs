use std::{
    process::Child,
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use clap::Args;
use regex::Regex;
use serde::Serialize;

use crate::{cli::ExitError, tmux, util};

use super::{
    parse_commands,
    procs::{matches_command, ProcessInfo, ProcessTable},
    read::capture_trimmed_lines,
    validate_pane_id, write_json, HookState,
};

#[derive(Clone, Debug, Args)]
pub struct WaitArgs {
    /// Target pane ID (e.g. %42)
    #[arg(value_name = "PANE_ID")]
    pub pane: String,
    /// Wait until a literal substring appears in pane output
    #[arg(long = "until", value_name = "PATTERN", conflicts_with = "until_regex")]
    pub until: Option<String>,
    /// Wait until a regex matches in pane output
    #[arg(long = "until-regex", value_name = "REGEX")]
    pub until_regex: Option<String>,
    /// Also wake up on tmux-notify-jump pane hook signals (@tnj_seq + tmux wait-for)
    #[arg(long = "hook")]
    pub hook: bool,
    /// Custom tmux wait-for channel name (default: tnj-pane-<PANE_ID>)
    #[arg(long = "hook-channel", value_name = "CHANNEL")]
    pub hook_channel: Option<String>,
    /// Baseline @tnj_seq before the turn started (defaults to current @tnj_seq when wait starts)
    #[arg(long = "since-hook-seq", value_name = "SEQ")]
    pub since_hook_seq: Option<u64>,
    /// Grace window in ms for Codex PermissionRequest before reporting attention
    #[arg(
        long = "permission-grace-ms",
        value_name = "MS",
        default_value_t = 2000
    )]
    pub permission_grace_ms: u64,
    /// Wait until pane output stays unchanged for SECONDS
    #[arg(long = "idle", value_name = "SECONDS")]
    pub idle: Option<f64>,
    /// When using --idle, also require the pane's root process to have no active descendants
    #[arg(long = "require-no-children")]
    pub require_no_children: bool,
    /// Wait until the pane exits, becomes dead, or changes away from --expect-cmd
    #[arg(long = "exit")]
    pub exit: bool,
    /// Foreground command(s) used with --exit to detect when a CLI exits back to shell
    #[arg(long = "expect-cmd", value_name = "COMMANDS")]
    pub expect_cmd: Option<String>,
    /// Only scan lines starting from this 0-based cursor index (from send/read)
    #[arg(long = "since", value_name = "CURSOR")]
    pub since: Option<usize>,
    /// Include K lines before --since when scanning for --until
    #[arg(long = "overlap", value_name = "LINES", default_value_t = 0)]
    pub overlap: usize,
    /// Maximum seconds to wait before returning exit code 1 (0 = check once)
    #[arg(long = "timeout", value_name = "SECONDS", default_value_t = 60)]
    pub timeout: u64,
    /// Polling interval in milliseconds for fallback / screen stability checks
    #[arg(long = "interval-ms", value_name = "MS", default_value_t = 500)]
    pub interval_ms: u64,
    /// Number of trailing lines to include in diagnostics (timeout/attention/hook_complete)
    #[arg(long = "tail", value_name = "LINES", default_value_t = 20)]
    pub tail: usize,
    /// Output structured JSON result (including on timeout)
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Clone, Debug)]
struct LivePaneState {
    pid: u32,
    command: String,
    dead: bool,
    hook: Option<HookState>,
}

#[derive(Default, Serialize)]
struct WaitJsonOutput {
    pane_id: String,
    status: String,
    matched: bool,
    elapsed_ms: u64,
    changed: bool,
    last_change_ms_ago: u64,
    pane_dead: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hook: Option<HookState>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    active_children: Vec<ProcessInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tail: Vec<String>,
}

// Keep the wait-for client owned by the polling loop. A detached spawning
// thread could outlive cleanup when an immediate match races its startup.
struct HookChannelWatcher {
    channel: String,
    child: Option<Child>,
}

impl HookChannelWatcher {
    fn wait(&mut self, client: &tmux::TmuxClient, duration: Duration) {
        let started = Instant::now();
        if self.child.is_none() {
            self.child = client.spawn_wait_for(&self.channel).ok();
        }
        while let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    if status.success() {
                        return;
                    }
                    break;
                }
                Ok(None) => {
                    let remaining = duration.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return;
                    }
                    thread::sleep(remaining.min(Duration::from_millis(50)));
                }
                Err(_) => break,
            }
        }
        // Poll normally if wait-for is unavailable.
        thread::sleep(duration.saturating_sub(started.elapsed()));
    }
}

impl Drop for HookChannelWatcher {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn run(client: &tmux::TmuxClient, args: WaitArgs) -> Result<()> {
    let outcome =
        wait(client, &args).map_err(|err| ExitError::with_message(2, format!("{err:#}")))?;
    let code = i32::from(outcome.status == "timeout");
    emit_wait_outcome(&args, outcome, code)
}

fn wait(client: &tmux::TmuxClient, args: &WaitArgs) -> Result<WaitJsonOutput> {
    validate_pane_id(&args.pane)?;
    if args.until.is_none()
        && args.until_regex.is_none()
        && !args.hook
        && args.idle.is_none()
        && !args.exit
    {
        bail!("wait requires at least one condition: --until, --until-regex, --hook, --idle, or --exit");
    }
    let idle_duration = args
        .idle
        .map(Duration::try_from_secs_f64)
        .transpose()
        .context("--idle must be a non-negative finite duration")?;
    let regex = args
        .until_regex
        .as_deref()
        .map(Regex::new)
        .transpose()
        .context("invalid --until-regex")?;
    let expected_cmds = parse_commands(args.expect_cmd.as_deref())?;
    let mut baseline = args.since_hook_seq;
    let mut observed_pane = false;
    let query = |observed: bool| {
        query_live_pane_state(client, &args.pane).or_else(|err| {
            // Closing the last pane also removes the server socket.
            let message = err.to_string();
            if args.exit
                && observed
                && (message.contains("no server running")
                    || message.contains("No such file or directory")
                    || message.contains("server exited"))
            {
                Ok(None)
            } else {
                Err(err)
            }
        })
    };
    let mut watcher = args.hook.then(|| HookChannelWatcher {
        channel: args
            .hook_channel
            .clone()
            .unwrap_or_else(|| format!("tnj-pane-{}", args.pane)),
        child: None,
    });
    let started = Instant::now();
    let timeout = Duration::from_secs(args.timeout);
    let poll_interval = Duration::from_millis(args.interval_ms.max(50));
    let grace = Duration::from_millis(args.permission_grace_ms);
    let mut pending_permission: Option<(u64, Instant)> = None;
    let mut last_hash = None;
    let mut last_change = started;
    let mut changed = false;

    loop {
        let mut result = WaitJsonOutput {
            pane_id: args.pane.clone(),
            changed,
            elapsed_ms: started.elapsed().as_millis() as u64,
            last_change_ms_ago: last_change.elapsed().as_millis() as u64,
            ..Default::default()
        };
        let Some(live) = query(observed_pane)? else {
            if !args.exit {
                bail!("pane {} does not exist", args.pane);
            }
            result.status = "exited".into();
            result.pane_dead = true;
            return Ok(result);
        };
        observed_pane = true;
        let exited = live.dead || !matches_command(&live.command, &[], &expected_cmds, false);
        result.pane_dead = live.dead;
        result.command = Some(live.command);
        result.hook = live.hook;
        if args.exit && exited {
            result.status = "exited".into();
            result.tail = capture_tail_best_effort(client, &args.pane, args.tail);
            return Ok(result);
        }

        let seq = result.hook.as_ref().and_then(|hook| hook.seq).unwrap_or(0);
        let advanced = args.hook && hook_advanced(&result.hook, *baseline.get_or_insert(seq));
        let need_capture =
            args.until.is_some() || regex.is_some() || idle_duration.is_some() || advanced;
        let lines = if need_capture {
            let lines = match capture_trimmed_lines(client, &args.pane, true, true, false) {
                Ok(lines) => lines,
                Err(_) if args.exit && query(true)?.is_none() => {
                    result.status = "exited".into();
                    result.pane_dead = true;
                    return Ok(result);
                }
                Err(err) => return Err(err),
            };
            let hash = hash_lines(&lines);
            if last_hash.as_ref().is_some_and(|old| old != &hash) {
                last_change = Instant::now();
                changed = true;
            }
            last_hash = Some(hash);
            result.matched_line = find_match(
                &lines,
                args.since,
                args.overlap,
                args.until.as_deref(),
                regex.as_ref(),
            );
            Some(lines)
        } else {
            None
        };

        let mut delay = poll_interval;
        let mut status = result.matched_line.as_ref().map(|_| "matched");
        if status.is_none() && advanced {
            let hook = result.hook.as_ref().expect("advanced hook has sequence");
            if hook.kind.as_deref() != Some("attention") {
                status = Some("hook_complete");
            } else if hook.event.as_deref() == Some("PermissionRequest") {
                let seen = pending_permission
                    .filter(|(previous, _)| *previous == seq)
                    .map(|(_, seen)| seen)
                    .unwrap_or_else(Instant::now);
                pending_permission = Some((seq, seen));
                if seen.elapsed() >= grace {
                    status = Some("attention");
                } else {
                    delay = delay.min(grace.saturating_sub(seen.elapsed()));
                }
            } else {
                status = Some("attention");
            }
        }

        if let Some(idle) = idle_duration.filter(|_| status.is_none()) {
            let remaining = idle.saturating_sub(last_change.elapsed());
            if !remaining.is_zero() {
                delay = delay.min(remaining);
            } else if !args.require_no_children
                || ProcessTable::snapshot()?.descendants(live.pid).is_empty()
            {
                status = Some("idle");
            }
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() && status.is_none() {
            status = Some("timeout");
        }
        if let Some(status) = status {
            result.status = status.into();
            result.matched = result.matched_line.is_some();
            result.elapsed_ms = started.elapsed().as_millis() as u64;
            result.last_change_ms_ago = last_change.elapsed().as_millis() as u64;
            result.changed = changed;
            let lines =
                lines.or_else(|| capture_trimmed_lines(client, &args.pane, true, true, false).ok());
            if let Some(lines) = lines {
                result.cursor = Some(lines.len());
                result.tail = tail_slice(&lines, args.tail);
            }
            if matches!(status, "attention" | "hook_complete" | "timeout") {
                result.active_children = active_children_for(live.pid);
            }
            return Ok(result);
        }

        let delay = remaining.min(delay);
        if let Some(watcher) = &mut watcher {
            watcher.wait(client, delay);
        } else {
            thread::sleep(delay);
        }
    }
}

fn emit_wait_outcome(args: &WaitArgs, outcome: WaitJsonOutput, exit_code: i32) -> Result<()> {
    if args.json {
        write_json(&outcome)?;
    } else if exit_code == 0 {
        if let Some(line) = outcome.matched_line.as_deref() {
            println!("{line}");
        } else {
            println!("{}", outcome.status);
        }
    } else {
        eprintln!(
            "wait timed out after {}ms on {} (changed={}, active_children={})",
            outcome.elapsed_ms,
            outcome.pane_id,
            outcome.changed,
            outcome.active_children.len()
        );
    }

    if exit_code == 0 {
        Ok(())
    } else {
        Err(ExitError::silent(exit_code).into())
    }
}

fn hook_advanced(hook: &Option<HookState>, baseline_seq: u64) -> bool {
    hook.as_ref()
        .and_then(|h| h.seq)
        .is_some_and(|seq| seq > baseline_seq)
}

fn query_live_pane_state(
    client: &tmux::TmuxClient,
    pane_id: &str,
) -> Result<Option<LivePaneState>> {
    let fields = [
        "pane_id",
        "pane_pid",
        "pane_current_command",
        "pane_dead",
        "@tnj_seq",
        "@tnj_ts",
        "@tnj_agent",
        "@tnj_kind",
        "@tnj_event",
        "@tnj_summary",
    ];
    let fmt = super::metadata_format(&fields);
    let raw = client.stdout(["display-message", "-p", "-t", pane_id, fmt.as_str()])?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let fields = super::decode_metadata(line);
    let mut parts = fields.iter().map(String::as_str);
    if parts.next() != Some(pane_id) {
        return Ok(None);
    }
    let pid = parts.next().unwrap_or_default().parse().unwrap_or_default();
    let command = parts.next().unwrap_or_default().to_string();
    let dead = parts.next() == Some("1");
    let seq = parts.next().unwrap_or_default();
    let ts = parts.next().unwrap_or_default();
    let agent = parts.next().unwrap_or_default();
    let kind = parts.next().unwrap_or_default();
    let event = parts.next().unwrap_or_default();
    let summary = parts.next().unwrap_or_default();
    let hook = HookState::from_fields(seq, ts, agent, kind, event, summary);
    Ok(Some(LivePaneState {
        pid,
        command,
        dead,
        hook,
    }))
}

fn find_match(
    lines: &[String],
    since: Option<usize>,
    overlap: usize,
    literal: Option<&str>,
    regex: Option<&Regex>,
) -> Option<String> {
    if literal.is_none() && regex.is_none() {
        return None;
    }
    let start = since
        .map(|s| s.saturating_sub(overlap).min(lines.len()))
        .unwrap_or(0);
    for line in &lines[start..] {
        if let Some(needle) = literal {
            if line.contains(needle) {
                return Some(line.clone());
            }
        }
        if let Some(re) = regex {
            if re.is_match(line) {
                return Some(line.clone());
            }
        }
    }
    None
}

fn hash_lines(lines: &[String]) -> String {
    util::fnv1a_64_hex(lines.join("\n").as_bytes())
}

fn tail_slice(lines: &[String], count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let start = lines.len().saturating_sub(count);
    lines[start..].to_vec()
}

fn capture_tail_best_effort(client: &tmux::TmuxClient, pane_id: &str, count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    capture_trimmed_lines(client, pane_id, true, true, false)
        .map(|lines| tail_slice(&lines, count))
        .unwrap_or_default()
}

fn active_children_for(pid: u32) -> Vec<ProcessInfo> {
    if pid == 0 {
        return Vec::new();
    }
    ProcessTable::snapshot()
        .map(|table| table.descendants(pid))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use regex::Regex;

    use super::{find_match, hook_advanced};
    use crate::ctl::HookState;

    #[test]
    fn find_match_respects_since_and_overlap() {
        let lines: Vec<String> = vec![
            "END oldtoken".into(),
            "prompt".into(),
            "working".into(),
            "END newtoken".into(),
        ];
        assert_eq!(
            find_match(&lines, Some(1), 0, Some("END oldtoken"), None),
            None
        );
        assert_eq!(
            find_match(&lines, Some(1), 1, Some("END oldtoken"), None).as_deref(),
            Some("END oldtoken")
        );
        let re = Regex::new(r"^END [a-z]+$").unwrap();
        assert_eq!(
            find_match(&lines, Some(2), 0, None, Some(&re)).as_deref(),
            Some("END newtoken")
        );
    }

    #[test]
    fn detects_hook_sequence_advancement() {
        let state = HookState::from_fields("4", "", "codex", "complete", "Stop", "");
        assert!(hook_advanced(&state, 3));
        assert!(!hook_advanced(&state, 4));
        assert!(!hook_advanced(&None, 0));
    }
}
