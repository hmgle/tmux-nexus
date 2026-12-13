use std::{
    ffi::{OsStr, OsString},
    io::Write,
    process::{Child, Command, Output, Stdio},
    sync::OnceLock,
};

use anyhow::{Context, Result};

use crate::util::version_at_least;

pub fn escape_tmux_arg(arg: &str) -> String {
    // tmux treats a trailing unescaped ';' on a CLI argument as a command
    // separator and strips one '\' before a trailing ';'.
    if let Some(prefix) = arg.strip_suffix(';') {
        format!("{prefix}\\;")
    } else {
        arg.into()
    }
}

pub fn have(program: &str) -> bool {
    which::which(program).is_ok()
}

#[derive(Clone, Debug, Default)]
pub struct TmuxClient {
    args: Vec<OsString>,
}

impl TmuxClient {
    pub fn from_env() -> Result<Self> {
        Ok(Self::with_args(tmux_args_from_env()?))
    }

    pub fn with_args<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("tmux");
        command.args(&self.args);
        command
    }

    pub fn output<I, S>(&self, args: I) -> Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        self.command()
            .args(&args)
            .output()
            .with_context(|| format!("failed to execute tmux {}", display_args(&args)))
    }

    /// Start independent tmux commands together, then return stdout in input order.
    pub fn stdout_many(&self, commands: Vec<Vec<OsString>>) -> Result<Vec<String>> {
        let mut children = Vec::with_capacity(commands.len());
        for args in commands {
            match self
                .command()
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(child) => children.push((args, child)),
                Err(error) => {
                    terminate_children(children);
                    return Err(error).with_context(|| {
                        format!("failed to execute tmux {}", display_args(&args))
                    });
                }
            }
        }

        let mut outputs = Vec::with_capacity(children.len());
        let mut first_error = None;
        for (args, child) in children {
            match child.wait_with_output() {
                Ok(output) if output.status.success() => {
                    outputs.push(String::from_utf8_lossy(&output.stdout).to_string());
                }
                Ok(output) => {
                    if first_error.is_none() {
                        first_error = Some(anyhow::anyhow!(
                            "tmux {} failed: {}",
                            display_args(&args),
                            String::from_utf8_lossy(&output.stderr).trim()
                        ));
                    }
                    outputs.push(String::new());
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error =
                            Some(anyhow::Error::new(error).context(format!(
                                "failed to wait for tmux {}",
                                display_args(&args)
                            )));
                    }
                    outputs.push(String::new());
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(outputs)
    }

    pub fn stdout<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.output(args)?;
        if !output.status.success() {
            anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub fn try_stdout<I, S>(&self, args: I) -> Option<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.output(args).ok()?;
        output.status.success().then(|| {
            String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_string()
        })
    }

    pub fn run<I, S>(&self, args: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.output(args)?;
        if !output.status.success() {
            anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }

    pub fn run_with_input<I, S>(&self, args: I, input: &[u8]) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        let mut child = self
            .command()
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to execute tmux {}", display_args(&args)))?;
        if let Some(stdin) = child.stdin.as_mut() {
            stdin.write_all(input)?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }

    /// Run an ordered tmux command sequence through one client process.
    pub fn run_commands(&self, commands: &[Vec<OsString>]) -> Result<()> {
        let mut args = Vec::new();
        for command in commands.iter().filter(|command| !command.is_empty()) {
            if !args.is_empty() {
                args.push(";".into());
            }
            args.extend(command.iter().cloned());
        }
        if args.is_empty() {
            return Ok(());
        }
        self.run(args)
    }

    /// Run an ordered tmux command sequence, deferring it to a pane-scoped
    /// `pane-exited` hook when executing inside a floating popup pane.
    ///
    /// On tmux builds where `display-popup` creates a modal floating pane,
    /// `window_set_active_pane` is a no-op for every other pane in the same
    /// window while `w->modal != NULL`, and popup teardown restores the
    /// pre-popup pane and zoom state. Queuing the commands on the ephemeral
    /// popup pane's `pane-exited` hook runs them immediately after
    /// `server_destroy_pane` removes the modal popup and pops zoom.
    pub fn run_or_defer_after_popup(
        &self,
        popup_pane: Option<&str>,
        commands: &[Vec<OsString>],
    ) -> Result<()> {
        let Some(popup_pane) = popup_pane.filter(|pane| !pane.is_empty()) else {
            return self.run_commands(commands);
        };
        let Some(hook_command) = format_command_sequence(commands) else {
            return Ok(());
        };
        self.run([
            "set-hook",
            "-p",
            "-t",
            popup_pane,
            "pane-exited",
            hook_command.as_str(),
        ])
    }

    pub fn run_ignore<I, S>(&self, args: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let _ = self.output(args);
    }

    pub fn spawn_wait_for(&self, channel: &str) -> Result<Child> {
        self.command()
            .args(["wait-for", "--", &escape_tmux_arg(channel)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to spawn tmux wait-for {channel}"))
    }
}

fn terminate_children(children: Vec<(Vec<OsString>, Child)>) {
    for (_, mut child) in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub fn parse_pane_flags(raw: &str) -> (&str, &str) {
    raw.split_once(',').unwrap_or((raw, ""))
}

pub fn is_floating_popup_pane(
    env_pane: &str,
    origin_pane: Option<&str>,
    floating_flag: &str,
    modal_flag: &str,
) -> bool {
    !env_pane.is_empty()
        && (modal_flag == "1" || (floating_flag == "1" && origin_pane != Some(env_pane)))
}

fn format_command_sequence(commands: &[Vec<OsString>]) -> Option<String> {
    let mut rendered = Vec::new();
    for command in commands.iter().filter(|command| !command.is_empty()) {
        let line = command
            .iter()
            .map(|arg| quote_command_arg(&arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        rendered.push(line);
    }
    (!rendered.is_empty()).then(|| rendered.join(" ; "))
}

fn quote_command_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'))
    {
        return arg.to_string();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\"'\"'");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

fn tmux_args_from_env() -> Result<Vec<OsString>> {
    let Some(raw) = std::env::var_os("TNX_TMUX_ARGS") else {
        return Ok(Vec::new());
    };
    let raw = raw.to_string_lossy();
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    shell_words::split(&raw)
        .context("failed to parse TNX_TMUX_ARGS")
        .map(|parts| parts.into_iter().map(OsString::from).collect())
}

pub fn stdout<I, S>(args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    TmuxClient::from_env()?.stdout(args)
}

pub fn try_stdout<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    TmuxClient::from_env().ok()?.try_stdout(args)
}

pub fn run<I, S>(args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    TmuxClient::from_env()?.run(args)
}

pub fn run_ignore<I, S>(args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if let Ok(client) = TmuxClient::from_env() {
        client.run_ignore(args);
    }
}

pub fn display_message(message: &str) {
    if have("tmux") {
        run_ignore(["display-message", message]);
    } else {
        eprintln!("{message}");
    }
}

pub fn show_option(name: &str) -> Option<String> {
    stdout(["show-option", "-gqv", name])
        .ok()
        .and_then(|value| parse_show_option_output(&value))
}

fn parse_show_option_output(output: &str) -> Option<String> {
    let value = output.trim_end_matches(['\r', '\n']);
    (!value.is_empty()).then(|| value.to_string())
}

pub fn show_options(prefix: &str) -> Result<Vec<(String, String)>> {
    let output = stdout(["show-options", "-gq"])?;
    Ok(parse_options_with_prefix(&output, prefix))
}

pub fn parse_options_with_prefix(output: &str, prefix: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(parse_show_option_line)
        .filter(|(name, _)| name.starts_with(prefix))
        .collect()
}

fn parse_show_option_line(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once(' ')?;
    Some((name.to_string(), unquote_option_value(value)))
}

fn unquote_option_value(value: &str) -> String {
    shell_words::split(value)
        .ok()
        .and_then(|mut parts| (parts.len() == 1).then(|| parts.remove(0)))
        .unwrap_or_else(|| value.to_string())
}

pub fn command_version(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn capture_flags_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        command_version("tmux", &["-V"]).is_some_and(|version| version_at_least(&version, 3, 7, 0))
    })
}

pub fn write_to_command(program: &str, args: &[&str], input: &str) -> Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;

    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(input.as_bytes())
            .with_context(|| format!("failed to write to {program}"))?;
    }

    let status = child.wait()?;
    if !status.success() {
        anyhow::bail!("{program} exited with status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{
        format_command_sequence, is_floating_popup_pane, parse_pane_flags, parse_show_option_line,
        parse_show_option_output,
    };

    #[test]
    fn detects_floating_popup_pane_safely_across_tmux_versions() {
        // tmux 3.4 (no floating/modal flags): never a floating popup pane, even without origin.
        assert!(!is_floating_popup_pane("%0", Some("%0"), "", ""));
        assert!(!is_floating_popup_pane("%0", None, "", ""));
        assert!(!is_floating_popup_pane("%0", Some("%9"), "", ""));

        // tmux 3.7c (floating panes exist, display-popup is still a client overlay).
        assert!(!is_floating_popup_pane("%0", Some("%0"), "0", ""));
        assert!(!is_floating_popup_pane("%5", Some("%5"), "1", ""));

        // tmux next-3.9+ (display-popup creates a modal floating pane).
        assert!(is_floating_popup_pane("%3", Some("%0"), "1", "1"));
        assert!(is_floating_popup_pane("%3", None, "1", "1"));
        assert!(is_floating_popup_pane("%6", Some("%5"), "1", "1"));
        assert!(is_floating_popup_pane("%3", Some("%0"), "1", ""));

        assert_eq!(parse_pane_flags("1,1"), ("1", "1"));
        assert_eq!(parse_pane_flags(","), ("", ""));
        assert_eq!(parse_pane_flags("0,"), ("0", ""));
    }

    #[test]
    fn formats_and_quotes_deferred_tmux_hook_commands() {
        let commands = vec![
            vec![
                OsString::from("switch-client"),
                OsString::from("-t"),
                OsString::from("$0"),
            ],
            vec![
                OsString::from("select-window"),
                OsString::from("-t"),
                OsString::from("$0:@1"),
            ],
            vec![
                OsString::from("select-pane"),
                OsString::from("-t"),
                OsString::from("%2"),
            ],
            vec![
                OsString::from("send-keys"),
                OsString::from("-t"),
                OsString::from("%2"),
                OsString::from("-X"),
                OsString::from("search-forward-text"),
                OsString::from("it's ; $HOME \"quoted\""),
            ],
        ];
        assert_eq!(
            format_command_sequence(&commands).as_deref(),
            Some(
                "switch-client -t '$0' ; select-window -t '$0:@1' ; select-pane -t '%2' ; send-keys -t '%2' -X search-forward-text 'it'\"'\"'s ; $HOME \"quoted\"'"
            )
        );
        assert_eq!(format_command_sequence(&[Vec::new()]), None);
    }

    #[test]
    fn parses_unquoted_tmux_option() {
        assert_eq!(
            parse_show_option_line("@tmux_nexus_scope all"),
            Some(("@tmux_nexus_scope".into(), "all".into()))
        );
    }

    #[test]
    fn parses_quoted_tmux_option() {
        assert_eq!(
            parse_show_option_line("@tmux_nexus_popup_width \"80%\""),
            Some(("@tmux_nexus_popup_width".into(), "80%".into()))
        );
    }

    #[test]
    fn show_option_output_preserves_spaces() {
        assert_eq!(parse_show_option_output(" \n"), Some(" ".into()));
        assert_eq!(parse_show_option_output("a \n"), Some("a ".into()));
        assert_eq!(parse_show_option_output("~\n"), Some("~".into()));
        assert_eq!(parse_show_option_output("\n"), None);
        assert_eq!(parse_show_option_output(""), None);
    }
}
