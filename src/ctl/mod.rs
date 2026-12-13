use std::io::{self, BufWriter, Write};

use anyhow::{bail, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;

use crate::tmux;

mod buffers;
mod panes;
mod procs;
mod read;
mod send;
mod spawn;
mod wait;

#[derive(Clone, Debug, Args)]
pub struct CtlArgs {
    #[command(subcommand)]
    pub command: CtlCommand,
}

#[derive(Clone, Debug, Subcommand)]
pub enum CtlCommand {
    /// List panes with metadata, OSC 7 remote paths, optional process trees, and agent hook state
    Panes(panes::PanesArgs),
    /// Read bounded or incremental logical lines from a pane
    Read(read::ReadArgs),
    /// Inspect or modify tmux paste buffers
    Buffers(buffers::BuffersArgs),
    /// Safely deliver UTF-8 text or Enter to a target pane with state guards
    Send(send::SendArgs),
    /// Wait for pattern match, agent hook signal, idle state, or pane exit
    Wait(wait::WaitArgs),
    /// Spawn a new pane or window without stealing focus
    Spawn(spawn::SpawnArgs),
    /// Set or clear semantic pane tags (@tnx_role, @tnx_note)
    Tag(spawn::TagArgs),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum CtlScope {
    #[default]
    All,
    Session,
    Window,
    Pane,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct HookState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl HookState {
    pub fn is_empty(&self) -> bool {
        self.seq.is_none()
            && self.ts_ms.is_none()
            && self.agent.is_none()
            && self.kind.is_none()
            && self.event.is_none()
            && self.summary.is_none()
    }

    pub fn from_fields(
        seq: &str,
        ts: &str,
        agent: &str,
        kind: &str,
        event: &str,
        summary: &str,
    ) -> Option<Self> {
        let state = Self {
            seq: non_empty(seq).and_then(|v| v.parse::<u64>().ok()),
            ts_ms: non_empty(ts).and_then(|v| v.parse::<u64>().ok()),
            agent: non_empty(agent).map(ToOwned::to_owned),
            kind: non_empty(kind).map(ToOwned::to_owned),
            event: non_empty(event).map(ToOwned::to_owned),
            summary: non_empty(summary).map(ToOwned::to_owned),
        };
        (!state.is_empty()).then_some(state)
    }
}

pub fn run(args: CtlArgs) -> Result<()> {
    if !tmux::have("tmux") {
        bail!("tmux is not installed or not in PATH");
    }
    let client = tmux::TmuxClient::from_env()?;
    match args.command {
        CtlCommand::Panes(args) => panes::run(&client, args),
        CtlCommand::Read(args) => read::run(&client, args),
        CtlCommand::Buffers(args) => buffers::run(&client, args),
        CtlCommand::Send(args) => send::run(&client, args),
        CtlCommand::Wait(args) => wait::run(&client, args),
        CtlCommand::Spawn(args) => spawn::run_spawn(&client, args),
        CtlCommand::Tag(args) => spawn::run_tag(&client, args),
    }
}

// Older tmux clients render a literal unit separator as the four bytes
// "\037". Use portable TSV and escape tabs and newlines before tmux writes
// each field. Escape the escape prefix first so decoding is unambiguous.
fn metadata_format(fields: &[&str]) -> String {
    fields
        .iter()
        .map(|field| match *field {
            "session_name"
            | "window_name"
            | "pane_current_command"
            | "pane_current_path"
            | "pane_path"
            | "pane_title"
            | "host"
            | "@tnx_role"
            | "@tnx_note"
            | "@tnj_agent"
            | "@tnj_kind"
            | "@tnj_event"
            | "@tnj_summary" => format!("#{{s|~|~7E|;s|\t|~09|;s|\n|~0A|;s|\r|~0D|:{field}}}"),
            _ => format!("#{{{field}}}"),
        })
        .collect::<Vec<_>>()
        .join("\t")
}

fn decode_metadata(row: &str) -> Vec<String> {
    row.split('\t')
        .map(|field| {
            field
                .replace("~09", "\t")
                .replace("~0A", "\n")
                .replace("~0D", "\r")
                .replace("~7E", "~")
        })
        .collect()
}

pub(crate) fn validate_pane_id(value: &str) -> Result<&str> {
    let valid = value
        .strip_prefix('%')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    if !valid {
        bail!("use the stable tmux pane ID, e.g. %42 (got '{value}')");
    }
    Ok(value)
}

fn tag_value(value: &str) -> Option<&str> {
    (!value.trim().is_empty()).then_some(value)
}

pub(crate) fn non_empty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub(crate) fn parse_commands(raw: Option<&str>) -> Result<Vec<String>> {
    let commands: Vec<_> = raw
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if raw.is_some() && commands.is_empty() {
        bail!("command filter requires a nonempty command name");
    }
    Ok(commands)
}

pub(crate) fn write_json<T: Serialize>(value: &T) -> Result<()> {
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    serde_json::to_writer(&mut writer, value)?;
    writeln!(writer)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_commands, validate_pane_id, HookState};

    #[test]
    fn validates_stable_pane_ids() {
        assert_eq!(validate_pane_id("%0").unwrap(), "%0");
        assert_eq!(validate_pane_id("%42").unwrap(), "%42");
        assert!(validate_pane_id("%").is_err());
        assert!(validate_pane_id("0:1.0").is_err());
        assert!(validate_pane_id("%42a").is_err());
    }

    #[test]
    fn parses_csv_and_hook_state() {
        assert_eq!(
            parse_commands(Some(" codex , agy , ")).unwrap(),
            vec!["codex", "agy"]
        );
        assert!(parse_commands(Some(" , ")).is_err());
        assert!(parse_commands(None).unwrap().is_empty());
        assert!(HookState::from_fields("", "", "", "", "", "").is_none());
        let state = HookState::from_fields("5", "1700000", "agy", "complete", "Stop", "ok")
            .expect("hook state");
        assert_eq!(state.seq, Some(5));
        assert_eq!(state.agent.as_deref(), Some("agy"));
    }
}
