use std::{
    process::{Command, Stdio},
    sync::Arc,
};

use anyhow::{Context, Result};

use super::{choose_with_preview, command, selected_rows, ManagerContext, Row};
use crate::{
    picker::{preview::PreviewProvider, PreviewContent},
    tmux,
};

pub(super) fn run(action: Option<&str>, context: &ManagerContext) -> Result<()> {
    let mut copyq_items_count = None;
    if action != Some("buffer") && tmux::have("copyq") {
        match copyq_count() {
            Ok(count) => copyq_items_count = Some(count),
            Err(_) => {
                let _ = Command::new("copyq")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                std::thread::sleep(std::time::Duration::from_millis(150));
                match copyq_count() {
                    Ok(count) => copyq_items_count = Some(count),
                    Err(_) if action == Some("system") => {
                        anyhow::bail!(
                            "CopyQ is installed but its clipboard service is unavailable"
                        );
                    }
                    Err(_) => {}
                }
            }
        }
    }

    if let Some(count) = copyq_items_count {
        let mut rows = Vec::with_capacity(count);
        let mut contents: Vec<Vec<u8>> = Vec::with_capacity(count);
        for index in 0..count {
            let id = index.to_string();
            let content = copyq_output(["read", id.as_str()])?;
            rows.push(Row::new(&id, one_line(&String::from_utf8_lossy(&content))));
            contents.push(content);
        }
        let preview_contents = Arc::new(contents);
        let provider_contents = Arc::clone(&preview_contents);
        let preview = PreviewProvider::Sync(Box::new(move |idx| {
            provider_contents
                .get(idx)
                .map(|bytes| PreviewContent::plain(String::from_utf8_lossy(bytes)))
                .unwrap_or_default()
        }));
        let selected = choose_with_preview(
            &rows,
            context,
            "clipboard> ",
            "TAB selects multiple clipboard entries",
            true,
            true,
            preview,
        )?;
        for index in selected {
            if let Some(bytes) = preview_contents.get(index) {
                paste_bytes(context, bytes)?;
            }
        }
    } else {
        let output = context.tmux.stdout([
            "list-buffers",
            "-F",
            "#{buffer_name}\t#{buffer_size}\t#{buffer_sample}",
        ])?;
        let rows: Vec<Row> = output
            .lines()
            .filter_map(|line| {
                let mut fields = line.splitn(3, '\t');
                Some(Row::new(
                    fields.next()?,
                    format!(
                        "{:>8} bytes  {}",
                        fields.next()?,
                        fields.next().unwrap_or_default()
                    ),
                ))
            })
            .collect();
        let selected = selected_rows(
            &rows,
            context,
            "buffer> ",
            "TAB selects multiple tmux buffers",
            true,
            Some("buffer"),
        )?;
        let commands = selected
            .iter()
            .map(|row| {
                if let Some(pane) = context.origin_pane.as_deref() {
                    command(["paste-buffer", "-t", pane, "-b", row.id.as_str()])
                } else {
                    command(["paste-buffer", "-b", row.id.as_str()])
                }
            })
            .collect::<Vec<_>>();
        if !commands.is_empty() {
            context.tmux.run_commands(&commands)?;
        }
    }
    Ok(())
}

fn copyq_count() -> Result<usize> {
    let output = copyq_output(["count"])?;
    String::from_utf8_lossy(&output)
        .trim()
        .parse()
        .context("CopyQ returned an invalid item count")
}

fn copyq_output<const N: usize>(args: [&str; N]) -> Result<Vec<u8>> {
    let output = Command::new("copyq")
        .args(args)
        .output()
        .context("failed to execute CopyQ")?;
    if !output.status.success() {
        anyhow::bail!(
            "CopyQ failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn paste_bytes(context: &ManagerContext, content: &[u8]) -> Result<()> {
    let name = format!("tnx-{}", std::process::id());
    let mut args = vec!["load-buffer", "-b", name.as_str(), "-", ";", "paste-buffer"];
    if let Some(pane) = context.origin_pane.as_deref() {
        args.extend(["-t", pane]);
    }
    args.extend([
        "-b",
        name.as_str(),
        ";",
        "delete-buffer",
        "-b",
        name.as_str(),
    ]);
    context.tmux.run_with_input(args, content)
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
