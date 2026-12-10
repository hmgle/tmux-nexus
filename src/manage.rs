use std::{
    cell::RefCell, collections::HashMap, env, ffi::OsString, process::Command, str::FromStr,
};

use anyhow::{Context, Result};
use clap::Args;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    picker::{
        preview::PreviewProvider, reexec_in_popup_if_needed, ItemSource, PickerItem, PickerOutcome,
        PickerRequest, PickerSession, PopupGeometry, PreviewContent,
    },
    tmux,
};

mod clipboard;
mod process;
mod workspace;

const CATEGORIES: &[(&str, &str)] = &[
    ("history", "Search pane history"),
    ("copy-mode", "Run a copy-mode command"),
    ("session", "Manage sessions"),
    ("window", "Manage windows"),
    ("pane", "Manage panes"),
    ("command", "Insert a tmux command"),
    ("keybinding", "Run a key binding"),
    ("clipboard", "Paste clipboard history"),
    ("process", "Inspect or signal processes"),
    ("menu", "Run a configured command"),
];

const DEFAULT_PANE_FORMAT: &str = "#S:#{window_index}.#{pane_index}: [#{window_name}:#{pane_title}] #{pane_current_command} [#{pane_width}x#{pane_height}] [history #{history_size}/#{history_limit}] #{?pane_active,[active],[inactive]}";
const META_SENTINEL: &str = "__TNX_META__\t";

#[derive(Clone, Debug, Default, Args)]
pub struct ManageArgs {
    #[arg(value_name = "CATEGORY")]
    pub category: Option<String>,
    #[arg(value_name = "ACTION")]
    pub action: Option<String>,
    #[arg(long = "in-popup", hide = true)]
    pub in_popup: bool,
    #[arg(long = "origin-pane", hide = true)]
    pub origin_pane: Option<String>,
}

#[derive(Clone, Debug)]
struct ManagerConfig {
    key: String,
    order: Vec<String>,
    popup_width: String,
    popup_height: String,
    preview: bool,
    preview_follow: bool,
    preview_width: u8,
    confirm: bool,
    switch_current: bool,
    session_format: Option<String>,
    window_format: Option<String>,
    pane_format: Option<String>,
    pane_remote: PaneRemoteMode,
    window_filter: Option<String>,
    menu: Option<String>,
    menu_popup: bool,
    menu_popup_width: String,
    menu_popup_height: String,
}

struct ManagerContext {
    config: ManagerConfig,
    tmux: tmux::TmuxClient,
    in_popup: bool,
    origin_pane: Option<String>,
    popup_pane: Option<String>,
    session: RefCell<Option<PickerSession>>,
    prefetched_panes: RefCell<Option<PaneSnapshot>>,
}

impl ManagerContext {
    fn with_session<T>(&self, f: impl FnOnce(&mut PickerSession) -> Result<T>) -> Result<T> {
        let mut slot = self.session.borrow_mut();
        if slot.is_none() {
            *slot = Some(PickerSession::enter()?);
        }
        f(slot.as_mut().expect("session initialized"))
    }

    fn leave_session(&self) {
        if let Some(mut session) = self.session.borrow_mut().take() {
            session.leave();
        }
    }

    fn take_prefetched_panes(&self) -> Option<PaneSnapshot> {
        self.prefetched_panes.borrow_mut().take()
    }
}

#[derive(Clone, Debug)]
struct Row {
    id: String,
    display: String,
}

#[derive(Clone, Debug)]
struct SessionEntry {
    row: Row,
    attached_clients: usize,
}

#[derive(Clone, Debug)]
struct WindowEntry {
    row: Row,
    session_id: String,
    window_id: String,
}

#[derive(Clone, Debug)]
struct PaneEntry {
    row: Row,
    session_id: String,
    window_id: String,
    pane_id: String,
    floating: bool,
    modal: bool,
    pane_path: String,
    host: String,
}

struct PaneSnapshot {
    panes: Vec<PaneEntry>,
    current_session: String,
    current_pane: String,
}

struct LoadedManagerState {
    config: ManagerConfig,
    origin_pane: Option<String>,
    popup_pane: Option<String>,
    prefetched_panes: Option<PaneSnapshot>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PaneRemoteMode {
    #[default]
    Auto,
    Always,
    Off,
}

impl FromStr for PaneRemoteMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "off" => Ok(Self::Off),
            _ => Err("expected auto, always, or off".into()),
        }
    }
}

impl PaneRemoteMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Off => "off",
        }
    }
}

pub fn run(args: ManageArgs) -> Result<()> {
    ensure_program("tmux", "tmux is required for manage")?;
    let client = tmux::TmuxClient::from_env()?;

    // If invoked non-interactively inside tmux (e.g. via `run-shell -b`),
    // re-exec ourselves directly inside a single `tmux display-popup -E`.
    if !args.in_popup && !crate::picker::terminal::stdin_is_tty() && env::var_os("TMUX").is_some() {
        let config = ManagerConfig::load_from_client(&client)?;
        let origin = args
            .origin_pane
            .clone()
            .or_else(|| env::var("TMUX_PANE").ok().filter(|v| !v.is_empty()))
            .or_else(|| client.try_stdout(["display-message", "-p", "#{pane_id}"]));
        let mut forward: Vec<OsString> = vec!["manage".into()];
        if let Some(cat) = args.category.as_deref() {
            forward.push(cat.into());
        }
        if let Some(act) = args.action.as_deref() {
            forward.push(act.into());
        }
        if let Some(pane) = origin {
            forward.push("--origin-pane".into());
            forward.push(pane.into());
        }
        let geom = PopupGeometry::centered(&config.popup_width, &config.popup_height)
            .with_title(" tmux-nexus ");
        if reexec_in_popup_if_needed(args.in_popup, &geom, &forward, &client)? {
            return Ok(());
        }
    }

    // Fast path: for `pane` category without env pane_format override, fetch
    // options + current pane + all formatted panes in ONE tmux IPC call.
    let loaded = if args.category.as_deref() == Some("pane")
        && env::var("TNX_MANAGER_PANE_FORMAT")
            .ok()
            .filter(|v| !v.is_empty())
            .is_none()
    {
        load_config_and_pane_snapshot(&client, args.origin_pane.as_deref(), args.in_popup)?
    } else {
        let (config, origin_pane, popup_pane) = ManagerConfig::load_with_popup_state(
            &client,
            args.origin_pane.as_deref(),
            args.in_popup,
        )?;
        LoadedManagerState {
            config,
            origin_pane,
            popup_pane,
            prefetched_panes: None,
        }
    };

    let config = loaded.config;
    let origin_pane = loaded.origin_pane.filter(|v| !v.is_empty());
    let popup_pane = loaded.popup_pane;
    let prefetched_panes = loaded.prefetched_panes;

    if args.category.as_deref() == Some("history") {
        let mut session = PickerSession::enter()?;
        let res = crate::cli::run_search_in_session(
            &mut session,
            origin_pane.as_deref(),
            popup_pane.as_deref(),
        );
        session.leave();
        return res;
    }

    let context = ManagerContext {
        config,
        tmux: client,
        in_popup: args.in_popup,
        origin_pane,
        popup_pane,
        session: RefCell::new(None),
        prefetched_panes: RefCell::new(prefetched_panes),
    };

    let category = match args.category {
        Some(category) => category,
        None => select_category(&context)?,
    };
    if category.is_empty() {
        context.leave_session();
        return Ok(());
    }

    let result = match category.as_str() {
        "history" => context.with_session(|session| {
            crate::cli::run_search_in_session(
                session,
                context.origin_pane.as_deref(),
                context.popup_pane.as_deref(),
            )
        }),
        "copy-mode" => run_copy_mode(args.action.as_deref(), &context),
        "session" => workspace::run_session(args.action.as_deref(), &context),
        "window" => workspace::run_window(args.action.as_deref(), &context),
        "pane" => workspace::run_pane(args.action.as_deref(), &context),
        "command" => run_command(&context),
        "keybinding" => run_keybinding(&context),
        "clipboard" => clipboard::run(args.action.as_deref(), &context),
        "process" => process::run(args.action.as_deref(), &context),
        "menu" => run_menu(&context),
        other => anyhow::bail!("unknown manager category '{other}'"),
    };
    context.leave_session();
    result
}

impl ManagerConfig {
    fn load() -> Result<Self> {
        let client = tmux::TmuxClient::from_env()?;
        Self::load_from_client(&client)
    }

    fn load_from_client(client: &tmux::TmuxClient) -> Result<Self> {
        let output = client.stdout(["show-options", "-gq"])?;
        Self::from_options_output(&output)
    }

    fn load_with_popup_state(
        client: &tmux::TmuxClient,
        explicit_origin: Option<&str>,
        in_popup: bool,
    ) -> Result<(Self, Option<String>, Option<String>)> {
        let env_pane = in_popup
            .then(|| env::var("TMUX_PANE").ok())
            .flatten()
            .filter(|id| !id.is_empty());
        let (options_text, pane_flags) = if let Some(pane) = env_pane.as_deref() {
            let meta_fmt = format!("{META_SENTINEL}#{{pane_floating_flag}},#{{pane_modal_flag}}");
            match client.stdout([
                "show-options",
                "-gq",
                ";",
                "display-message",
                "-p",
                "-t",
                pane,
                meta_fmt.as_str(),
            ]) {
                Ok(output) => {
                    let mut opts = String::new();
                    let mut flags = None;
                    for line in output.lines() {
                        if let Some(rest) = line.strip_prefix(META_SENTINEL) {
                            flags = Some(rest.to_string());
                        } else {
                            opts.push_str(line);
                            opts.push('\n');
                        }
                    }
                    (opts, flags)
                }
                Err(_) => (client.stdout(["show-options", "-gq"])?, None),
            }
        } else {
            (client.stdout(["show-options", "-gq"])?, None)
        };

        let config = Self::from_options_output(&options_text)?;
        let origin_pane = explicit_origin
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                in_popup
                    .then(|| parse_origin_pane_option(&options_text))
                    .flatten()
            });
        let popup_pane = env_pane.zip(pane_flags).and_then(|(id, raw)| {
            let (floating, modal) = tmux::parse_pane_flags(&raw);
            tmux::is_floating_popup_pane(&id, origin_pane.as_deref(), floating, modal).then_some(id)
        });
        Ok((config, origin_pane, popup_pane))
    }

    fn from_options_output(output: &str) -> Result<Self> {
        let options: HashMap<String, String> =
            tmux::parse_options_with_prefix(output, "@tmux_nexus_manager_")
                .into_iter()
                .filter_map(|(name, value)| {
                    name.strip_prefix("@tmux_nexus_manager_")
                        .map(|key| (key.to_string(), value))
                })
                .collect();
        let get = |name: &str, env_name: &str| {
            env::var(env_name)
                .ok()
                .filter(|value| !value.is_empty())
                .or_else(|| options.get(name).filter(|value| !value.is_empty()).cloned())
        };
        let boolean = |name: &str, env_name: &str, default: bool| -> Result<bool> {
            match get(name, env_name) {
                None => Ok(default),
                Some(value) => parse_bool(&value)
                    .with_context(|| format!("invalid manager setting {env_name}/manager_{name}")),
            }
        };
        let mut order: Vec<String> = get("order", "TNX_MANAGER_ORDER")
            .unwrap_or_else(|| {
                "history|copy-mode|session|window|pane|command|keybinding|clipboard|process".into()
            })
            .split('|')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        let menu = get("menu", "TNX_MANAGER_MENU");
        let key = env::var("TNX_MANAGER_KEY")
            .ok()
            .or_else(|| options.get("key").cloned())
            .unwrap_or_else(|| "F".into());
        if menu.is_some() && !order.iter().any(|item| item == "menu") {
            order.push("menu".into());
        }
        let popup_width =
            get("popup_width", "TNX_MANAGER_POPUP_WIDTH").unwrap_or_else(|| "86%".into());
        let popup_height =
            get("popup_height", "TNX_MANAGER_POPUP_HEIGHT").unwrap_or_else(|| "58%".into());
        validate_popup_size(&popup_width)?;
        validate_popup_size(&popup_height)?;

        Ok(Self {
            key,
            order,
            popup_width,
            popup_height,
            preview: boolean("preview", "TNX_MANAGER_PREVIEW", true)?,
            preview_follow: boolean("preview_follow", "TNX_MANAGER_PREVIEW_FOLLOW", true)?,
            preview_width: get("preview_width", "TNX_MANAGER_PREVIEW_WIDTH")
                .map(|value| parse_preview_width(&value))
                .transpose()
                .context("invalid manager setting TNX_MANAGER_PREVIEW_WIDTH/manager_preview_width")?
                .unwrap_or(50),
            confirm: boolean("confirm", "TNX_MANAGER_CONFIRM", true)?,
            switch_current: boolean("switch_current", "TNX_MANAGER_SWITCH_CURRENT", false)?,
            session_format: get("session_format", "TNX_MANAGER_SESSION_FORMAT"),
            window_format: get("window_format", "TNX_MANAGER_WINDOW_FORMAT"),
            pane_format: get("pane_format", "TNX_MANAGER_PANE_FORMAT"),
            pane_remote: get("pane_remote", "TNX_MANAGER_PANE_REMOTE")
                .map(|value| {
                    value.parse().map_err(|error: String| {
                        anyhow::anyhow!(
                            "invalid manager setting TNX_MANAGER_PANE_REMOTE/manager_pane_remote: {error}"
                        )
                    })
                })
                .transpose()?
                .unwrap_or_default(),
            window_filter: get("window_filter", "TNX_MANAGER_WINDOW_FILTER"),
            menu,
            menu_popup: boolean("menu_popup", "TNX_MANAGER_MENU_POPUP", false)?,
            menu_popup_width: get("menu_popup_width", "TNX_MANAGER_MENU_POPUP_WIDTH")
                .unwrap_or_else(|| "50%".into()),
            menu_popup_height: get("menu_popup_height", "TNX_MANAGER_MENU_POPUP_HEIGHT")
                .unwrap_or_else(|| "50%".into()),
        })
    }
}

fn parse_origin_pane_option(output: &str) -> Option<String> {
    tmux::parse_options_with_prefix(output, "@tnx_origin_pane")
        .into_iter()
        .find(|(k, _)| k == "@tnx_origin_pane")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

fn load_config_and_pane_snapshot(
    client: &tmux::TmuxClient,
    explicit_origin: Option<&str>,
    in_popup: bool,
) -> Result<LoadedManagerState> {
    let display = format!(
        "#{{?#{{@tmux_nexus_manager_pane_format}},#S:#{{window_index}}.#{{pane_index}}: #{{E:@tmux_nexus_manager_pane_format}},{DEFAULT_PANE_FORMAT}}}"
    );
    let format = format!(
        "#{{session_id}}\t#{{window_id}}\t#{{pane_id}}\t#{{pane_floating_flag}},#{{pane_modal_flag}}\t#{{pane_path}}\t#{{host}}\t{display}"
    );
    let meta_fmt = format!("{META_SENTINEL}#{{session_id}}\t#{{pane_id}}");
    let mut args: Vec<&str> = vec!["show-options", "-gq", ";", "display-message", "-p"];
    if let Some(pane) = explicit_origin.filter(|v| !v.is_empty()) {
        args.extend(["-t", pane]);
    }
    args.extend([
        meta_fmt.as_str(),
        ";",
        "list-panes",
        "-a",
        "-F",
        format.as_str(),
    ]);
    let output = client.stdout(args)?;

    let mut options_text = String::new();
    let mut meta_session = String::new();
    let mut meta_pane = String::new();
    let mut pane_lines = Vec::new();
    let mut saw_meta = false;

    for line in output.lines() {
        if !saw_meta {
            if let Some(rest) = line.strip_prefix(META_SENTINEL) {
                if let Some((sess, pane)) = rest.split_once('\t') {
                    meta_session = sess.to_string();
                    meta_pane = pane.to_string();
                }
                saw_meta = true;
            } else {
                options_text.push_str(line);
                options_text.push('\n');
            }
        } else {
            pane_lines.push(line);
        }
    }

    let config = ManagerConfig::from_options_output(&options_text)?;
    let origin_pane = explicit_origin
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            in_popup
                .then(|| parse_origin_pane_option(&options_text))
                .flatten()
        });
    if !saw_meta {
        return Ok(LoadedManagerState {
            config,
            origin_pane,
            popup_pane: None,
            prefetched_panes: None,
        });
    }

    let all_panes: Vec<PaneEntry> = pane_lines
        .into_iter()
        .filter_map(parse_pane_entry)
        .collect();
    let popup_pane = if in_popup {
        env::var("TMUX_PANE")
            .ok()
            .filter(|id| !id.is_empty())
            .and_then(|id| {
                all_panes
                    .iter()
                    .find(|pane| pane.pane_id == id)
                    .filter(|pane| {
                        tmux::is_floating_popup_pane(
                            &id,
                            origin_pane.as_deref(),
                            if pane.floating { "1" } else { "0" },
                            if pane.modal { "1" } else { "0" },
                        )
                    })
                    .map(|_| id)
            })
    } else {
        None
    };

    let panes: Vec<PaneEntry> = all_panes
        .into_iter()
        .filter(|pane| {
            popup_pane
                .as_deref()
                .is_none_or(|popup| pane.pane_id != popup)
        })
        .map(|mut pane| {
            if let Some(context) =
                render_pane_context(&pane.pane_path, &pane.host, config.pane_remote)
            {
                pane.row.display.push_str(" [");
                pane.row.display.push_str(&context);
                pane.row.display.push(']');
            }
            pane
        })
        .collect();

    let (current_session, current_pane) = if let Some(orig) = origin_pane.as_deref() {
        let sess = panes
            .iter()
            .find(|p| p.pane_id == orig)
            .map(|p| p.session_id.clone())
            .unwrap_or(meta_session);
        (sess, orig.to_string())
    } else {
        (meta_session, meta_pane)
    };

    Ok(LoadedManagerState {
        config,
        origin_pane,
        popup_pane,
        prefetched_panes: Some(PaneSnapshot {
            panes,
            current_session,
            current_pane,
        }),
    })
}

fn select_category(context: &ManagerContext) -> Result<String> {
    let config = &context.config;
    let in_copy_mode = if let Some(pane) = context.origin_pane.as_deref() {
        context
            .tmux
            .try_stdout(["display-message", "-p", "-t", pane, "#{pane_in_mode}"])
    } else {
        context
            .tmux
            .try_stdout(["display-message", "-p", "#{pane_in_mode}"])
    }
    .as_deref()
        == Some("1");
    let rows: Vec<Row> = config
        .order
        .iter()
        .filter(|category| category.as_str() != "copy-mode" || in_copy_mode)
        .filter(|category| category.as_str() != "menu" || config.menu.is_some())
        .filter_map(|category| {
            CATEGORIES
                .iter()
                .find(|(name, _)| name == category)
                .map(|(name, description)| Row::new(*name, format!("{name:<12} {description}")))
        })
        .collect();
    Ok(
        choose(&rows, context, "manage> ", "Select a feature", false, None)?
            .first()
            .map(|index| rows[*index].id.clone())
            .unwrap_or_default(),
    )
}

fn run_copy_mode(action: Option<&str>, context: &ManagerContext) -> Result<()> {
    const COMMANDS: &[(&str, &str, bool)] = &[
        ("append-selection", "Append selection to clipboard", false),
        (
            "append-selection-and-cancel",
            "Append selection and cancel",
            false,
        ),
        ("back-to-indentation", "Move to indentation", false),
        ("begin-selection", "Begin selection", false),
        ("bottom-line", "Move to bottom line", false),
        ("cancel", "Cancel copy mode", false),
        ("clear-selection", "Clear selection", false),
        ("copy-end-of-line", "Copy to end of line", false),
        (
            "copy-end-of-line-and-cancel",
            "Copy to end and cancel",
            false,
        ),
        (
            "copy-pipe-end-of-line",
            "Copy to end through a shell command",
            true,
        ),
        ("copy-line", "Copy line", false),
        ("copy-line-and-cancel", "Copy line and cancel", false),
        ("copy-selection", "Copy selection", false),
        (
            "copy-selection-and-cancel",
            "Copy selection and cancel",
            false,
        ),
        ("cursor-down", "Move cursor down", false),
        ("cursor-left", "Move cursor left", false),
        ("cursor-right", "Move cursor right", false),
        ("cursor-up", "Move cursor up", false),
        ("end-of-line", "Move to end of line", false),
        ("goto-line", "Go to line", true),
        ("history-bottom", "Scroll to history bottom", false),
        ("history-top", "Scroll to history top", false),
        ("jump-again", "Repeat last jump", false),
        ("jump-backward", "Jump backward to text", true),
        ("jump-forward", "Jump forward to text", true),
        ("jump-to-mark", "Jump to mark", false),
        ("middle-line", "Move to middle line", false),
        ("next-matching-bracket", "Next matching bracket", false),
        ("next-paragraph", "Next paragraph", false),
        ("next-word", "Next word", false),
        ("page-down", "Page down", false),
        ("page-up", "Page up", false),
        (
            "previous-matching-bracket",
            "Previous matching bracket",
            false,
        ),
        ("previous-paragraph", "Previous paragraph", false),
        ("previous-word", "Previous word", false),
        ("rectangle-toggle", "Toggle rectangle selection", false),
        ("refresh-from-pane", "Refresh from pane", false),
        ("search-again", "Repeat search", false),
        ("search-backward", "Search backward", true),
        ("search-forward", "Search forward", true),
        ("select-line", "Select line", false),
        ("select-word", "Select word", false),
        ("start-of-line", "Move to start of line", false),
        ("top-line", "Move to top line", false),
    ];
    let selected = if let Some(action) = action {
        COMMANDS.iter().find(|(name, _, _)| name == &action)
    } else {
        let choices: Vec<Row> = COMMANDS
            .iter()
            .map(|(name, description, _)| Row::new(*name, format!("{name:<34} {description}")))
            .collect();
        choose(
            &choices,
            context,
            "copy-mode> ",
            "Select a copy-mode command",
            false,
            None,
        )?
        .first()
        .and_then(|index| COMMANDS.get(*index))
    };
    let Some((name, _, requires_arg)) = selected else {
        return Ok(());
    };
    if *requires_arg {
        if let Some(value) = prompt_text(context, &format!("{name}> "), "Enter command argument")? {
            context.leave_session();
            let mut args = vec!["send-keys"];
            if let Some(pane) = context.origin_pane.as_deref() {
                args.extend(["-t", pane]);
            }
            args.extend(["-X", name, value.as_str()]);
            context.tmux.run(args)?;
        }
    } else {
        context.leave_session();
        let mut args = vec!["send-keys"];
        if let Some(pane) = context.origin_pane.as_deref() {
            args.extend(["-t", pane]);
        }
        args.extend(["-X", name]);
        context.tmux.run(args)?;
    }
    Ok(())
}

fn run_command(context: &ManagerContext) -> Result<()> {
    let output = context.tmux.stdout(["list-commands"])?;
    let rows: Vec<Row> = output
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(|id| Row::new(id, line)))
        .collect();
    if let Some(row) =
        selected_rows(&rows, context, "command> ", "Select a command", false, None)?.first()
    {
        context.leave_session();
        context
            .tmux
            .run(["command-prompt", "-I", row.id.as_str()])?;
    }
    Ok(())
}

fn run_keybinding(context: &ManagerContext) -> Result<()> {
    let output = context.tmux.stdout(["list-keys"])?;
    let rows: Vec<Row> = output
        .lines()
        .enumerate()
        .map(|(index, line)| Row::new(index.to_string(), line))
        .collect();
    let selected = selected_rows(
        &rows,
        context,
        "binding> ",
        "Select a key binding",
        false,
        None,
    )?;
    let Some(row) = selected.first() else {
        return Ok(());
    };
    context.leave_session();
    execute_binding(&context.tmux, &row.display)
}

fn execute_binding(client: &tmux::TmuxClient, line: &str) -> Result<()> {
    let parts = shell_words::split(line).context("failed to parse tmux key binding")?;
    if parts.first().map(String::as_str) != Some("bind-key") {
        anyhow::bail!("unsupported key binding output: {line}");
    }
    let mut index = 1;
    let mut copy_mode = false;
    while index < parts.len() {
        match parts[index].as_str() {
            "-r" | "-n" => index += 1,
            "-T" | "-N" => {
                if parts[index] == "-T"
                    && parts
                        .get(index + 1)
                        .is_some_and(|value| value.starts_with("copy-mode"))
                {
                    copy_mode = true;
                }
                index += 2;
            }
            _ => break,
        }
    }
    index += 1;
    if index >= parts.len() {
        anyhow::bail!("binding has no command: {line}");
    }
    if copy_mode {
        client.run_ignore(["copy-mode"]);
    }
    client.run(parts[index..].iter().map(String::as_str))
}

fn run_menu(context: &ManagerContext) -> Result<()> {
    let config = &context.config;
    let Some(raw) = config.menu.as_deref() else {
        tmux::display_message("tmux-nexus: manager menu is not configured");
        return Ok(());
    };
    let entries = parse_menu(raw)?;
    let rows: Vec<Row> = entries
        .iter()
        .enumerate()
        .map(|(index, (label, _))| Row::new(index.to_string(), label))
        .collect();
    let selected = choose(
        &rows,
        context,
        "menu> ",
        "Select a configured command",
        false,
        None,
    )?;
    let Some(index) = selected.first() else {
        return Ok(());
    };
    let command = &entries[*index].1;
    context.leave_session();
    if config.menu_popup {
        if context.in_popup {
            let status = Command::new("sh").args(["-c", command.as_str()]).status()?;
            if !status.success() {
                anyhow::bail!("menu command exited with status {status}");
            }
            Ok(())
        } else {
            context.tmux.run([
                "display-popup",
                "-E",
                "-w",
                config.menu_popup_width.as_str(),
                "-h",
                config.menu_popup_height.as_str(),
                "-d",
                "#{pane_current_path}",
                command.as_str(),
            ])
        }
    } else {
        context.tmux.run([
            "run-shell",
            "-b",
            "-c",
            "#{pane_current_path}",
            command.as_str(),
        ])
    }
}

fn parse_menu(raw: &str) -> Result<Vec<(String, String)>> {
    let normalized = raw.replace("\\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut entries = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        while index < lines.len() && lines[index].is_empty() {
            index += 1;
        }
        if index >= lines.len() {
            break;
        }
        let label = lines[index].trim();
        index += 1;
        if label == "nil--" {
            break;
        }
        let command = lines
            .get(index)
            .context("manager menu entry is missing a command")?
            .trim();
        index += 1;
        if label.is_empty() || command.is_empty() {
            anyhow::bail!("manager menu labels and commands must not be empty");
        }
        if entries.iter().any(|(existing, _)| existing == label) {
            anyhow::bail!("duplicate manager menu label '{label}'");
        }
        entries.push((label.to_string(), command.to_string()));
    }
    Ok(entries)
}

fn session_entries(config: &ManagerConfig, client: &tmux::TmuxClient) -> Result<Vec<SessionEntry>> {
    let display = config
        .session_format
        .as_deref()
        .map(|format| format!("#S: {format}"))
        .unwrap_or_else(|| {
            "#{session_name}: #{session_windows} windows #{?session_attached,[attached],[detached]}"
                .into()
        });
    let output = client.stdout([
        "list-sessions",
        "-F",
        &format!("#{{session_id}}\t#{{session_attached}}\t{display}"),
    ])?;
    Ok(output.lines().filter_map(parse_session_entry).collect())
}

fn parse_session_entry(line: &str) -> Option<SessionEntry> {
    let mut fields = line.splitn(3, '\t');
    let id = fields.next()?;
    let attached_clients = fields.next()?.parse().ok()?;
    let display = fields.next().unwrap_or_default();
    Some(SessionEntry {
        row: Row::new(id, display),
        attached_clients,
    })
}

fn window_entries(config: &ManagerConfig, client: &tmux::TmuxClient) -> Result<Vec<WindowEntry>> {
    let display = config
        .window_format
        .as_deref()
        .map(|format| format!("#S:#{{window_index}}: {format}"))
        .unwrap_or_else(|| {
            "#S:#{window_index}: #{window_name} #{?window_active,[active],[inactive]}".into()
        });
    let format = format!("#{{session_id}}\t#{{window_id}}\t{display}");
    let mut args = vec!["list-windows", "-a"];
    if let Some(filter) = config.window_filter.as_deref() {
        args.extend(["-f", filter]);
    }
    args.extend(["-F", format.as_str()]);
    let output = client.stdout(args)?;
    Ok(output.lines().filter_map(parse_window_entry).collect())
}

fn window_target(session_id: &str, window_id: &str) -> String {
    format!("{session_id}:{window_id}")
}

fn parse_window_entry(line: &str) -> Option<WindowEntry> {
    let mut fields = line.splitn(3, '\t');
    let session_id = fields.next()?.to_string();
    let window_id = fields.next()?.to_string();
    let display = fields.next().unwrap_or_default();
    Some(WindowEntry {
        row: Row::new(window_target(&session_id, &window_id), display),
        session_id,
        window_id,
    })
}

fn pane_snapshot(context: &ManagerContext) -> Result<PaneSnapshot> {
    if let Some(prefetched) = context.take_prefetched_panes() {
        return Ok(prefetched);
    }
    let config = &context.config;
    let client = &context.tmux;
    let display = config
        .pane_format
        .as_deref()
        .map(|format| format!("#S:#{{window_index}}.#{{pane_index}}: {format}"))
        .unwrap_or_else(|| DEFAULT_PANE_FORMAT.into());
    let format = format!(
        "#{{session_id}}\t#{{window_id}}\t#{{pane_id}}\t#{{pane_floating_flag}},#{{pane_modal_flag}}\t#{{pane_path}}\t#{{host}}\t{display}"
    );
    let mut args: Vec<&str> = vec!["display-message", "-p"];
    if let Some(pane) = context.origin_pane.as_deref() {
        args.extend(["-t", pane]);
    }
    args.extend([
        "#{session_id}\t#{pane_id}",
        ";",
        "list-panes",
        "-a",
        "-F",
        format.as_str(),
    ]);
    let output = client.stdout(args)?;
    let (current, entries) = output
        .split_once('\n')
        .context("tmux returned no pane snapshot")?;
    let (current_session, current_pane) = current
        .split_once('\t')
        .context("tmux returned invalid current pane identifiers")?;
    let popup_pane = context.popup_pane.as_deref();
    let panes = entries
        .lines()
        .filter_map(parse_pane_entry)
        .filter(|pane| popup_pane.is_none_or(|popup| pane.pane_id != popup))
        .map(|mut pane| {
            if let Some(context) =
                render_pane_context(&pane.pane_path, &pane.host, config.pane_remote)
            {
                pane.row.display.push_str(" [");
                pane.row.display.push_str(&context);
                pane.row.display.push(']');
            }
            pane
        })
        .collect();
    Ok(PaneSnapshot {
        panes,
        current_session: current_session.to_string(),
        current_pane: current_pane.to_string(),
    })
}

fn parse_pane_entry(line: &str) -> Option<PaneEntry> {
    let mut fields = line.splitn(7, '\t');
    let session_id = fields.next()?.to_string();
    let window_id = fields.next()?.to_string();
    let pane_id = fields.next()?.to_string();
    let (floating_flag, modal_flag) = tmux::parse_pane_flags(fields.next()?);
    let pane_path = fields.next().unwrap_or_default().to_string();
    let host = fields.next().unwrap_or_default().to_string();
    let display = fields.next().unwrap_or_default();
    Some(PaneEntry {
        row: Row::new(&pane_id, display),
        session_id,
        window_id,
        pane_id,
        floating: floating_flag == "1",
        modal: modal_flag == "1",
        pane_path,
        host,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PanePath<'a> {
    authority: &'a str,
    path: &'a str,
}

const REMOTE_CONTEXT_MAX_WIDTH: usize = 48;

fn render_pane_context(pane_path: &str, host: &str, mode: PaneRemoteMode) -> Option<String> {
    if mode == PaneRemoteMode::Off {
        return None;
    }

    let parsed = parse_pane_path(pane_path)?;
    let local = is_local_authority(parsed.authority, host);
    if mode == PaneRemoteMode::Auto && local {
        return None;
    }

    let path = percent_decode(parsed.path).unwrap_or_else(|| parsed.path.to_string());
    let context = if parsed.authority.is_empty() {
        path
    } else {
        format!("{}:{}", parsed.authority, path)
    };
    Some(truncate_display(&context, REMOTE_CONTEXT_MAX_WIDTH))
}

fn parse_pane_path(value: &str) -> Option<PanePath<'_>> {
    let value = value.strip_prefix("file://")?;
    let separator = value.find('/')?;
    Some(PanePath {
        authority: &value[..separator],
        path: &value[separator..],
    })
}

fn is_local_authority(authority: &str, host: &str) -> bool {
    let authority = authority.trim_end_matches('.');
    if authority.is_empty() || authority.eq_ignore_ascii_case("localhost") {
        return true;
    }

    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }

    authority.eq_ignore_ascii_case(host)
        || authority.eq_ignore_ascii_case(short_hostname(host))
        || short_hostname(authority).eq_ignore_ascii_case(host)
}

fn short_hostname(host: &str) -> &str {
    host.split('.').next().unwrap_or(host)
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            output.push(bytes[index]);
            index += 1;
            continue;
        }

        if index + 2 >= bytes.len() {
            output.push(b'%');
            index += 1;
            continue;
        }

        let Some(high) = (bytes[index + 1] as char).to_digit(16) else {
            output.push(b'%');
            index += 1;
            continue;
        };
        let Some(low) = (bytes[index + 2] as char).to_digit(16) else {
            output.push(b'%');
            index += 1;
            continue;
        };
        output.push((high * 16 + low) as u8);
        index += 3;
    }
    String::from_utf8(output).ok()
}

fn truncate_display(value: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(value) <= max_width {
        return value.to_string();
    }
    if max_width <= 3 {
        return ".".repeat(max_width);
    }

    let content_width = max_width - 3;
    let left_width = content_width.div_ceil(2);
    let right_width = content_width / 2;
    let left = take_graphemes(value, left_width, false);
    let right = take_graphemes(value, right_width, true);
    format!("{left}...{right}")
}

fn take_graphemes(value: &str, max_width: usize, from_end: bool) -> String {
    let graphemes: Vec<&str> = value.graphemes(true).collect();
    let iterator: Box<dyn Iterator<Item = &&str>> = if from_end {
        Box::new(graphemes.iter().rev())
    } else {
        Box::new(graphemes.iter())
    };
    let mut selected = Vec::new();
    let mut width = 0;
    for grapheme in iterator {
        let grapheme_width = UnicodeWidthStr::width(*grapheme);
        if width + grapheme_width > max_width {
            break;
        }
        selected.push(*grapheme);
        width += grapheme_width;
    }
    if from_end {
        selected.into_iter().rev().collect()
    } else {
        selected.concat()
    }
}

fn resolve_action(
    action: Option<&str>,
    actions: &[&str],
    context: &ManagerContext,
    prompt: &str,
) -> Result<String> {
    if let Some(action) = action {
        if actions.contains(&action) {
            return Ok(action.to_string());
        }
        anyhow::bail!("unknown action '{action}'");
    }
    let rows = rows(actions);
    Ok(
        choose(&rows, context, prompt, "Select an action", false, None)?
            .first()
            .map(|index| rows[*index].id.clone())
            .unwrap_or_default(),
    )
}

fn selected_rows<'a>(
    rows: &'a [Row],
    context: &ManagerContext,
    prompt: &str,
    header: &str,
    multi: bool,
    preview_kind: Option<&str>,
) -> Result<Vec<&'a Row>> {
    Ok(choose(rows, context, prompt, header, multi, preview_kind)?
        .into_iter()
        .filter_map(|index| rows.get(index))
        .collect())
}

fn choose(
    rows: &[Row],
    context: &ManagerContext,
    prompt: &str,
    header: &str,
    multi: bool,
    preview_kind: Option<&str>,
) -> Result<Vec<usize>> {
    let preview = build_preview_provider(rows, preview_kind, &context.tmux);
    choose_with_preview(
        rows,
        context,
        prompt,
        header,
        multi,
        preview_kind.is_some(),
        preview,
    )
}

fn choose_with_preview(
    rows: &[Row],
    context: &ManagerContext,
    prompt: &str,
    header: &str,
    multi: bool,
    has_preview: bool,
    preview: PreviewProvider,
) -> Result<Vec<usize>> {
    if rows.is_empty() {
        tmux::display_message("tmux-nexus: no manager items available");
        return Ok(Vec::new());
    }
    let config = &context.config;
    let items: Vec<PickerItem> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| PickerItem::new(index, &row.display))
        .collect();

    let request = PickerRequest {
        prompt: prompt.to_string(),
        header: header.to_string(),
        multi,
        preview_visible: config.preview && has_preview,
        preview_width: config.preview_width,
        preview_follow: config.preview_follow,
        expect_ctrl_keys: Vec::new(),
        exit_if_empty: true,
        items: ItemSource::Ready(items),
        preview,
    };

    context.with_session(|session| match session.choose(request)? {
        PickerOutcome::Selected { indices, .. } => Ok(indices),
        PickerOutcome::Cancelled => Ok(Vec::new()),
    })
}

fn build_preview_provider(
    rows: &[Row],
    preview_kind: Option<&str>,
    client: &tmux::TmuxClient,
) -> PreviewProvider {
    let Some(kind) = preview_kind else {
        return PreviewProvider::None;
    };
    let kind = kind.to_string();
    let targets: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let client = client.clone();

    PreviewProvider::Async(Box::new(move |row_idx| {
        let Some(target) = targets.get(row_idx) else {
            return PreviewContent::default();
        };
        let text = match kind.as_str() {
            "pane" | "window" => client
                .stdout(["capture-pane", "-ep", "-t", target.as_str()])
                .unwrap_or_default(),
            "session" => {
                let target_session = format!("{target}:");
                client
                    .stdout(["capture-pane", "-ep", "-t", target_session.as_str()])
                    .unwrap_or_default()
            }
            "buffer" => client
                .stdout(["show-buffer", "-b", target.as_str()])
                .unwrap_or_default(),
            _ => String::new(),
        };
        PreviewContent::plain(text)
    }))
}

fn prompt_text(context: &ManagerContext, prompt: &str, header: &str) -> Result<Option<String>> {
    context.with_session(|session| session.prompt_text(prompt, header))
}

fn confirm_action(context: &ManagerContext, prompt: &str) -> Result<bool> {
    if !context.config.confirm {
        return Ok(true);
    }
    context.with_session(|session| session.confirm(prompt))
}

fn destructive_tmux(
    context: &ManagerContext,
    prompt: &str,
    commands: Vec<Vec<OsString>>,
) -> Result<()> {
    if !confirm_action(context, prompt)? {
        return Ok(());
    }
    context.leave_session();
    context.tmux.run_commands(&commands)
}

pub fn doctor_summary() -> Result<String> {
    let config = ManagerConfig::load()?;
    Ok(format!(
        "key={} order={} popup={}x{} preview={} preview_width={}% confirm={} pane_remote={} copyq={} pstree={} privilege={}",
        config.key,
        config.order.join("|"),
        config.popup_width,
        config.popup_height,
        config.preview,
        config.preview_width,
        config.confirm,
        config.pane_remote.as_str(),
        tmux::have("copyq"),
        tmux::have("pstree"),
        if tmux::have("sudo") {
            "sudo"
        } else if tmux::have("doas") {
            "doas"
        } else {
            "none"
        }
    ))
}

fn command<const N: usize>(args: [&str; N]) -> Vec<OsString> {
    args.into_iter().map(OsString::from).collect()
}

fn client_switch_commands(session: &str) -> Vec<Vec<OsString>> {
    if env::var_os("TMUX").is_some() {
        vec![command(["switch-client", "-t", session])]
    } else {
        Vec::new()
    }
}

fn rows(values: &[&str]) -> Vec<Row> {
    values
        .iter()
        .map(|value| Row::new(*value, *value))
        .collect()
}

impl Row {
    fn new(id: impl Into<String>, display: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display: display.into(),
        }
    }
}

fn parse_bool(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => anyhow::bail!("expected a boolean, got '{value}'"),
    }
}

fn parse_preview_width(value: &str) -> Result<u8> {
    let value = value.trim();
    match value.strip_suffix('%').unwrap_or(value).parse::<u8>() {
        Ok(width @ 1..=99) => Ok(width),
        _ => anyhow::bail!("expected a preview percentage from 1 to 99, got '{value}'"),
    }
}

fn validate_popup_size(value: &str) -> Result<()> {
    let digits = value.strip_suffix('%').unwrap_or(value);
    anyhow::ensure!(
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid manager popup size '{value}'"
    );
    Ok(())
}

fn ensure_program(program: &str, message: &str) -> Result<()> {
    if tmux::have(program) {
        Ok(())
    } else {
        anyhow::bail!(message.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        parse_bool, parse_menu, parse_pane_entry, parse_preview_width, parse_session_entry,
        parse_window_entry, render_pane_context, truncate_display, validate_popup_size,
        PaneRemoteMode,
    };

    #[test]
    fn parses_menu_entries_and_stops_at_sentinel() {
        let entries = parse_menu("alpha\necho 1\n\nbeta\necho 2\nnil--\ngamma\necho 3").unwrap();
        assert_eq!(
            entries,
            vec![
                ("alpha".into(), "echo 1".into()),
                ("beta".into(), "echo 2".into()),
            ]
        );
    }

    #[test]
    fn parses_escaped_newlines_in_menu() {
        let entries = parse_menu("alpha\\necho 1\\nbeta\\necho 2\\n").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1], ("beta".into(), "echo 2".into()));
    }

    #[test]
    fn validates_popup_size_values() {
        assert!(validate_popup_size("86%").is_ok());
        assert!(validate_popup_size("80").is_ok());
        assert!(validate_popup_size("").is_err());
        assert!(validate_popup_size("bad").is_err());
    }

    #[test]
    fn parses_preview_width_values() {
        assert_eq!(parse_preview_width("50%").unwrap(), 50);
        assert_eq!(parse_preview_width("40").unwrap(), 40);
        assert_eq!(parse_preview_width(" 1% ").unwrap(), 1);
        assert_eq!(parse_preview_width("99%").unwrap(), 99);
        assert!(parse_preview_width("0%").is_err());
        assert!(parse_preview_width("100%").is_err());
        assert!(parse_preview_width("wide").is_err());
    }

    #[test]
    fn parses_boolean_values_strictly() {
        assert!(parse_bool("yes").unwrap());
        assert!(!parse_bool("0").unwrap());
        assert!(parse_bool("maybe").is_err());
    }

    #[test]
    fn parses_workspace_entries_with_colons_and_spaces() {
        let session = parse_session_entry("$1\t2\twork:api: 3 windows [attached]").unwrap();
        assert_eq!(session.row.id, "$1");
        assert_eq!(session.attached_clients, 2);

        let window = parse_window_entry("$1\t@2\twork:api:1: editor [active]").unwrap();
        assert_eq!(window.row.id, "$1:@2");
        assert_eq!(window.session_id, "$1");
        assert_eq!(window.window_id, "@2");

        let pane = parse_pane_entry(
            "$1\t@2\t%3\t0,0\tfile://devbox/srv/app\tlocalbox\twork:api:1.0: [editor:vim] zsh",
        )
        .unwrap();
        assert_eq!(pane.row.id, "%3");
        assert_eq!(pane.pane_id, "%3");
        assert!(!pane.floating);
        assert!(!pane.modal);
        assert_eq!(pane.pane_path, "file://devbox/srv/app");
        assert_eq!(pane.host, "localbox");
    }

    #[test]
    fn renders_remote_pane_context_according_to_mode() {
        assert_eq!(
            render_pane_context(
                "file://remote.example/srv/my%20app",
                "localbox",
                PaneRemoteMode::Auto
            ),
            Some("remote.example:/srv/my app".into())
        );
        assert_eq!(
            render_pane_context(
                "file://localbox.lan/srv/app",
                "localbox",
                PaneRemoteMode::Auto
            ),
            None
        );
        assert_eq!(
            render_pane_context(
                "file://localbox/srv/app",
                "localbox",
                PaneRemoteMode::Always
            ),
            Some("localbox:/srv/app".into())
        );
        assert_eq!(
            render_pane_context(
                "file://remote.example/srv/app",
                "localbox",
                PaneRemoteMode::Off
            ),
            None
        );
    }

    #[test]
    fn truncates_long_remote_context_in_the_middle() {
        let truncated = truncate_display(
            "remote-host.internal:/very/deeply/nested/workspace/project/subdir",
            24,
        );
        assert!(truncated.contains("..."));
        assert!(unicode_width::UnicodeWidthStr::width(truncated.as_str()) <= 24);
    }
}
