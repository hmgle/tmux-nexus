use std::{
    env, fs,
    io::{self, Read},
    path::PathBuf,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::Serialize;

use crate::tmux;

use super::{
    non_empty, parse_csv,
    procs::{matches_command, ProcessTable},
    read::capture_trimmed_lines,
    validate_pane_id, write_json,
};

#[derive(Clone, Debug, Args)]
pub struct SendArgs {
    /// Target pane ID (e.g. %42)
    #[arg(value_name = "PANE_ID")]
    pub pane: String,
    /// Inline UTF-8 text to deliver (reads stdin when neither --text, --file, nor --enter-only is set)
    #[arg(long = "text", conflicts_with_all = ["file", "enter_only"])]
    pub text: Option<String>,
    /// Read UTF-8 text from a file
    #[arg(long = "file", value_name = "PATH", conflicts_with = "enter_only")]
    pub file: Option<PathBuf>,
    /// Press Enter once without pasting any text (requires visual confirmation of draft)
    #[arg(long = "enter-only")]
    pub enter_only: bool,
    /// Send Enter after pasting text
    #[arg(long = "submit")]
    pub submit: bool,
    /// Milliseconds to wait between paste and Enter when --submit is set
    #[arg(long = "delay-ms", value_name = "MS", default_value_t = 300)]
    pub delay_ms: u64,
    /// Comma-separated allowed foreground command names (e.g. codex,agy)
    #[arg(long = "expect-cmd", value_name = "COMMANDS")]
    pub expect_cmd: Option<String>,
    /// Also allow --expect-cmd to match wrappers in the foreground process group
    #[arg(long = "match-procs")]
    pub match_procs: bool,
    /// Require target pane to have bracketed paste mode enabled (bracket_paste_flag == 1)
    #[arg(long = "expect-bracket-paste")]
    pub expect_bracket_paste: bool,
    /// Do not use tmux paste-buffer -p (disable bracketed paste wrapping)
    #[arg(long = "no-bracketed-paste")]
    pub no_bracketed_paste: bool,
    /// Allow control characters in payload (default rejects C0/C1 control chars except LF and tab)
    #[arg(long = "allow-control")]
    pub allow_control: bool,
    /// Allow sending to the caller's own $TMUX_PANE
    #[arg(long = "allow-self")]
    pub allow_self: bool,
    /// Skip pane state safety guards (dead, copy-mode, input-off, synchronize-panes, floating)
    #[arg(long = "no-guard")]
    pub no_guard: bool,
    /// Preserve trailing newlines when reading from stdin or --file
    #[arg(long = "keep-trailing-newline")]
    pub keep_trailing_newline: bool,
    /// Validate target and payload without pasting or pressing Enter
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Output JSON summary including pre-send cursor and hook sequence
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Clone, Debug)]
struct ReceiverState {
    pane_id: String,
    pid: u32,
    command: String,
    dead: bool,
    in_mode: bool,
    input_off: bool,
    sync_panes: bool,
    bracket_paste: Option<bool>,
    floating: bool,
    modal: bool,
    history_size: usize,
    hook_seq: Option<u64>,
}

#[derive(Serialize)]
struct SendJsonOutput {
    pane_id: String,
    bytes: usize,
    submitted: bool,
    enter_only: bool,
    dry_run: bool,
    cursor: usize,
    history_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_hook_seq: Option<u64>,
}

struct BufferGuard<'a> {
    client: &'a tmux::TmuxClient,
    name: String,
    active: bool,
}

impl<'a> BufferGuard<'a> {
    fn new(client: &'a tmux::TmuxClient, name: String) -> Self {
        Self {
            client,
            name,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for BufferGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.client.run_ignore(["delete-buffer", "-b", &self.name]);
        }
    }
}

pub fn run(client: &tmux::TmuxClient, args: SendArgs) -> Result<()> {
    validate_pane_id(&args.pane)?;
    check_not_self(&args.pane, args.allow_self)?;

    let expected_cmds = parse_csv(args.expect_cmd.as_deref());
    if args.expect_cmd.is_some() && expected_cmds.is_empty() {
        bail!("--expect-cmd requires a nonempty command name");
    }
    let payload = if args.enter_only {
        None
    } else {
        let raw = load_payload(&args)?;
        validate_payload(&raw, args.allow_control)?;
        Some(raw)
    };

    let receiver = || {
        check_receiver(
            client,
            &args.pane,
            &expected_cmds,
            args.match_procs,
            args.expect_bracket_paste,
            args.no_guard,
        )
    };

    let state = receiver()?;
    let pre_lines = capture_trimmed_lines(client, &args.pane, true, true, false)?;
    let cursor = pre_lines.len();
    let bytes = payload.as_ref().map_or(0, String::len);
    let submitted = args.enter_only || args.submit;

    if args.dry_run {
        return emit_result(
            &args,
            SendJsonOutput {
                pane_id: state.pane_id,
                bytes,
                submitted,
                enter_only: args.enter_only,
                dry_run: true,
                cursor,
                history_size: state.history_size,
                before_hook_seq: state.hook_seq,
            },
        );
    }

    if let Some(text) = payload.as_deref() {
        let buffer_name = unique_buffer_name();
        client
            .run_with_input(
                ["load-buffer", "-b", buffer_name.as_str(), "-"],
                text.as_bytes(),
            )
            .context("failed to load payload into temporary tmux buffer")?;
        let mut guard = BufferGuard::new(client, buffer_name.clone());

        receiver()?;

        let mut paste_args = vec!["paste-buffer", "-r", "-d", "-b", buffer_name.as_str()];
        if !args.no_bracketed_paste {
            paste_args.push("-p");
        }
        paste_args.extend(["-t", args.pane.as_str()]);
        client
            .run(paste_args)
            .with_context(|| format!("failed to paste into pane {}", args.pane))?;
        guard.disarm();

        if args.submit {
            if args.delay_ms > 0 {
                thread::sleep(Duration::from_millis(args.delay_ms));
            }
            receiver()?;
            client
                .run(["send-keys", "-t", args.pane.as_str(), "Enter"])
                .with_context(|| format!("failed to send Enter to pane {}", args.pane))?;
        }
    } else {
        receiver()?;
        client
            .run(["send-keys", "-t", args.pane.as_str(), "Enter"])
            .with_context(|| format!("failed to send Enter to pane {}", args.pane))?;
    }

    emit_result(
        &args,
        SendJsonOutput {
            pane_id: state.pane_id,
            bytes,
            submitted,
            enter_only: args.enter_only,
            dry_run: false,
            cursor,
            history_size: state.history_size,
            before_hook_seq: state.hook_seq,
        },
    )
}

fn emit_result(args: &SendArgs, output: SendJsonOutput) -> Result<()> {
    if args.json {
        return write_json(&output);
    }
    println!("{}", output.cursor);
    Ok(())
}

fn check_not_self(target: &str, allow_self: bool) -> Result<()> {
    if allow_self {
        return Ok(());
    }
    if let Ok(caller) = env::var("TMUX_PANE") {
        if !caller.is_empty() && caller == target {
            bail!("refusing to send input to the caller's own pane {target} (use --allow-self to override)");
        }
    }
    Ok(())
}

fn load_payload(args: &SendArgs) -> Result<String> {
    if let Some(text) = args.text.as_ref() {
        return Ok(text.clone());
    }
    let raw = if let Some(path) = args.file.as_ref() {
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?
    } else {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read UTF-8 payload from stdin")?;
        buf
    };
    if args.keep_trailing_newline {
        Ok(raw)
    } else {
        Ok(raw.trim_end_matches('\n').to_string())
    }
}

pub(crate) fn validate_payload(text: &str, allow_control: bool) -> Result<()> {
    if text.trim().is_empty() {
        bail!("payload must be non-empty UTF-8 text");
    }
    if !allow_control && has_disallowed_control_chars(text) {
        bail!(
            "payload contains disallowed control characters (only LF and tab are permitted by default; use --allow-control to override)"
        );
    }
    Ok(())
}

fn has_disallowed_control_chars(text: &str) -> bool {
    text.chars().any(|ch| {
        let code = ch as u32;
        matches!(code, 0x00..=0x08 | 0x0b..=0x1f | 0x7f..=0x9f)
    })
}

fn query_receiver_state(client: &tmux::TmuxClient, target: &str) -> Result<ReceiverState> {
    let raw = client
        .stdout([
            "display-message",
            "-p",
            "-t",
            target,
            "#{pane_id}\t#{pane_pid}\t#{pane_current_command}\t#{pane_dead}\t#{pane_in_mode}\t#{pane_input_off}\t#{synchronize-panes}\t#{bracket_paste_flag}\t#{pane_floating_flag}\t#{pane_modal_flag}\t#{history_size}\t#{@tnj_seq}",
        ])
        .with_context(|| format!("target pane {target} is not reachable"))?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let mut parts = line.split('\t');
    let pane_id = parts.next().unwrap_or_default().to_string();
    if pane_id != target {
        bail!("target pane {target} does not exist");
    }
    Ok(ReceiverState {
        pane_id,
        pid: parts.next().unwrap_or_default().parse().unwrap_or_default(),
        command: parts.next().unwrap_or_default().to_string(),
        dead: parts.next() == Some("1"),
        in_mode: parts.next() == Some("1"),
        input_off: parts.next() == Some("1"),
        sync_panes: parts.next() == Some("1"),
        bracket_paste: parts.next().filter(|s| !s.is_empty()).map(|s| s == "1"),
        floating: parts.next() == Some("1"),
        modal: parts.next() == Some("1"),
        history_size: parts.next().unwrap_or_default().parse().unwrap_or_default(),
        hook_seq: non_empty(parts.next().unwrap_or_default()).and_then(|v| v.parse().ok()),
    })
}

fn check_receiver(
    client: &tmux::TmuxClient,
    target: &str,
    expected_cmds: &[String],
    match_procs: bool,
    expect_bracket_paste: bool,
    no_guard: bool,
) -> Result<ReceiverState> {
    let state = query_receiver_state(client, target)?;
    if !no_guard {
        let mut issues = Vec::new();
        if state.dead {
            issues.push("pane_dead=1");
        }
        if state.in_mode {
            issues.push("pane_in_mode=1");
        }
        if state.input_off {
            issues.push("pane_input_off=1");
        }
        if state.sync_panes {
            issues.push("synchronize-panes=1");
        }
        if state.floating {
            issues.push("pane_floating_flag=1");
        }
        if state.modal {
            issues.push("pane_modal_flag=1");
        }
        if !issues.is_empty() {
            bail!(
                "refusing to send to pane {target}: unsafe pane state ({})",
                issues.join(", ")
            );
        }
    }
    if expect_bracket_paste && state.bracket_paste.is_none() {
        bail!("refusing to send to pane {target}: tmux does not report bracket_paste_flag");
    }
    if expect_bracket_paste && state.bracket_paste == Some(false) {
        bail!(
            "refusing to send to pane {target}: bracketed paste is off (command={})",
            state.command
        );
    }
    if !expected_cmds.is_empty() {
        let subtree = if match_procs
            && state.pid > 0
            && !matches_command(&state.command, &[], expected_cmds, false)
        {
            ProcessTable::snapshot()?.subtree(state.pid)
        } else {
            Vec::new()
        };
        if !matches_command(&state.command, &subtree, expected_cmds, match_procs) {
            bail!(
                "refusing to send to pane {target}: expected command in [{}], observed '{}'",
                expected_cmds.join(", "),
                state.command
            );
        }
    }
    Ok(state)
}

fn unique_buffer_name() -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("tnx-send-{pid}-{nanos}")
}

#[cfg(test)]
mod tests {
    use super::{has_disallowed_control_chars, validate_payload};

    #[test]
    fn rejects_control_characters_but_allows_lf_and_tab_and_utf8() {
        assert!(!has_disallowed_control_chars("hello\tworld\n你好\n"));
        assert!(has_disallowed_control_chars("hello\r\n"));
        assert!(has_disallowed_control_chars("escape \x1b[31mred"));
        assert!(has_disallowed_control_chars("ctrl-c \x03"));
        assert!(validate_payload("   \n  ", false).is_err());
        assert!(validate_payload("line 1\nline 2", false).is_ok());
        assert!(validate_payload("raw\x1b", true).is_ok());
    }
}
