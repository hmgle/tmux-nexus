use std::{
    process::Child,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use clap::Args;
use regex::Regex;
use serde::Serialize;

use crate::{cli::ExitError, tmux, util};

use super::{
    parse_csv,
    procs::{matches_command, ProcessInfo, ProcessTable},
    read::capture_trimmed_lines,
    validate_pane_id, write_json, HookState,
};

const FIELD_SEP: char = '\x1f';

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

#[derive(Serialize)]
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

struct HookChannelWatcher {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    rx: mpsc::Receiver<()>,
}

impl HookChannelWatcher {
    fn start(client: tmux::TmuxClient, channel: String) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel();

        let thread_stop = Arc::clone(&stop);
        let thread_child = Arc::clone(&child_slot);
        thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                let Ok(spawned) = client.spawn_wait_for(&channel) else {
                    break;
                };
                if let Ok(mut guard) = thread_child.lock() {
                    *guard = Some(spawned);
                }
                let status = loop {
                    if thread_stop.load(Ordering::Relaxed) {
                        kill_child(&thread_child);
                        return;
                    }
                    let done = if let Ok(mut guard) = thread_child.lock() {
                        match guard.as_mut().map(Child::try_wait) {
                            Some(Ok(Some(status))) => {
                                *guard = None;
                                Some(status)
                            }
                            Some(Ok(None)) => None,
                            _ => {
                                *guard = None;
                                return;
                            }
                        }
                    } else {
                        return;
                    };
                    if let Some(status) = done {
                        break status;
                    }
                    thread::sleep(Duration::from_millis(50));
                };
                if thread_stop.load(Ordering::Relaxed) {
                    return;
                }
                if status.success() {
                    if tx.send(()).is_err() {
                        return;
                    }
                } else {
                    // Server unreachable or channel error; avoid tight spin.
                    thread::sleep(Duration::from_millis(200));
                }
            }
        });

        Self {
            stop,
            child: child_slot,
            rx,
        }
    }

    fn wait_timeout(&self, duration: Duration) -> bool {
        let received = self.rx.recv_timeout(duration).is_ok();
        if received {
            while self.rx.try_recv().is_ok() {}
        }
        received
    }
}

impl Drop for HookChannelWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        kill_child(&self.child);
    }
}

fn kill_child(slot: &Arc<Mutex<Option<Child>>>) {
    if let Ok(mut guard) = slot.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn run(client: &tmux::TmuxClient, args: WaitArgs) -> Result<()> {
    if let Err(err) = validate_pane_id(&args.pane) {
        return Err(ExitError::with_message(2, format!("{err:#}")).into());
    }
    if args.until.is_none()
        && args.until_regex.is_none()
        && !args.hook
        && args.idle.is_none()
        && !args.exit
    {
        return Err(ExitError::with_message(
            2,
            "wait requires at least one condition: --until, --until-regex, --hook, --idle, or --exit",
        )
        .into());
    }
    if let Some(idle) = args.idle {
        if !idle.is_finite() || idle < 0.0 {
            return Err(
                ExitError::with_message(2, "--idle must be a non-negative finite number").into(),
            );
        }
    }

    let regex = match args.until_regex.as_deref() {
        Some(pattern) => match Regex::new(pattern) {
            Ok(re) => Some(re),
            Err(err) => {
                return Err(ExitError::with_message(
                    2,
                    format!("invalid --until-regex '{pattern}': {err}"),
                )
                .into());
            }
        },
        None => None,
    };

    let expected_cmds = parse_csv(args.expect_cmd.as_deref());
    let initial_state = query_live_pane_state(client, &args.pane);
    let Some(initial_state) = initial_state else {
        if args.exit {
            return emit_wait_outcome(
                &args,
                WaitJsonOutput {
                    pane_id: args.pane.clone(),
                    status: "exited".into(),
                    matched: false,
                    elapsed_ms: 0,
                    changed: false,
                    last_change_ms_ago: 0,
                    pane_dead: true,
                    command: None,
                    matched_line: None,
                    cursor: None,
                    hook: None,
                    active_children: Vec::new(),
                    tail: Vec::new(),
                },
                0,
            );
        }
        return Err(
            ExitError::with_message(2, format!("pane {} does not exist", args.pane)).into(),
        );
    };

    let baseline_hook_seq = args
        .since_hook_seq
        .unwrap_or_else(|| initial_state.hook.as_ref().and_then(|h| h.seq).unwrap_or(0));

    let watcher = if args.hook {
        let channel = args
            .hook_channel
            .clone()
            .unwrap_or_else(|| format!("tnj-pane-{}", args.pane));
        Some(HookChannelWatcher::start(client.clone(), channel))
    } else {
        None
    };

    let started = Instant::now();
    let deadline = started + Duration::from_secs(args.timeout);
    let poll_interval = Duration::from_millis(args.interval_ms.max(50));
    let idle_duration = args.idle.map(Duration::from_secs_f64);
    let permission_grace = Duration::from_millis(args.permission_grace_ms);

    let mut initial_hash: Option<String> = None;
    let mut last_hash: Option<String> = None;
    let mut last_change = started;
    let mut changed = false;
    let mut pending_permission: Option<(u64, Instant)> = None;

    loop {
        let now = Instant::now();
        let elapsed_ms = now.duration_since(started).as_millis() as u64;

        let Some(live) = query_live_pane_state(client, &args.pane) else {
            if args.exit {
                return emit_wait_outcome(
                    &args,
                    WaitJsonOutput {
                        pane_id: args.pane.clone(),
                        status: "exited".into(),
                        matched: false,
                        elapsed_ms,
                        changed,
                        last_change_ms_ago: now.duration_since(last_change).as_millis() as u64,
                        pane_dead: true,
                        command: None,
                        matched_line: None,
                        cursor: None,
                        hook: None,
                        active_children: Vec::new(),
                        tail: Vec::new(),
                    },
                    0,
                );
            }
            return Err(ExitError::with_message(
                2,
                format!("pane {} disappeared while waiting", args.pane),
            )
            .into());
        };

        if args.exit {
            let cmd_exited = !expected_cmds.is_empty()
                && !matches_command(&live.command, &[], &expected_cmds, false);
            if live.dead || cmd_exited {
                let tail = capture_tail_best_effort(client, &args.pane, args.tail);
                return emit_wait_outcome(
                    &args,
                    WaitJsonOutput {
                        pane_id: args.pane.clone(),
                        status: "exited".into(),
                        matched: false,
                        elapsed_ms,
                        changed,
                        last_change_ms_ago: now.duration_since(last_change).as_millis() as u64,
                        pane_dead: live.dead,
                        command: Some(live.command),
                        matched_line: None,
                        cursor: None,
                        hook: live.hook,
                        active_children: Vec::new(),
                        tail,
                    },
                    0,
                );
            }
        }

        let need_capture = args.until.is_some()
            || regex.is_some()
            || idle_duration.is_some()
            || hook_advanced(&live.hook, baseline_hook_seq);

        let lines = if need_capture {
            Some(
                capture_trimmed_lines(client, &args.pane, true, true, false)
                    .map_err(|err| ExitError::with_message(2, format!("{err:#}")))?,
            )
        } else {
            None
        };

        if let Some(lines_ref) = lines.as_deref() {
            let hash = hash_lines(lines_ref);
            if initial_hash.is_none() {
                initial_hash = Some(hash.clone());
                last_hash = Some(hash);
            } else if last_hash.as_deref() != Some(hash.as_str()) {
                last_hash = Some(hash);
                last_change = now;
                changed = true;
            }

            if let Some(matched_line) = find_match(
                lines_ref,
                args.since,
                args.overlap,
                args.until.as_deref(),
                regex.as_ref(),
            ) {
                return emit_wait_outcome(
                    &args,
                    WaitJsonOutput {
                        pane_id: args.pane.clone(),
                        status: "matched".into(),
                        matched: true,
                        elapsed_ms,
                        changed,
                        last_change_ms_ago: now.duration_since(last_change).as_millis() as u64,
                        pane_dead: live.dead,
                        command: Some(live.command),
                        matched_line: Some(matched_line),
                        cursor: Some(lines_ref.len()),
                        hook: live.hook,
                        active_children: Vec::new(),
                        tail: tail_slice(lines_ref, args.tail),
                    },
                    0,
                );
            }
        }

        if args.hook {
            if let Some(hook) = live.hook.as_ref() {
                if let Some(seq) = hook.seq.filter(|&s| s > baseline_hook_seq) {
                    let kind = hook.kind.as_deref().unwrap_or("complete");
                    let event = hook.event.as_deref().unwrap_or("");
                    if kind == "attention" {
                        if event == "PermissionRequest" && !permission_grace.is_zero() {
                            match pending_permission {
                                Some((seen_seq, seen_at))
                                    if seen_seq == seq
                                        && now.duration_since(seen_at) >= permission_grace =>
                                {
                                    let tail = lines
                                        .as_deref()
                                        .map(|l| tail_slice(l, args.tail))
                                        .unwrap_or_else(|| {
                                            capture_tail_best_effort(client, &args.pane, args.tail)
                                        });
                                    return emit_wait_outcome(
                                        &args,
                                        WaitJsonOutput {
                                            pane_id: args.pane.clone(),
                                            status: "attention".into(),
                                            matched: false,
                                            elapsed_ms,
                                            changed,
                                            last_change_ms_ago: now
                                                .duration_since(last_change)
                                                .as_millis()
                                                as u64,
                                            pane_dead: live.dead,
                                            command: Some(live.command),
                                            matched_line: None,
                                            cursor: lines.as_ref().map(Vec::len),
                                            hook: live.hook,
                                            active_children: active_children_for(live.pid),
                                            tail,
                                        },
                                        0,
                                    );
                                }
                                Some((seen_seq, _)) if seen_seq == seq => {}
                                _ => {
                                    pending_permission = Some((seq, now));
                                }
                            }
                        } else {
                            let tail = lines
                                .as_deref()
                                .map(|l| tail_slice(l, args.tail))
                                .unwrap_or_else(|| {
                                    capture_tail_best_effort(client, &args.pane, args.tail)
                                });
                            return emit_wait_outcome(
                                &args,
                                WaitJsonOutput {
                                    pane_id: args.pane.clone(),
                                    status: "attention".into(),
                                    matched: false,
                                    elapsed_ms,
                                    changed,
                                    last_change_ms_ago: now.duration_since(last_change).as_millis()
                                        as u64,
                                    pane_dead: live.dead,
                                    command: Some(live.command),
                                    matched_line: None,
                                    cursor: lines.as_ref().map(Vec::len),
                                    hook: live.hook,
                                    active_children: active_children_for(live.pid),
                                    tail,
                                },
                                0,
                            );
                        }
                    } else {
                        // Hook reports turn complete. If --until was also set, we already checked
                        // for a match above; reporting hook_complete lets the caller immediately
                        // inspect a turn that finished without markers.
                        let tail = lines
                            .as_deref()
                            .map(|l| tail_slice(l, args.tail))
                            .unwrap_or_else(|| {
                                capture_tail_best_effort(client, &args.pane, args.tail)
                            });
                        return emit_wait_outcome(
                            &args,
                            WaitJsonOutput {
                                pane_id: args.pane.clone(),
                                status: "hook_complete".into(),
                                matched: false,
                                elapsed_ms,
                                changed,
                                last_change_ms_ago: now.duration_since(last_change).as_millis()
                                    as u64,
                                pane_dead: live.dead,
                                command: Some(live.command),
                                matched_line: None,
                                cursor: lines.as_ref().map(Vec::len),
                                hook: live.hook,
                                active_children: active_children_for(live.pid),
                                tail,
                            },
                            0,
                        );
                    }
                }
            }
        }

        if let Some(idle_needed) = idle_duration {
            if now.duration_since(last_change) >= idle_needed {
                let children = if args.require_no_children {
                    active_children_for(live.pid)
                } else {
                    Vec::new()
                };
                if !args.require_no_children || children.is_empty() {
                    let tail = lines
                        .as_deref()
                        .map(|l| tail_slice(l, args.tail))
                        .unwrap_or_default();
                    return emit_wait_outcome(
                        &args,
                        WaitJsonOutput {
                            pane_id: args.pane.clone(),
                            status: "idle".into(),
                            matched: false,
                            elapsed_ms,
                            changed,
                            last_change_ms_ago: now.duration_since(last_change).as_millis() as u64,
                            pane_dead: live.dead,
                            command: Some(live.command),
                            matched_line: None,
                            cursor: lines.as_ref().map(Vec::len),
                            hook: live.hook,
                            active_children: children,
                            tail,
                        },
                        0,
                    );
                }
            }
        }

        if now >= deadline {
            let final_lines = lines
                .or_else(|| capture_trimmed_lines(client, &args.pane, true, true, false).ok())
                .unwrap_or_default();
            let tail = tail_slice(&final_lines, args.tail);
            let children = active_children_for(live.pid);
            return emit_wait_outcome(
                &args,
                WaitJsonOutput {
                    pane_id: args.pane.clone(),
                    status: "timeout".into(),
                    matched: false,
                    elapsed_ms,
                    changed,
                    last_change_ms_ago: now.duration_since(last_change).as_millis() as u64,
                    pane_dead: live.dead,
                    command: Some(live.command),
                    matched_line: None,
                    cursor: Some(final_lines.len()),
                    hook: live.hook,
                    active_children: children,
                    tail,
                },
                1,
            );
        }

        let remaining = deadline.saturating_duration_since(now);
        let sleep_for = remaining.min(poll_interval);
        if let Some(w) = watcher.as_ref() {
            let _ = w.wait_timeout(sleep_for);
        } else {
            thread::sleep(sleep_for);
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

fn query_live_pane_state(client: &tmux::TmuxClient, pane_id: &str) -> Option<LivePaneState> {
    let fields = [
        "#{pane_id}",
        "#{pane_pid}",
        "#{pane_current_command}",
        "#{pane_dead}",
        "#{@tnj_seq}",
        "#{@tnj_ts}",
        "#{@tnj_agent}",
        "#{@tnj_kind}",
        "#{@tnj_event}",
        "#{@tnj_summary}",
    ];
    let fmt = fields.join(&FIELD_SEP.to_string());
    let raw = client
        .stdout(["display-message", "-p", "-t", pane_id, fmt.as_str()])
        .ok()?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let mut parts = line.split(FIELD_SEP);
    if parts.next()? != pane_id {
        return None;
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
    Some(LivePaneState {
        pid,
        command,
        dead,
        hook,
    })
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
