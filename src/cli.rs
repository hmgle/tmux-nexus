use std::{
    env,
    ffi::OsString,
    fmt,
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{mpsc, Arc, OnceLock},
    thread,
};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::{
    action, capture,
    config::{Config, ConfigOverrides},
    ctl,
    index::{self, SearchIndex},
    manage, motion,
    picker::{
        preview::PreviewProvider, reexec_in_popup_if_needed, terminal::stdin_is_tty, ItemSource,
        PickerItem, PickerOutcome, PickerRequest, PickerSession, PopupGeometry, PreviewContent,
    },
    preview, search, tmux,
    types::{ActionKind, CaseMode, Scope, SearchMode},
};

#[derive(Debug)]
pub struct ExitError {
    pub code: i32,
    pub message: Option<String>,
}

impl ExitError {
    pub fn silent(code: i32) -> Self {
        Self {
            code,
            message: None,
        }
    }

    pub fn with_message(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: Some(message.into()),
        }
    }
}

impl fmt::Display for ExitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(message) = self.message.as_deref() {
            f.write_str(message)
        } else {
            write!(f, "exited with status {}", self.code)
        }
    }
}

impl std::error::Error for ExitError {}

#[derive(Parser)]
#[command(
    name = "tnx",
    version,
    about = "Search, navigate, and manage tmux workspaces"
)]
struct App {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Search(SearchArgs),
    Capture(CaptureArgs),
    Preview(PreviewArgs),
    Action(ActionArgs),
    Motion(motion::MotionArgs),
    Manage(manage::ManageArgs),
    Ctl(ctl::CtlArgs),
    Doctor,
}

#[derive(Clone, Debug, Default, Args)]
struct SearchArgs {
    #[arg(value_name = "QUERY")]
    positional_query: Option<String>,
    #[arg(short = 'q', long = "query")]
    query: Option<String>,
    #[arg(short = 's', long = "scope", value_enum)]
    scope: Option<Scope>,
    #[arg(long = "action", value_enum)]
    action: Option<ActionKind>,
    #[arg(long = "case", value_enum)]
    case_mode: Option<CaseMode>,
    #[arg(long = "no-history", conflicts_with = "history")]
    no_history: bool,
    #[arg(long = "history", conflicts_with = "no_history")]
    history: bool,
    #[arg(long = "history-lines", value_name = "LINES")]
    history_lines: Option<usize>,
    #[arg(long = "no-join")]
    no_join: bool,
    #[arg(long = "no-skip-blank")]
    no_skip_blank: bool,
    #[arg(short = 't', long = "target")]
    target_pane: Option<String>,
    #[arg(long = "print")]
    print: bool,
    #[arg(long = "json")]
    json: bool,
    #[arg(
        short = 'C',
        long = "context",
        value_name = "LINES",
        default_value_t = 0
    )]
    context: usize,
    #[arg(long = "limit", value_name = "COUNT")]
    limit: Option<usize>,
    #[arg(long = "exclude-self")]
    exclude_self: bool,
    #[arg(long = "command", value_name = "COMMANDS")]
    command: Option<String>,
    #[arg(long = "regex", conflicts_with = "literal")]
    regex: bool,
    #[arg(long = "literal")]
    literal: bool,
    #[arg(long = "no-preview")]
    no_preview: bool,
    #[arg(long = "query-option", hide = true)]
    query_option: Option<String>,
    #[arg(long = "require-query", hide = true)]
    require_query: bool,
    #[arg(long = "in-popup", hide = true)]
    in_popup: bool,
    #[arg(long = "origin-pane", hide = true)]
    origin_pane: Option<String>,
}

#[derive(Clone, Debug, Default, Args)]
struct CaptureArgs {
    #[arg(value_name = "OUTPUT")]
    positional_output: Option<PathBuf>,
    #[arg(short = 's', long = "scope", value_enum)]
    scope: Option<Scope>,
    #[arg(long = "no-history", conflicts_with = "history")]
    no_history: bool,
    #[arg(long = "history", conflicts_with = "no_history")]
    history: bool,
    #[arg(long = "history-lines", value_name = "LINES")]
    history_lines: Option<usize>,
    #[arg(long = "no-join")]
    no_join: bool,
    #[arg(long = "no-skip-blank")]
    no_skip_blank: bool,
    #[arg(short = 't', long = "target")]
    target_pane: Option<String>,
    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
struct PreviewArgs {
    #[arg(long = "index")]
    index: Option<PathBuf>,
    #[arg(long = "record-id")]
    record_id: Option<usize>,
    #[arg(long = "query")]
    query: Option<String>,
    #[arg(value_name = "LEGACY_RECORD")]
    legacy_record: Option<String>,
}

#[derive(Clone, Debug, Args)]
struct ActionArgs {
    #[arg(long = "action", value_enum)]
    action: Option<ActionKind>,
    #[arg(long = "index")]
    index: Option<PathBuf>,
    #[arg(long = "record-id")]
    record_id: Option<usize>,
    #[arg(long = "record")]
    legacy_record: Option<String>,
}

impl SearchArgs {
    fn resolved_query(&self) -> Option<String> {
        if let Some(query) = self
            .query
            .as_deref()
            .or(self.positional_query.as_deref())
            .filter(|value| !value.is_empty())
        {
            return Some(query.to_string());
        }

        self.query_option
            .as_deref()
            .and_then(read_query_option)
            .filter(|value| !value.is_empty())
    }

    fn overrides(&self) -> ConfigOverrides {
        ConfigOverrides {
            scope: self.scope,
            include_history: history_override(self.history, self.no_history),
            history_lines: history_lines_override(self.history_lines),
            case_mode: self.case_mode,
            join_wraps: self.no_join.then_some(false),
            skip_blank: self.no_skip_blank.then_some(false),
            preview: self.no_preview.then_some(false),
            default_action: self
                .action
                .or_else(|| self.print.then_some(ActionKind::Print)),
            search_mode: self
                .regex
                .then_some(SearchMode::Regex)
                .or_else(|| self.literal.then_some(SearchMode::Literal)),
        }
    }

    fn popup_forward_args(
        &self,
        resolved_query: Option<&str>,
        origin_pane: Option<&str>,
    ) -> Vec<OsString> {
        let mut out: Vec<OsString> = vec!["search".into()];
        if let Some(q) = resolved_query {
            out.push(format!("--query={q}").into());
        }
        if let Some(origin) = origin_pane {
            out.push("--origin-pane".into());
            out.push(origin.into());
        }
        if let Some(scope) = self.scope {
            out.push("--scope".into());
            out.push(scope.to_string().into());
        }
        if let Some(act) = self.action {
            out.push("--action".into());
            out.push(act.to_string().into());
        }
        if let Some(case_mode) = self.case_mode {
            out.push("--case".into());
            out.push(case_mode.to_string().into());
        }
        if self.no_history {
            out.push("--no-history".into());
        }
        if self.history {
            out.push("--history".into());
        }
        if let Some(lines) = self.history_lines {
            out.push("--history-lines".into());
            out.push(lines.to_string().into());
        }
        if self.no_join {
            out.push("--no-join".into());
        }
        if self.no_skip_blank {
            out.push("--no-skip-blank".into());
        }
        if let Some(target) = self.target_pane.as_deref() {
            out.push("--target".into());
            out.push(target.into());
        }
        if self.print {
            out.push("--print".into());
        }
        if self.regex {
            out.push("--regex".into());
        }
        if self.literal {
            out.push("--literal".into());
        }
        if self.no_preview {
            out.push("--no-preview".into());
        }
        out
    }
}

impl CaptureArgs {
    fn overrides(&self) -> ConfigOverrides {
        ConfigOverrides {
            scope: self.scope,
            include_history: history_override(self.history, self.no_history),
            history_lines: history_lines_override(self.history_lines),
            join_wraps: self.no_join.then_some(false),
            skip_blank: self.no_skip_blank.then_some(false),
            ..ConfigOverrides::default()
        }
    }

    fn output_path(&self) -> Option<&PathBuf> {
        self.output.as_ref().or(self.positional_output.as_ref())
    }
}

pub fn run() -> Result<()> {
    let app = App::parse_from(normalize_args());
    match app.command {
        Command::Search(args) => run_search(args),
        Command::Capture(args) => run_capture(args),
        Command::Preview(args) => run_preview(args),
        Command::Action(args) => run_action(args),
        Command::Motion(args) => run_motion(args),
        Command::Manage(args) => manage::run(args),
        Command::Ctl(args) => ctl::run(args),
        Command::Doctor => run_doctor(),
    }
}

fn normalize_args() -> Vec<OsString> {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if args.len() == 1 {
        args.push("search".into());
        return args;
    }

    let first = args[1].to_string_lossy();
    let known = matches!(
        first.as_ref(),
        "search"
            | "capture"
            | "preview"
            | "action"
            | "motion"
            | "manage"
            | "ctl"
            | "doctor"
            | "help"
    );
    let root_flag = matches!(first.as_ref(), "-h" | "--help" | "-V" | "--version");
    if !known && !root_flag {
        args.insert(1, "search".into());
    }
    args
}

pub fn run_search_in_session(
    session: &mut PickerSession,
    origin_pane: Option<&str>,
    popup_pane: Option<&str>,
) -> Result<()> {
    ensure_tmux()?;
    let config = Config::load(&ConfigOverrides::default())?;
    run_interactive_search(session, &config, None, None, origin_pane, popup_pane)
}

fn run_search(args: SearchArgs) -> Result<()> {
    ensure_tmux()?;
    let config = Config::load(&args.overrides())?;
    let query = args.resolved_query();
    if args.require_query && query.is_none() {
        return Ok(());
    }

    // Headless structured JSON search: never opens a TUI/popup and never posts display-message.
    if args.json {
        return run_search_json(&args, &config, query.as_deref());
    }

    // Non-interactive `--print` with query does not open a TUI or popup.
    if config.default_action == ActionKind::Print && query.is_some() {
        let exclude = args
            .exclude_self
            .then(|| env::var("TMUX_PANE").ok())
            .flatten()
            .filter(|v| !v.is_empty());
        let commands = parse_csv_list(args.command.as_deref());
        let index = capture::build_index_filtered(
            &config,
            args.target_pane.as_deref(),
            exclude.as_deref(),
            (!commands.is_empty()).then_some(commands.as_slice()),
        )?;
        if index.records.is_empty() {
            tmux::display_message("tmux-nexus: no pane content to search");
            return Ok(());
        }
        let mut record_ids = search::filter_record_ids(&index, query.as_deref(), &config)?;
        if record_ids.is_empty() {
            let msg = query
                .as_deref()
                .map(|query| format!("tmux-nexus: no matches for '{query}'"))
                .unwrap_or_else(|| "tmux-nexus: no matches".to_string());
            tmux::display_message(&msg);
            return Ok(());
        }
        if let Some(limit) = args.limit.filter(|&limit| limit > 0) {
            record_ids.truncate(limit);
        }
        for record_id in record_ids {
            action::execute(&index, record_id, ActionKind::Print, &config)?;
        }
        return Ok(());
    }

    // If invoked non-interactively inside tmux (e.g. via `run-shell` or `search-prompt.sh`),
    // re-exec inside a tmux `display-popup -E`.
    if !args.in_popup && !stdin_is_tty() && env::var_os("TMUX").is_some() {
        let client = tmux::TmuxClient::from_env()?;
        if let Some(target) = args.target_pane.as_deref() {
            let panes = client.stdout(["list-panes", "-a", "-F", "#{pane_id}"])?;
            if !panes.lines().any(|id| id == target) {
                tmux::display_message("tmux-nexus: no pane content to search");
                return Ok(());
            }
        }
        let origin = args
            .origin_pane
            .clone()
            .or_else(|| env::var("TMUX_PANE").ok().filter(|v| !v.is_empty()))
            .or_else(|| client.try_stdout(["display-message", "-p", "#{pane_id}"]));
        let geom = PopupGeometry::centered(&config.popup_width, &config.popup_height)
            .with_title(" tmux-nexus search ");
        let forward = args.popup_forward_args(query.as_deref(), origin.as_deref());
        if reexec_in_popup_if_needed(args.in_popup, &geom, &forward, &client)? {
            return Ok(());
        }
    }

    let (origin_pane, popup_pane) = if args.in_popup {
        let explicit_origin = args.origin_pane.clone().filter(|v| !v.is_empty());
        let env_pane = env::var("TMUX_PANE").ok().filter(|id| !id.is_empty());
        if let Some(id) = env_pane {
            let meta = tmux::stdout([
                "display-message",
                "-p",
                "-t",
                id.as_str(),
                "#{@tnx_origin_pane}\t#{pane_floating_flag},#{pane_modal_flag}",
            ])
            .ok();
            let (opt_origin, flags) = meta
                .as_deref()
                .map(|raw| raw.trim_end_matches(['\r', '\n']))
                .and_then(|line| line.split_once('\t'))
                .map(|(orig, flags)| {
                    (
                        (!orig.is_empty()).then(|| orig.to_string()),
                        Some(flags.to_string()),
                    )
                })
                .unwrap_or_else(|| (tmux::show_option("@tnx_origin_pane"), None));
            let origin = explicit_origin.or(opt_origin);
            let popup = flags.and_then(|raw| {
                let (floating, modal) = tmux::parse_pane_flags(&raw);
                tmux::is_floating_popup_pane(&id, origin.as_deref(), floating, modal).then_some(id)
            });
            (origin, popup)
        } else {
            (
                explicit_origin.or_else(|| tmux::show_option("@tnx_origin_pane")),
                None,
            )
        }
    } else {
        (args.origin_pane.clone().filter(|v| !v.is_empty()), None)
    };

    let mut session = PickerSession::enter()?;
    let res = run_interactive_search(
        &mut session,
        &config,
        query.as_deref(),
        args.target_pane
            .as_deref()
            .or(if config.scope == Scope::Pane {
                origin_pane.as_deref()
            } else {
                None
            }),
        origin_pane.as_deref(),
        popup_pane.as_deref(),
    );
    session.leave();
    res
}

fn run_interactive_search(
    session: &mut PickerSession,
    config: &Config,
    query: Option<&str>,
    target_pane: Option<&str>,
    origin_pane: Option<&str>,
    popup_pane: Option<&str>,
) -> Result<()> {
    let index_cell: Arc<OnceLock<SearchIndex>> = Arc::new(OnceLock::new());
    let empty_reason: Arc<OnceLock<String>> = Arc::new(OnceLock::new());

    let worker_index = Arc::clone(&index_cell);
    let worker_reason = Arc::clone(&empty_reason);
    let worker_config = config.clone();
    let worker_query = query.map(ToOwned::to_owned);
    let worker_target = target_pane.map(ToOwned::to_owned);
    let worker_exclude = popup_pane.map(ToOwned::to_owned);

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = (|| -> Result<Vec<PickerItem>> {
            let index = capture::build_index_excluding(
                &worker_config,
                worker_target.as_deref(),
                worker_exclude.as_deref(),
            )?;
            if index.records.is_empty() {
                let _ = worker_reason.set("tmux-nexus: no pane content to search".to_string());
                return Ok(Vec::new());
            }
            let record_ids =
                search::filter_record_ids(&index, worker_query.as_deref(), &worker_config)?;
            if record_ids.is_empty() {
                let msg = worker_query
                    .as_deref()
                    .map(|q| format!("tmux-nexus: no matches for '{q}'"))
                    .unwrap_or_else(|| "tmux-nexus: no matches".to_string());
                let _ = worker_reason.set(msg);
                return Ok(Vec::new());
            }
            let items: Vec<PickerItem> = record_ids
                .into_iter()
                .filter_map(|record_id| build_search_item(&index, record_id))
                .collect();
            let _ = worker_index.set(index);
            Ok(items)
        })();
        let _ = tx.send(result);
    });

    let preview_index = Arc::clone(&index_cell);
    let preview_provider = if config.preview {
        PreviewProvider::Sync(Box::new(move |record_id| {
            let Some(index) = preview_index.get() else {
                return PreviewContent::default();
            };
            let Some(record) = index.record(record_id) else {
                return PreviewContent::plain("(record not found)");
            };
            let Some(pane) = index.pane_for(record) else {
                return PreviewContent::plain("(pane not found)");
            };
            preview::format_pane_preview_content(pane, record.line_index)
        }))
    } else {
        PreviewProvider::None
    };

    let header = format!(
        "TAB multi | Enter={} | Ctrl-Y copy | Ctrl-S send | Ctrl-P print | ESC cancel | scope={}",
        config.default_action.to_string().to_ascii_uppercase(),
        config.scope
    );

    let outcome = session.choose(PickerRequest {
        prompt: "history> ".to_string(),
        header,
        multi: true,
        preview_visible: config.preview,
        preview_width: config.preview_width,
        preview_follow: false,
        expect_ctrl_keys: vec!['y', 's', 'p'],
        exit_if_empty: true,
        items: ItemSource::Async(rx),
        preview: preview_provider,
    })?;

    if let Some(msg) = empty_reason.get() {
        session.leave();
        tmux::display_message(msg);
        return Ok(());
    }

    let PickerOutcome::Selected { ctrl_key, indices } = outcome else {
        return Ok(());
    };

    let Some(index) = index_cell.get() else {
        return Ok(());
    };

    let selected_action = match ctrl_key {
        Some('y') => ActionKind::Copy,
        Some('s') => ActionKind::Send,
        Some('p') => ActionKind::Print,
        _ => config.default_action,
    };

    session.leave();
    action::execute_batch_in_popup(
        index,
        &indices,
        selected_action,
        config,
        origin_pane,
        popup_pane,
    )
}

#[derive(Serialize)]
struct SearchJsonOutput<'a> {
    query: Option<&'a str>,
    scope: &'static str,
    total_matches: usize,
    truncated: bool,
    matches: Vec<SearchJsonMatch<'a>>,
}

#[derive(Serialize)]
struct SearchJsonMatch<'a> {
    pane_id: &'a str,
    location: &'a str,
    command: &'a str,
    window_name: &'a str,
    line_no: usize,
    text: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    before: Vec<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    after: Vec<&'a str>,
}

fn parse_csv_list(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn run_search_json(args: &SearchArgs, config: &Config, query: Option<&str>) -> Result<()> {
    let exclude = args
        .exclude_self
        .then(|| env::var("TMUX_PANE").ok())
        .flatten()
        .filter(|v| !v.is_empty());
    let commands = parse_csv_list(args.command.as_deref());
    let index = capture::build_index_filtered(
        config,
        args.target_pane.as_deref(),
        exclude.as_deref(),
        (!commands.is_empty()).then_some(commands.as_slice()),
    )?;
    let record_ids = search::filter_record_ids(&index, query, config)?;
    let total_matches = record_ids.len();
    let effective_limit = match args.limit {
        Some(0) => None,
        Some(limit) => Some(limit),
        None => Some(100),
    };
    let truncated = effective_limit.is_some_and(|limit| total_matches > limit);
    let selected = match effective_limit {
        Some(limit) => &record_ids[..record_ids.len().min(limit)],
        None => &record_ids[..],
    };

    let mut matches = Vec::with_capacity(selected.len());
    for &record_id in selected {
        let Some(record) = index.record(record_id) else {
            continue;
        };
        let Some(pane) = index.pane_for(record) else {
            continue;
        };
        let Some(text) = index.text_for(record) else {
            continue;
        };
        let before = if args.context > 0 {
            let start = record.line_index.saturating_sub(args.context);
            pane.lines[start..record.line_index]
                .iter()
                .map(String::as_str)
                .collect()
        } else {
            Vec::new()
        };
        let after = if args.context > 0 {
            let start = (record.line_index + 1).min(pane.lines.len());
            let end = (record.line_index + 1 + args.context).min(pane.lines.len());
            pane.lines[start..end].iter().map(String::as_str).collect()
        } else {
            Vec::new()
        };
        matches.push(SearchJsonMatch {
            pane_id: &pane.pane_id,
            location: pane.location(),
            command: &pane.command,
            window_name: &pane.window_name,
            line_no: pane.history_start_line + record.raw_line_no(),
            text,
            before,
            after,
        });
    }

    let output = SearchJsonOutput {
        query,
        scope: config.scope.as_str(),
        total_matches,
        truncated,
        matches,
    };
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    serde_json::to_writer(&mut writer, &output)?;
    writeln!(writer)?;
    writer.flush()?;
    Ok(())
}

fn build_search_item(index: &SearchIndex, record_id: usize) -> Option<PickerItem> {
    let record = index.record(record_id)?;
    let pane = index.pane_for(record)?;
    let text = index.text_for(record)?;
    let display = format!(
        "{} {} {} {} {}",
        pane.location(),
        pane.command,
        pane.window_name,
        record.raw_line_no(),
        text
    );
    Some(PickerItem::new(record_id, display))
}

fn run_capture(args: CaptureArgs) -> Result<()> {
    ensure_tmux()?;
    let config = Config::load(&args.overrides())?;
    if let Some(path) = args.output_path() {
        let file =
            File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
        let mut writer = BufWriter::new(file);
        capture::write_legacy_tsv(&config, args.target_pane.as_deref(), &mut writer)?;
        writer
            .flush()
            .with_context(|| format!("failed to write {}", path.display()))?;
    } else {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        capture::write_legacy_tsv(&config, args.target_pane.as_deref(), &mut writer)?;
        writer.flush()?;
    }
    Ok(())
}

fn run_preview(args: PreviewArgs) -> Result<()> {
    if let (Some(index_path), Some(record_id)) = (args.index.as_ref(), args.record_id) {
        let index = index::SearchIndex::load(index_path)?;
        return preview::print_index_preview(&index, record_id, args.query.as_deref());
    }

    if let Some(raw) = args.legacy_record.as_deref() {
        let record = index::LegacyRecord::parse(raw).context("malformed legacy record")?;
        return preview::print_legacy_preview(&record);
    }

    anyhow::bail!("preview requires --index + --record-id or a legacy record");
}

fn run_action(args: ActionArgs) -> Result<()> {
    let config = Config::load(&ConfigOverrides::default())?;
    let action = args.action.unwrap_or(config.default_action);

    if let (Some(index_path), Some(record_id)) = (args.index.as_ref(), args.record_id) {
        let index = index::SearchIndex::load(index_path)?;
        return action::execute(&index, record_id, action, &config);
    }

    if let Some(raw) = args.legacy_record.as_deref() {
        let record = index::LegacyRecord::parse(raw).context("malformed legacy record")?;
        return action::execute_legacy(&record, action, &config);
    }

    anyhow::bail!("action requires --index + --record-id or --record");
}

fn run_motion(args: motion::MotionArgs) -> Result<()> {
    let target_client = args.target_client.clone();
    let overlay = args.overlay;
    let supervised = args.ready_title.is_some();
    let result = (|| {
        ensure_tmux()?;
        let config = Config::load(&ConfigOverrides::default())?;
        motion::run(args, &config)
    })();
    if overlay && supervised {
        if let (Err(error), Ok(pane)) = (&result, std::env::var("TMUX_PANE")) {
            tmux::run_ignore([
                "set-option",
                "-p",
                "-t",
                &pane,
                "@tnx_motion_error",
                &format!("{error:#}"),
            ]);
        }
    } else if !overlay {
        if let Err(error) = &result {
            let message = format!("tmux-nexus motion: {error:#}");
            if let Some(client) = target_client.as_deref() {
                tmux::run_ignore(["display-message", "-c", client, &message]);
            } else {
                tmux::display_message(&message);
            }
        }
    }
    result
}

fn run_doctor() -> Result<()> {
    println!("tnx {}", env!("CARGO_PKG_VERSION"));
    println!("tmux: {}", describe_program("tmux", &["-V"], true));
    println!("picker: native (nucleo-matcher, zero fzf dependency)");
    println!("rg: {}", describe_program("rg", &["--version"], false));
    println!("clipboard: {}", clipboard_status());
    let config = Config::load(&ConfigOverrides::default())?;
    println!(
        "config: key={} scope={} action={} popup={}x{} preview={} preview_width={}% prompt_query={} history={} history_lines={} join_wraps={}",
        config.launch_key,
        config.scope,
        config.default_action,
        config.popup_width,
        config.popup_height,
        config.preview,
        config.preview_width,
        config.prompt_query,
        config.include_history,
        config
            .history_lines
            .map(|lines| lines.to_string())
            .unwrap_or_else(|| "all".to_string()),
        config.join_wraps
    );
    println!(
        "motion: key={} key2={} hints={} case={} smartsign={} copy_mode_no_prefix={}",
        config.motion_key,
        if config.motion2_key.is_empty() {
            "(disabled)"
        } else {
            config.motion2_key.as_str()
        },
        config.motion_hints,
        config.motion_case_mode,
        config.motion_smartsign,
        config.motion_copy_mode_no_prefix
    );
    println!("manager: {}", manage::doctor_summary()?);
    Ok(())
}

fn history_override(history: bool, no_history: bool) -> Option<bool> {
    if history {
        Some(true)
    } else if no_history {
        Some(false)
    } else {
        None
    }
}

fn history_lines_override(history_lines: Option<usize>) -> Option<Option<usize>> {
    history_lines.map(|lines| (lines > 0).then_some(lines))
}

fn read_query_option(option: &str) -> Option<String> {
    let value = tmux::show_option(option);
    tmux::run_ignore(["set-option", "-gu", option]);
    value
}

fn ensure_tmux() -> Result<()> {
    if tmux::have("tmux") {
        Ok(())
    } else {
        anyhow::bail!("tmux is not installed or not in PATH")
    }
}

fn describe_program(program: &str, version_args: &[&str], required: bool) -> String {
    if !tmux::have(program) {
        return if required {
            "missing (required)"
        } else {
            "missing"
        }
        .to_string();
    }
    tmux::command_version(program, version_args)
        .and_then(|value| value.lines().next().map(ToOwned::to_owned))
        .unwrap_or_else(|| "installed".to_string())
}

fn clipboard_status() -> String {
    for program in ["pbcopy", "wl-copy", "xclip", "xsel", "clip.exe"] {
        if tmux::have(program) {
            return program.to_string();
        }
    }
    "tmux buffer only".to_string()
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{App, Command};

    #[test]
    fn motion_query_equals_form_accepts_hyphen_and_symbol_values() {
        for value in ["~", "-", "--", "-h", "-q", ";", " "] {
            let arg = format!("--query={value}");
            let app = App::try_parse_from(["tnx", "motion", "s2", &arg])
                .unwrap_or_else(|err| panic!("failed to parse motion {arg:?}: {err}"));
            let Command::Motion(args) = app.command else {
                panic!("expected motion subcommand");
            };
            assert_eq!(args.query.as_deref(), Some(value));
        }
    }

    #[test]
    fn query_without_value_does_not_swallow_following_flags() {
        assert!(App::try_parse_from(["tnx", "search", "--query", "--help"]).is_err());
        assert!(App::try_parse_from(["tnx", "motion", "s", "--query", "--help"]).is_err());
    }

    #[test]
    fn search_query_equals_form_accepts_hyphen_values() {
        let app = App::try_parse_from(["tnx", "search", "--query=--foo"])
            .expect("search --query=<value> should accept leading hyphen");
        let Command::Search(args) = app.command else {
            panic!("expected search subcommand");
        };
        assert_eq!(args.query.as_deref(), Some("--foo"));
    }
}
