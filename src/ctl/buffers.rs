use std::io::{self, Read};

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde::Serialize;

use crate::tmux;

use super::write_json;

#[derive(Clone, Debug, Args)]
pub struct BuffersArgs {
    #[command(subcommand)]
    pub command: BuffersCommand,
}

#[derive(Clone, Debug, Subcommand)]
pub enum BuffersCommand {
    /// List tmux paste buffers
    List {
        #[arg(long = "json")]
        json: bool,
    },
    /// Read a tmux buffer (defaults to the most recent buffer)
    Get {
        #[arg(value_name = "NAME")]
        name: Option<String>,
        #[arg(long = "json")]
        json: bool,
    },
    /// Write nonempty UTF-8 text from --text or stdin into a named buffer
    Set {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long = "text")]
        text: Option<String>,
        #[arg(long = "json")]
        json: bool,
    },
    /// Delete a named tmux buffer
    Delete {
        #[arg(value_name = "NAME")]
        name: String,
    },
}

#[derive(Serialize)]
struct BufferSummary {
    name: String,
    size: usize,
    sample: String,
}

#[derive(Serialize)]
struct BufferListOutput {
    count: usize,
    buffers: Vec<BufferSummary>,
}

#[derive(Serialize)]
struct BufferContentOutput {
    name: String,
    bytes: usize,
    content: String,
}

pub fn run(client: &tmux::TmuxClient, args: BuffersArgs) -> Result<()> {
    match args.command {
        BuffersCommand::List { json } => list_buffers(client, json),
        BuffersCommand::Get { name, json } => get_buffer(client, name.as_deref(), json),
        BuffersCommand::Set { name, text, json } => set_buffer(client, &name, text, json),
        BuffersCommand::Delete { name } => delete_buffer(client, &name),
    }
}

fn list_buffers(client: &tmux::TmuxClient, json: bool) -> Result<()> {
    let raw = match client.stdout([
        "list-buffers",
        "-F",
        "#{buffer_name}\t#{buffer_size}\t#{buffer_sample}",
    ]) {
        Ok(out) => out,
        Err(err) if err.to_string().contains("no buffers") => String::new(),
        Err(err) => return Err(err),
    };
    let buffers: Vec<BufferSummary> = raw
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let name = parts.next()?.to_string();
            if name.is_empty() {
                return None;
            }
            let size = parts.next().unwrap_or_default().parse().unwrap_or_default();
            let sample = parts.next().unwrap_or_default().to_string();
            Some(BufferSummary { name, size, sample })
        })
        .collect();

    if json {
        return write_json(&BufferListOutput {
            count: buffers.len(),
            buffers,
        });
    }

    for buf in &buffers {
        println!("{}\t{}\t{}", buf.name, buf.size, buf.sample);
    }
    Ok(())
}

fn get_buffer(client: &tmux::TmuxClient, name: Option<&str>, json: bool) -> Result<()> {
    let resolved_name = match name {
        Some(name) => name.to_string(),
        None => {
            let first = client
                .stdout(["list-buffers", "-F", "#{buffer_name}"])
                .context("no tmux buffers available")?;
            let Some(top) = first.lines().next().filter(|s| !s.is_empty()) else {
                bail!("no tmux buffers available");
            };
            top.to_string()
        }
    };
    let content = client
        .stdout(["show-buffer", "-b", &tmux::escape_tmux_arg(&resolved_name)])
        .with_context(|| format!("failed to read buffer '{resolved_name}'"))?;
    if json {
        return write_json(&BufferContentOutput {
            name: resolved_name,
            bytes: content.len(),
            content,
        });
    }
    print!("{content}");
    Ok(())
}

fn set_buffer(
    client: &tmux::TmuxClient,
    name: &str,
    text: Option<String>,
    json: bool,
) -> Result<()> {
    if name.trim().is_empty() {
        bail!("buffer name must not be empty");
    }
    let payload = match text {
        Some(text) => text,
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("failed to read buffer content from stdin")?;
            buf
        }
    };
    // tmux silently ignores an empty load-buffer and retains any old value.
    if payload.is_empty() {
        bail!("buffer content must not be empty (use buffers delete to remove a buffer)");
    }
    client
        .run_with_input(
            ["load-buffer", "-b", &tmux::escape_tmux_arg(name), "-"],
            payload.as_bytes(),
        )
        .with_context(|| format!("failed to set buffer '{name}'"))?;
    if json {
        return write_json(&BufferContentOutput {
            name: name.to_string(),
            bytes: payload.len(),
            content: payload,
        });
    }
    Ok(())
}

fn delete_buffer(client: &tmux::TmuxClient, name: &str) -> Result<()> {
    client
        .run(["delete-buffer", "-b", &tmux::escape_tmux_arg(name)])
        .with_context(|| format!("failed to delete buffer '{name}'"))
}
