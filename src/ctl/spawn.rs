use std::{env, ffi::OsString, path::PathBuf};

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::Serialize;

use crate::tmux::{self, escape_tmux_arg};

use super::{tag_value, validate_pane_id, write_json};

#[derive(Clone, Debug, Args)]
pub struct SpawnArgs {
    /// Working directory for the new pane/window (default: current directory)
    #[arg(long = "cwd", value_name = "DIR")]
    pub cwd: Option<PathBuf>,
    /// Target pane to split (default: $TMUX_PANE)
    #[arg(short = 't', long = "target", value_name = "PANE_ID")]
    pub target: Option<String>,
    /// Create a new window instead of splitting a pane
    #[arg(long = "window")]
    pub window: bool,
    /// Optional window name when --window is set
    #[arg(long = "name", value_name = "NAME", requires = "window")]
    pub name: Option<String>,
    /// Split horizontally (left/right, tmux split-window -h)
    #[arg(long = "horizontal", conflicts_with_all = ["vertical", "window"])]
    pub horizontal: bool,
    /// Split vertically (top/bottom, tmux split-window -v)
    #[arg(long = "vertical", conflicts_with = "window")]
    pub vertical: bool,
    /// Pane size passed to tmux split-window -l (e.g. 50% or 40)
    #[arg(long = "size", value_name = "SIZE", conflicts_with = "window")]
    pub size: Option<String>,
    /// Focus the newly created pane/window (default: keep caller focus via -d)
    #[arg(long = "focus")]
    pub focus: bool,
    /// Allow splitting even when synchronize-panes is enabled
    #[arg(long = "allow-sync", conflicts_with = "window")]
    pub allow_sync: bool,
    /// Optional semantic @tnx_role tag to attach to the spawned pane
    #[arg(long = "role", value_name = "ROLE")]
    pub role: Option<String>,
    /// Optional semantic @tnx_note tag to attach to the spawned pane
    #[arg(long = "note", value_name = "NOTE")]
    pub note: Option<String>,
    /// Output JSON instead of printing only the spawned pane ID
    #[arg(long = "json")]
    pub json: bool,
    /// Command and arguments to execute directly inside the new pane
    #[arg(last = true)]
    pub command: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct TagArgs {
    /// Target pane ID (e.g. %42)
    #[arg(value_name = "PANE_ID")]
    pub pane: String,
    /// Set @tnx_role on the target pane
    #[arg(long = "role", value_name = "ROLE", conflicts_with = "clear_role")]
    pub role: Option<String>,
    /// Clear @tnx_role on the target pane
    #[arg(long = "clear-role")]
    pub clear_role: bool,
    /// Set @tnx_note on the target pane
    #[arg(long = "note", value_name = "NOTE", conflicts_with = "clear_note")]
    pub note: Option<String>,
    /// Clear @tnx_note on the target pane
    #[arg(long = "clear-note")]
    pub clear_note: bool,
    /// Output JSON
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Serialize)]
struct SpawnJsonOutput {
    pane_id: String,
    window_id: String,
    session_id: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Serialize)]
struct TagJsonOutput {
    pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

pub fn run_spawn(client: &tmux::TmuxClient, args: SpawnArgs) -> Result<()> {
    let cwd = resolve_cwd(args.cwd)?;
    let escaped_cwd = escape_tmux_format(&cwd);

    let target = args
        .target
        .or_else(|| env::var("TMUX_PANE").ok().filter(|v| !v.is_empty()));
    let mut query = vec!["display-message", "-p"];
    if let Some(target) = target.as_deref() {
        query.extend(["-t", validate_pane_id(target)?]);
    }
    query.push("#{pane_id}\t#{session_id}\t#{synchronize-panes}");
    let raw = client
        .stdout(query)
        .context("failed to resolve spawn target")?;
    let mut fields = raw.trim_end_matches(['\r', '\n']).split('\t');
    let pane = fields.next().unwrap_or_default();
    let session = fields.next().unwrap_or_default();
    if pane.is_empty() || session.is_empty() || target.as_deref().is_some_and(|id| id != pane) {
        bail!("spawn target does not exist");
    }
    if !args.window && !args.allow_sync && fields.next() != Some("0") {
        bail!("synchronized input is enabled in target pane {pane} (use --allow-sync to override)");
    }

    // new-window takes a session and optional window index, never a pane ID.
    let (command, destination) = if args.window {
        ("new-window", format!("{session}:"))
    } else {
        ("split-window", pane.to_string())
    };
    let mut tmux_args: Vec<OsString> = vec![
        command.into(),
        "-P".into(),
        "-F".into(),
        "#{pane_id}\t#{window_id}\t#{session_id}".into(),
        "-c".into(),
        OsString::from(escape_tmux_arg(&escaped_cwd)),
        "-t".into(),
        destination.into(),
    ];
    if !args.focus {
        tmux_args.push("-d".into());
    }
    if args.window {
        if let Some(name) = args.name.as_deref() {
            tmux_args.extend(["-n".into(), OsString::from(escape_tmux_arg(name))]);
        }
    } else {
        if args.horizontal {
            tmux_args.push("-h".into());
        } else if args.vertical {
            tmux_args.push("-v".into());
        }
        if let Some(size) = args.size.as_deref() {
            tmux_args.extend(["-l".into(), OsString::from(escape_tmux_arg(size))]);
        }
    }

    tmux_args.push("--".into());
    if let [program] = args.command.as_slice() {
        // Force tmux's argv mode even for one program. Passing a single
        // shell string would depend on the user's default-shell syntax.
        // env treats any operand containing '=' as an assignment.
        if !program.contains('=') {
            tmux_args.extend(["/usr/bin/env".into(), "--".into()]);
        } else {
            tmux_args.extend([
                "/bin/sh".into(),
                "-c".into(),
                r#"exec "$1""#.into(),
                "sh".into(),
            ]);
        }
    }
    tmux_args.extend(
        args.command
            .iter()
            .map(|arg| OsString::from(escape_tmux_arg(arg))),
    );

    let raw = client
        .stdout(tmux_args)
        .context("failed to spawn tmux pane")?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let mut parts = line.split('\t');
    let pane_id = parts.next().unwrap_or_default().to_string();
    let window_id = parts.next().unwrap_or_default().to_string();
    let session_id = parts.next().unwrap_or_default().to_string();
    if pane_id.is_empty() {
        bail!("tmux did not return a pane ID");
    }

    if let Some(role) = args.role.as_deref().and_then(tag_value) {
        client.run([
            "set-option",
            "-p",
            "-t",
            pane_id.as_str(),
            "@tnx_role",
            &escape_tmux_arg(role),
        ])?;
    }
    if let Some(note) = args.note.as_deref().and_then(tag_value) {
        client.run([
            "set-option",
            "-p",
            "-t",
            pane_id.as_str(),
            "@tnx_note",
            &escape_tmux_arg(note),
        ])?;
    }

    if args.json {
        return write_json(&SpawnJsonOutput {
            pane_id,
            window_id,
            session_id,
            cwd,
            role: args
                .role
                .as_deref()
                .and_then(tag_value)
                .map(ToOwned::to_owned),
            note: args
                .note
                .as_deref()
                .and_then(tag_value)
                .map(ToOwned::to_owned),
        });
    }

    println!("{pane_id}");
    Ok(())
}

pub fn run_tag(client: &tmux::TmuxClient, args: TagArgs) -> Result<()> {
    validate_pane_id(&args.pane)?;
    // Verify pane exists.
    let actual = client
        .stdout([
            "display-message",
            "-p",
            "-t",
            args.pane.as_str(),
            "#{pane_id}",
        ])
        .with_context(|| format!("pane {} is not reachable", args.pane))?;
    if actual.trim() != args.pane {
        bail!("pane {} does not exist", args.pane);
    }

    if args.clear_role {
        client.run_ignore(["set-option", "-pu", "-t", args.pane.as_str(), "@tnx_role"]);
    } else if let Some(role) = args.role.as_deref() {
        client.run([
            "set-option",
            "-p",
            "-t",
            args.pane.as_str(),
            "@tnx_role",
            &escape_tmux_arg(role),
        ])?;
    }

    if args.clear_note {
        client.run_ignore(["set-option", "-pu", "-t", args.pane.as_str(), "@tnx_note"]);
    } else if let Some(note) = args.note.as_deref() {
        client.run([
            "set-option",
            "-p",
            "-t",
            args.pane.as_str(),
            "@tnx_note",
            &escape_tmux_arg(note),
        ])?;
    }

    let raw = client.stdout([
        "display-message",
        "-p",
        "-t",
        args.pane.as_str(),
        &super::metadata_format(&["@tnx_role", "@tnx_note"]),
    ])?;
    let line = raw.trim_end_matches(['\r', '\n']);
    let fields = super::decode_metadata(line);
    let mut parts = fields.iter().map(String::as_str);
    let role = tag_value(parts.next().unwrap_or_default()).map(ToOwned::to_owned);
    let note = tag_value(parts.next().unwrap_or_default()).map(ToOwned::to_owned);

    if args.json {
        return write_json(&TagJsonOutput {
            pane_id: args.pane,
            role,
            note,
        });
    }

    println!(
        "{}\t{}\t{}",
        args.pane,
        role.as_deref().unwrap_or("-"),
        note.as_deref().unwrap_or("-")
    );
    Ok(())
}

fn resolve_cwd(cwd: Option<PathBuf>) -> Result<String> {
    let dir = match cwd {
        Some(path) => {
            if path.is_absolute() {
                path
            } else {
                env::current_dir()?.join(path)
            }
        }
        None => env::current_dir()?,
    };
    if !dir.is_dir() {
        bail!("working directory does not exist: {}", dir.display());
    }
    let canonical = dir.canonicalize().unwrap_or(dir);
    Ok(canonical.to_string_lossy().into_owned())
}

pub(crate) fn escape_tmux_format(value: &str) -> String {
    value.replace('#', "##")
}

#[cfg(test)]
mod tests {
    use super::escape_tmux_format;

    #[test]
    fn escapes_literal_hashes_for_tmux_format_expansion() {
        assert_eq!(escape_tmux_format("/tmp/c#proj/#1"), "/tmp/c##proj/##1");
        assert_eq!(escape_tmux_format("/tmp/plain"), "/tmp/plain");
    }
}
