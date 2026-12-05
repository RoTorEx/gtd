use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use clap::{Parser, Subcommand};
use colored::Colorize;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{ExecutableCommand, cursor};
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear as ClearWidget, List, ListItem, Paragraph, Wrap};
use ratatui::{Terminal, backend::CrosstermBackend};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{self, stdout};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod usage;
use serde_json::json;
mod theme;
mod update;

use theme::Theme;

const TODOIST_API: &str = "https://api.todoist.com/api/v1";
const DESC_PREVIEW_LEN: usize = 30;
const TOAST_DURATION: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(name = "gtd", version, about = "Review Todoist tasks and their age")]
#[command(
    disable_help_flag = true,
    arg(clap::Arg::new("help").long("help").global(true).action(clap::ArgAction::Help).help("Print help"))
)]
struct Args {
    /// Show diagnostic context on stderr.
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
    /// Show only tasks from this project
    #[arg(short, long)]
    project: Option<String>,

    /// Print the plain grouped list and exit instead of opening the interactive TUI
    #[arg(long)]
    plain: bool,

    /// Show tasks due today or overdue in the local timezone
    #[arg(long)]
    today: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Default)]
struct TaskFilter {
    project: Option<String>,
    today: bool,
}

impl TaskFilter {
    fn matches(&self, task: &Task, project_name: &str, today: NaiveDate) -> bool {
        self.project
            .as_ref()
            .is_none_or(|project| project_name.eq_ignore_ascii_case(project))
            && (!self.today
                || task
                    .due
                    .as_ref()
                    .and_then(|due| due.local_date(&Local))
                    .is_some_and(|date| date <= today))
    }
}

#[derive(Subcommand)]
enum Command {
    /// Install the latest Apple Silicon macOS release
    Update,

    /// Set the active interface theme
    Theme {
        /// Preset theme name
        name: String,
    },

    /// List preset interface themes
    Themes,
}

#[derive(Deserialize, Debug)]
struct PaginatedResponse<T> {
    results: Vec<T>,
    next_cursor: Option<String>,
}

#[derive(Deserialize, Debug)]
struct Project {
    id: String,
    name: String,
}

#[derive(Deserialize, Debug)]
struct Section {
    id: String,
    name: String,
    #[serde(default)]
    order: i64,
}

#[derive(Deserialize, Debug, Clone)]
struct Task {
    id: String,
    content: String,
    #[serde(default)]
    description: String,
    #[serde(alias = "created_at", default)]
    added_at: String,
    project_id: String,
    section_id: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    priority: u8,
    #[serde(default)]
    due: Option<Due>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    comment_count: u64,
    #[serde(default)]
    order: i64,
}

#[derive(Deserialize, Debug, Clone)]
struct Due {
    date: Option<String>,
    datetime: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    string: String,
    #[serde(default)]
    is_recurring: bool,
}

impl Due {
    fn label(&self, now: DateTime<Local>) -> Option<(String, i64)> {
        let date = self.local_date(&Local)?;
        let days = now.date_naive().signed_duration_since(date).num_days();
        let mut label = match days {
            0 => "Today".to_string(),
            1 => "Yesterday".to_string(),
            _ => date.format("%Y-%m-%d").to_string(),
        };
        let raw = self.datetime.as_deref().or(self.date.as_deref())?;
        let time = DateTime::parse_from_rfc3339(raw)
            .map(|dt| dt.with_timezone(&Local).format("%H:%M").to_string())
            .ok()
            .or_else(|| {
                NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .map(|dt| dt.format("%H:%M").to_string())
            });
        if let Some(time) = time {
            label.push_str(&format!(" {time}"));
        }
        if days > 0 {
            label.push_str(" (overdue)");
        }
        if self.is_recurring {
            label.push_str(" ↻");
        }
        Some((label, days))
    }

    fn local_date<Tz: TimeZone>(&self, timezone: &Tz) -> Option<NaiveDate> {
        let raw = self.datetime.as_deref().or(self.date.as_deref())?;
        if let Ok(datetime) = DateTime::parse_from_rfc3339(raw) {
            return Some(datetime.with_timezone(timezone).date_naive());
        }
        // Floating due times belong to the local calendar, just like date-only tasks.
        NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
            .map(|datetime| datetime.date())
            .or_else(|_| NaiveDate::parse_from_str(raw, "%Y-%m-%d"))
            .ok()
    }
}

fn task_timing(task: &Task, today_mode: bool, now: DateTime<Utc>) -> (String, i64) {
    if today_mode {
        return task
            .due
            .as_ref()
            .and_then(|due| due.label(now.with_timezone(&Local)))
            .unwrap_or_else(|| ("?".to_string(), 0));
    }
    parse_datetime(&task.added_at)
        .map(|added| {
            let age = now.signed_duration_since(added);
            (format_age(age), age.num_days())
        })
        .unwrap_or_else(|_| ("?".to_string(), 0))
}

#[derive(Clone, Debug)]
struct TaskItem {
    task: Task,
    project_name: String,
    section_name: String,
    section_order: i64,
}

#[derive(Clone, Debug)]
enum ListEntry {
    Spacer,
    ProjectHeader(String),
    SectionHeader(String),
    Task(Box<TaskItem>),
}

#[derive(Clone, Debug)]
enum ConfirmAction {
    Complete(String),
    Delete(String),
    Reopen(String),
    Refresh,
}

#[derive(Clone, Debug)]
struct ConfirmState {
    action: ConfirmAction,
    message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToastKind {
    Info,
    Error,
}

#[derive(Clone, Debug)]
struct Toast {
    message: String,
    kind: ToastKind,
    expires_at: Instant,
}

#[derive(Clone, Debug)]
struct JumpTarget {
    label: String,
    task_index: usize,
    project: bool,
}

#[derive(Default)]
struct JumpMenu {
    query: String,
    selected: usize,
}

struct PendingRequest {
    operation: usage::Operation,
    action: ConfirmAction,
    handle: tokio::task::JoinHandle<Result<Option<Vec<Task>>>>,
    started_at: Instant,
}

impl PendingRequest {
    fn label(&self) -> &'static str {
        match self.action {
            ConfirmAction::Complete(_) => "Completing task",
            ConfirmAction::Reopen(_) => "Undoing completion",
            ConfirmAction::Delete(_) => "Deleting task",
            ConfirmAction::Refresh => "Refreshing tasks",
        }
    }
}

struct App {
    client: reqwest::Client,
    token: String,
    api_url: String,
    pending: Option<PendingRequest>,
    filter: TaskFilter,
    project_names: HashMap<String, String>,
    section_names: HashMap<String, (String, i64)>,
    entries: Vec<ListEntry>,
    selectable: Vec<usize>,
    selected: usize,
    list_offset: usize,
    max_age: usize,
    completed: Vec<Task>,
    confirmation: Option<ConfirmState>,
    jump_menu: Option<JumpMenu>,
    toast: Option<Toast>,
    theme: Theme,
}

impl App {
    fn new(
        client: reqwest::Client,
        token: String,
        filter: TaskFilter,
        projects: Vec<Project>,
        sections: Vec<Section>,
        tasks: Vec<Task>,
        theme: Theme,
    ) -> Self {
        let project_names: HashMap<String, String> =
            projects.into_iter().map(|p| (p.id, p.name)).collect();

        let section_names: HashMap<String, (String, i64)> = sections
            .into_iter()
            .map(|s| (s.id, (s.name, s.order)))
            .collect();

        let mut app = Self {
            client,
            token,
            api_url: TODOIST_API.into(),
            pending: None,
            filter,
            project_names,
            section_names,
            entries: Vec::new(),
            selectable: Vec::new(),
            selected: 0,
            list_offset: 0,
            max_age: 0,
            completed: Vec::new(),
            confirmation: None,
            jump_menu: None,
            toast: None,
            theme,
        };
        app.set_tasks(tasks);
        app
    }

    fn set_tasks(&mut self, mut tasks: Vec<Task>) {
        let selected_id = self.selected_task().map(|item| item.task.id.clone());
        // Retain the completed occurrence, even when a recurring task advances.
        tasks.retain(|task| !self.is_completed(&task.id));
        tasks.extend(self.completed.iter().cloned());
        let now = Utc::now();
        let today = Local::now().date_naive();
        let mut items: Vec<TaskItem> = tasks
            .into_iter()
            .filter_map(|task| {
                let project_name = self
                    .project_names
                    .get(&task.project_id)
                    .cloned()
                    .unwrap_or_else(|| "Unknown".to_string());

                if !self.is_completed(&task.id) && !self.filter.matches(&task, &project_name, today)
                {
                    return None;
                }

                let (section_name, section_order) = task
                    .section_id
                    .as_ref()
                    .and_then(|id| self.section_names.get(id).cloned())
                    .unwrap_or_else(|| ("No section".to_string(), 0));

                Some(TaskItem {
                    task,
                    project_name,
                    section_name,
                    section_order,
                })
            })
            .collect();

        items.sort_by(|a, b| {
            a.project_name
                .cmp(&b.project_name)
                .then(a.section_order.cmp(&b.section_order))
                .then(a.section_name.cmp(&b.section_name))
                .then(a.task.order.cmp(&b.task.order))
                .then(a.task.added_at.cmp(&b.task.added_at))
        });

        self.max_age = items
            .iter()
            .map(|item| {
                task_timing(&item.task, self.filter.today, now)
                    .0
                    .chars()
                    .count()
            })
            .max()
            .unwrap_or(0);

        // Build grouped entries with headers.
        let mut entries: Vec<ListEntry> = Vec::new();
        let mut selectable: Vec<usize> = Vec::new();
        let mut current_project: Option<String> = None;
        let mut current_section: Option<String> = None;

        for item in items {
            if current_project.as_ref() != Some(&item.project_name) {
                if matches!(entries.last(), Some(ListEntry::Task(_))) {
                    entries.push(ListEntry::Spacer);
                }
                current_project = Some(item.project_name.clone());
                current_section = None;
                entries.push(ListEntry::ProjectHeader(item.project_name.clone()));
            }

            if current_section.as_ref() != Some(&item.section_name) {
                current_section = Some(item.section_name.clone());
                if item.section_name != "No section" {
                    if matches!(entries.last(), Some(ListEntry::Task(_))) {
                        entries.push(ListEntry::Spacer);
                    }
                    entries.push(ListEntry::SectionHeader(item.section_name.clone()));
                }
            }

            selectable.push(entries.len());
            entries.push(ListEntry::Task(Box::new(item)));
        }

        self.entries = entries;
        self.selectable = selectable;
        if let Some(id) = selected_id
            && let Some(index) = self.selectable.iter().position(|&index| {
                matches!(&self.entries[index], ListEntry::Task(item) if item.task.id == id)
            })
        {
            self.selected = index;
        }
        if self.selected >= self.selectable.len() && !self.selectable.is_empty() {
            self.selected = self.selectable.len() - 1;
        }
    }

    fn is_completed(&self, id: &str) -> bool {
        self.completed.iter().any(|task| task.id == id)
    }

    fn remember_completion(&mut self, id: &str) {
        if !self.is_completed(id)
            && let Some(task) = self.entries.iter().find_map(|entry| match entry {
                ListEntry::Task(item) if item.task.id == id => Some(item.task.clone()),
                _ => None,
            })
        {
            self.completed.push(task);
        }
    }

    fn forget_completion(&mut self, id: &str) {
        self.completed.retain(|task| task.id != id);
    }

    fn selected_task(&self) -> Option<&TaskItem> {
        self.selectable
            .get(self.selected)
            .and_then(|&idx| self.entries.get(idx))
            .and_then(|entry| match entry {
                ListEntry::Task(item) => Some(item.as_ref()),
                _ => None,
            })
    }

    fn move_selection(&mut self, delta: isize) {
        if self.selectable.is_empty() {
            return;
        }
        self.selected = bounded_selection(self.selected, self.selectable.len(), delta);
    }

    fn jump_targets(&self) -> Vec<JumpTarget> {
        let mut targets = Vec::new();
        let mut previous: Option<&TaskItem> = None;
        for (task_index, &entry_index) in self.selectable.iter().enumerate() {
            let ListEntry::Task(item) = &self.entries[entry_index] else {
                continue;
            };
            let new_project = previous.is_none_or(|p| p.project_name != item.project_name);
            if new_project {
                targets.push(JumpTarget {
                    label: item.project_name.clone(),
                    task_index,
                    project: true,
                });
            }
            if new_project || previous.is_none_or(|p| p.section_name != item.section_name) {
                targets.push(JumpTarget {
                    label: format!("{} / {}", item.project_name, item.section_name),
                    task_index,
                    project: false,
                });
            }
            previous = Some(item);
        }
        targets
    }

    fn jump_group(&mut self, project: bool, forward: bool) {
        let starts: Vec<usize> = self
            .jump_targets()
            .into_iter()
            .filter(|target| target.project == project)
            .map(|target| target.task_index)
            .collect();
        let current = starts
            .partition_point(|&start| start <= self.selected)
            .saturating_sub(1);
        let next = bounded_selection(current, starts.len(), if forward { 1 } else { -1 });
        if next != current
            && let Some(&start) = starts.get(next)
        {
            self.selected = start;
        }
    }

    fn open_jump_menu(&mut self) {
        let selected = self
            .jump_targets()
            .iter()
            .rposition(|target| target.task_index <= self.selected)
            .unwrap_or(0);
        self.jump_menu = Some(JumpMenu {
            query: String::new(),
            selected,
        });
    }

    fn filtered_jump_targets(&self, query: &str) -> Vec<JumpTarget> {
        let query = query.to_lowercase();
        self.jump_targets()
            .into_iter()
            .filter(|target| target.label.to_lowercase().contains(&query))
            .collect()
    }

    fn show_info(&mut self, message: impl Into<String>) {
        self.show_toast(message, ToastKind::Info);
    }

    fn show_error(&mut self, message: impl Into<String>) {
        self.show_toast(message, ToastKind::Error);
    }

    fn show_toast(&mut self, message: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            message: message.into(),
            kind,
            expires_at: Instant::now() + TOAST_DURATION,
        });
    }

    fn clear_expired_toast(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|toast| Instant::now() >= toast.expires_at)
        {
            self.toast = None;
        }
    }
}

fn bounded_selection(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        current.saturating_add(delta.unsigned_abs()).min(len - 1)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if let Some(path) = theme::config_path() {
        usage::init("gtd", path.with_file_name("logs").join("events.jsonl"));
    }
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) => {
            usage::event(
                "cli_parse",
                if error.use_stderr() { "error" } else { "no_op" },
                json!({}),
            );
            error.exit()
        }
    };
    let operation = usage::Operation::start("command");
    let result = run(args).await;
    operation.finish(if result.is_ok() { "success" } else { "error" }, json!({}));
    result
}
async fn run(args: Args) -> Result<()> {
    if args.verbose
        && let Some(path) = theme::config_path()
    {
        eprintln!("GTD configuration: {}", path.display());
    }
    usage::event(
        "command_selected",
        "started",
        json!({"mode":match &args.command {Some(Command::Update)=>"update",Some(Command::Theme {..})=>"theme",Some(Command::Themes)=>"themes",None if args.plain=>"plain",None=>"tui"},"today":args.today,"project_filter":args.project.is_some()}),
    );

    match &args.command {
        Some(Command::Update) => return update::run().await,
        Some(Command::Theme { name }) => {
            let path = theme::set_active(name)?;
            println!("Theme set to {name} in {}", path.display());
            return Ok(());
        }
        Some(Command::Themes) => {
            theme::print_available()?;
            return Ok(());
        }
        None => {}
    }

    let active_theme = if args.plain {
        None
    } else {
        Some(theme::load()?)
    };

    let token = std::env::var("TODOIST_API_TOKEN")
        .context("TODOIST_API_TOKEN environment variable must be set")?;

    let client = reqwest::Client::new();

    let (projects, sections, tasks) = tokio::try_join!(
        fetch_projects(&client, &token),
        fetch_sections(&client, &token),
        fetch_tasks(&client, &token),
    )?;

    let filter = TaskFilter {
        project: args.project,
        today: args.today,
    };
    usage::event(
        "review_loaded",
        "success",
        json!({"fetched_tasks":tasks.len(),"projects":projects.len(),"sections":sections.len()}),
    );
    if args.plain {
        print_plain_list(&projects, &sections, &tasks, &filter)
    } else {
        run_interactive(
            client,
            token,
            projects,
            sections,
            tasks,
            filter,
            active_theme.expect("interactive mode always loads a theme"),
        )
        .await
    }
}

async fn run_interactive(
    client: reqwest::Client,
    token: String,
    projects: Vec<Project>,
    sections: Vec<Section>,
    tasks: Vec<Task>,
    filter: TaskFilter,
    theme: Theme,
) -> Result<()> {
    let mut app = App::new(
        client.clone(),
        token.clone(),
        filter,
        projects,
        sections,
        tasks,
        theme,
    );

    usage::event(
        "review_ready",
        "success",
        json!({"visible_tasks":app.selectable.len()}),
    );
    enable_raw_mode()?;
    let guard = AltScreenGuard;
    let mut stdout = stdout();
    stdout.execute(EnterAlternateScreen)?;
    stdout.execute(cursor::Hide)?;

    let result = tokio::task::block_in_place(|| run_tui(&mut app));

    drop(guard);
    result
}

struct AltScreenGuard;

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let mut stdout = stdout();
        let _ = stdout.execute(cursor::Show);
        let _ = stdout.execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

fn key_matches(key: &KeyEvent, latin: char) -> bool {
    if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
        return false;
    }

    let c = match key.code {
        KeyCode::Char(c) => c.to_lowercase().next().unwrap_or(c),
        _ => return false,
    };

    if c == latin {
        return true;
    }

    // Common Cyrillic equivalents for the same physical keys.
    let cyrillic = match latin {
        'q' => 'й',
        'c' => 'с',
        'd' => 'д',
        'r' => 'р',
        'o' => 'щ',
        'k' => 'л',
        'j' => 'о',
        'y' => 'н',
        'n' => 'т',
        'g' => 'п',
        'u' => 'г',
        _ => return false,
    };

    c == cyrillic
}

fn is_quit_key(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc)
        || key_matches(key, 'q')
        || (key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')))
}

fn run_tui(app: &mut App) -> Result<()> {
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let rt = tokio::runtime::Runtime::new()?;

    loop {
        finish_pending_request(app, &rt);
        app.clear_expired_toast();
        terminal.draw(|f| draw_ui(f, app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }

            // Text input owns ordinary letters (including q/c/d), and Esc closes
            // the menu. Ctrl+C remains an unconditional exit.
            if app.jump_menu.is_some()
                && !(key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.code == KeyCode::Char('c'))
            {
                handle_jump_key(app, &key);
                continue;
            }

            if is_quit_key(&key) {
                if let Some(confirm) = app.confirmation.take() {
                    usage::event(
                        action_name(&confirm.action),
                        "canceled",
                        json!({"stage":"confirmation"}),
                    );
                }
                if let Some(pending) = app.pending.take() {
                    pending
                        .operation
                        .finish("unknown", json!({"reason":"exit_while_pending"}));
                }
                break;
            }

            if app.pending.is_some() {
                continue;
            }

            if app.confirmation.is_some() {
                handle_confirmation_key(app, &key, &rt)?;
                continue;
            }

            if handle_navigation_key(app, &key) {
                continue;
            }

            match key.code {
                _ if key_matches(&key, 'g') => app.open_jump_menu(),
                _ if key_matches(&key, 'c') => {
                    if let Some(item) = app.selected_task() {
                        app.confirmation = Some(ConfirmState {
                            action: if app.is_completed(&item.task.id) {
                                ConfirmAction::Reopen(item.task.id.clone())
                            } else {
                                ConfirmAction::Complete(item.task.id.clone())
                            },
                            message: format!(
                                "{} task \"{}\"? [y/N]",
                                if app.is_completed(&item.task.id) {
                                    "Reopen"
                                } else {
                                    "Complete"
                                },
                                truncate_text(&item.task.content, 40)
                            ),
                        });
                    }
                }
                _ if key_matches(&key, 'u') => {
                    if let Some(task) = app.completed.last().cloned() {
                        start_request(app, &rt, ConfirmAction::Reopen(task.id));
                    } else {
                        app.show_info("No completion to undo in this session");
                    }
                }
                _ if key_matches(&key, 'd') => {
                    if let Some(item) = app.selected_task() {
                        app.confirmation = Some(ConfirmState {
                            action: ConfirmAction::Delete(item.task.id.clone()),
                            message: format!(
                                "Delete task \"{}\"? [y/N]",
                                truncate_text(&item.task.content, 40)
                            ),
                        });
                    }
                }
                _ if key_matches(&key, 'r') => {
                    app.toast = None;
                    start_request(app, &rt, ConfirmAction::Refresh);
                }
                _ if key_matches(&key, 'o') => {
                    if let Some(url) = app.selected_task().map(|item| task_browser_url(&item.task))
                    {
                        match open::that(&url) {
                            Ok(()) => {
                                usage::event(
                                    "task_open",
                                    "success",
                                    json!({"stage":"browser_request_accepted"}),
                                );
                                app.show_info("Opened in browser");
                            }
                            Err(e) => {
                                usage::event(
                                    "task_open",
                                    "error",
                                    json!({"error_code":"browser_request_failed"}),
                                );
                                app.show_error(format!("Failed to open: {e}"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn handle_navigation_key(app: &mut App, key: &KeyEvent) -> bool {
    match (key.code, key.modifiers) {
        (KeyCode::Left | KeyCode::Right, KeyModifiers::NONE) => {
            app.jump_group(false, key.code == KeyCode::Right);
        }
        (KeyCode::Left | KeyCode::Right, KeyModifiers::SHIFT) => {
            app.jump_group(true, key.code == KeyCode::Right);
        }
        (KeyCode::Up, KeyModifiers::NONE) => app.move_selection(-1),
        (KeyCode::Down, KeyModifiers::NONE) => app.move_selection(1),
        (KeyCode::Home, KeyModifiers::NONE) => app.selected = 0,
        (KeyCode::End, KeyModifiers::NONE) => app.selected = app.selectable.len().saturating_sub(1),
        _ if key_matches(key, 'k') => app.move_selection(-1),
        _ if key_matches(key, 'j') => app.move_selection(1),
        _ => return false,
    }
    true
}

fn handle_jump_key(app: &mut App, key: &KeyEvent) {
    let Some(mut menu) = app.jump_menu.take() else {
        return;
    };
    let targets = app.filtered_jump_targets(&menu.query);
    match key.code {
        KeyCode::Esc => return,
        KeyCode::Enter => {
            if let Some(target) = targets.get(menu.selected) {
                app.selected = target.task_index;
                return;
            }
        }
        KeyCode::Up | KeyCode::BackTab => {
            menu.selected = bounded_selection(menu.selected, targets.len(), -1)
        }
        KeyCode::Down | KeyCode::Tab => {
            menu.selected = bounded_selection(menu.selected, targets.len(), 1)
        }
        KeyCode::Backspace => {
            menu.query.pop();
            menu.selected = 0;
        }
        KeyCode::Char(c) if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            menu.query.push(c);
            menu.selected = 0;
        }
        _ => {}
    }
    app.jump_menu = Some(menu);
}

fn handle_confirmation_key(
    app: &mut App,
    key: &KeyEvent,
    rt: &tokio::runtime::Runtime,
) -> Result<()> {
    let Some(confirm) = app.confirmation.take() else {
        return Ok(());
    };

    if key_matches(key, 'y') {
        start_request(app, rt, confirm.action);
    } else {
        usage::event(
            action_name(&confirm.action),
            "canceled",
            json!({"stage":"confirmation"}),
        );
        app.show_info("Cancelled");
    }
    Ok(())
}

fn action_name(action: &ConfirmAction) -> &'static str {
    match action {
        ConfirmAction::Complete(_) => "task_complete",
        ConfirmAction::Reopen(_) => "task_reopen",
        ConfirmAction::Delete(_) => "task_delete",
        ConfirmAction::Refresh => "refresh",
    }
}
fn start_request(app: &mut App, rt: &tokio::runtime::Runtime, action: ConfirmAction) {
    if app.pending.is_some() {
        return;
    }
    if !matches!(action, ConfirmAction::Refresh) {
        app.toast = None;
    }
    let client = app.client.clone();
    let token = app.token.clone();
    let api = app.api_url.clone();
    let task = match &action {
        ConfirmAction::Reopen(id) => app.completed.iter().find(|task| &task.id == id).cloned(),
        _ => None,
    };
    let request_action = action.clone();
    let handle = rt.spawn(async move {
        match request_action {
            ConfirmAction::Complete(id) => complete_task(&client, &token, &id, &api).await?,
            ConfirmAction::Reopen(_) => {
                let task = task.context("No completion to undo in this session")?;
                reopen_task_at(&client, &token, &task, &api).await?;
            }
            ConfirmAction::Delete(id) => delete_task(&client, &token, &id, &api).await?,
            ConfirmAction::Refresh => {
                return fetch_pages(&client, &token, &format!("{api}/tasks"))
                    .await
                    .map(Some);
            }
        }
        Ok(None)
    });
    app.pending = Some(PendingRequest {
        operation: usage::Operation::start(action_name(&action)),
        action,
        handle,
        started_at: Instant::now(),
    });
}

fn finish_pending_request(app: &mut App, rt: &tokio::runtime::Runtime) {
    if !app
        .pending
        .as_ref()
        .is_some_and(|pending| pending.handle.is_finished())
    {
        return;
    }
    let pending = app.pending.take().unwrap();
    let label = pending.label();
    match rt
        .block_on(pending.handle)
        .unwrap_or_else(|error| Err(error.into()))
    {
        Ok(Some(tasks)) => {
            app.set_tasks(tasks);
            pending.operation.finish(
                "success",
                json!({"visible_tasks":app.selectable.len(),"stage":"ui_applied"}),
            );
            let message = app
                .toast
                .as_ref()
                .map(|toast| toast.message.clone())
                .unwrap_or_else(|| "Refreshed tasks".into());
            app.show_info(message);
        }
        Ok(None) => {
            match pending.action {
                ConfirmAction::Complete(id) => {
                    app.remember_completion(&id);
                    app.show_info("Completed — u to undo");
                }
                ConfirmAction::Reopen(id) => {
                    app.forget_completion(&id);
                    app.show_info("Completion undone");
                }
                ConfirmAction::Delete(id) => {
                    app.forget_completion(&id);
                    app.entries.retain(
                        |entry| !matches!(entry, ListEntry::Task(item) if item.task.id == id),
                    );
                    app.selectable = app
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(index, entry)| {
                            matches!(entry, ListEntry::Task(_)).then_some(index)
                        })
                        .collect();
                    app.selected = app.selected.min(app.selectable.len().saturating_sub(1));
                    app.show_info("Deleted task");
                }
                ConfirmAction::Refresh => {}
            }
            pending
                .operation
                .finish("success", json!({"stage":"ui_applied"}));
            start_request(app, rt, ConfirmAction::Refresh);
        }
        Err(error) => {
            pending
                .operation
                .finish("error", json!({"error_code":"request_failed"}));
            app.show_error(format!("{label} failed: {error}"));
        }
    }
}

fn draw_ui(frame: &mut ratatui::Frame, app: &mut App) {
    let area = frame.area();

    let main_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(2)])
        .split(area);

    let body_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(main_chunks[0]);

    draw_task_list(frame, app, body_chunks[0]);
    draw_detail_pane(frame, app, body_chunks[1]);
    draw_status_bar(frame, app, main_chunks[1]);

    if let Some(pending) = &app.pending {
        draw_pending_request(frame, app, pending, area);
    } else if let Some(confirm) = &app.confirmation {
        draw_confirmation(frame, app, confirm, area);
    } else if let Some(menu) = &app.jump_menu {
        draw_jump_menu(frame, app, menu, area);
    } else if let Some(toast) = &app.toast {
        draw_toast(frame, app, toast, area);
    }
}

fn draw_task_list(frame: &mut ratatui::Frame, app: &mut App, area: Rect) {
    let theme = &app.theme;
    let block = Block::default()
        .title(theme.tasks_title.as_str())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.list_border));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let now = Utc::now();
    let selected_entry_idx = app.selectable.get(app.selected).copied();

    let items: Vec<ListItem> = app
        .entries
        .iter()
        .map(|entry| {
            let line = match entry {
                ListEntry::Spacer => Line::default(),
                ListEntry::ProjectHeader(name) => Line::from(vec![
                    Span::styled(
                        theme.project_icon.as_str(),
                        Style::default().fg(theme.project_icon_color),
                    ),
                    Span::styled(
                        truncate_display_width(
                            name,
                            inner.width as usize
                                - UnicodeWidthStr::width(theme.project_icon.as_str())
                                    .min(inner.width as usize),
                        ),
                        Style::default()
                            .fg(theme.project)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                ListEntry::SectionHeader(name) => Line::from(vec![
                    Span::styled(
                        theme.section_icon.as_str(),
                        Style::default().fg(theme.section_icon_color),
                    ),
                    Span::styled(
                        truncate_display_width(
                            name,
                            inner.width as usize
                                - UnicodeWidthStr::width(theme.section_icon.as_str())
                                    .min(inner.width as usize),
                        ),
                        Style::default()
                            .fg(theme.section)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ]),
                ListEntry::Task(item) => {
                    let content = strip_markdown_links(&item.task.content);
                    let desc = truncate_description_preview(&item.task.description);
                    let desc_part = if desc.is_empty() {
                        String::new()
                    } else {
                        format!(" | {desc}")
                    };

                    let (age, days) = task_timing(&item.task, app.filter.today, now);
                    let age_padded = pad_width(&age, app.max_age);
                    let age_color = if app.filter.today {
                        if days > 0 {
                            theme.age_old
                        } else {
                            theme.age_fresh
                        }
                    } else {
                        match days {
                            ..7 => theme.age_fresh,
                            7..30 => theme.age_aging,
                            _ => theme.age_old,
                        }
                    };

                    let completed = app.is_completed(&item.task.id);
                    let modifier = if completed {
                        Modifier::CROSSED_OUT
                    } else {
                        Modifier::empty()
                    };
                    let completed_style =
                        Style::default().fg(Color::DarkGray).add_modifier(modifier);
                    Line::from(vec![
                        Span::styled(
                            if completed {
                                theme.task_icon.replacen(theme.task_icon.trim(), "✓", 1)
                            } else {
                                theme.task_icon.clone()
                            },
                            Style::default().fg(theme.section),
                        ),
                        Span::styled(
                            format!("{age_padded}  "),
                            if completed {
                                completed_style
                            } else {
                                Style::default().fg(age_color)
                            },
                        ),
                        Span::styled(
                            content,
                            if completed {
                                completed_style
                            } else {
                                Style::default().fg(theme.task)
                            },
                        ),
                        Span::styled(
                            desc_part,
                            if completed {
                                completed_style
                            } else {
                                Style::default().fg(theme.description)
                            },
                        ),
                    ])
                }
            };

            ListItem::new(line)
        })
        .collect();

    let selected_completed = app
        .selected_task()
        .is_some_and(|item| app.is_completed(&item.task.id));
    let mut highlight_style = Style::default()
        .bg(theme.selected_bg)
        .add_modifier(Modifier::BOLD);
    if !selected_completed {
        highlight_style = highlight_style.fg(theme.selected_fg);
    }
    let list = List::new(items)
        .highlight_symbol("")
        .highlight_style(highlight_style)
        .scroll_padding(3);

    let mut list_state = ratatui::widgets::ListState::default()
        .with_offset(app.list_offset)
        .with_selected(selected_entry_idx);
    frame.render_stateful_widget(list.clone(), inner, &mut list_state);

    let pinned = pinned_group_context(&app.entries, list_state.offset(), inner.height as usize);
    if pinned.is_none() {
        drop(list);
        app.list_offset = list_state.offset();
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);
    frame.render_widget(ClearWidget, inner);

    let mut list_state = ratatui::widgets::ListState::default()
        .with_offset(list_state.offset())
        .with_selected(selected_entry_idx);
    frame.render_stateful_widget(list, chunks[1], &mut list_state);

    if let Some(pinned) =
        pinned_group_context(&app.entries, list_state.offset(), chunks[1].height as usize)
    {
        frame.render_widget(
            Paragraph::new(pinned_context_line(theme, pinned, chunks[0].width as usize)),
            chunks[0],
        );
    }
    app.list_offset = list_state.offset();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PinnedContext<'a> {
    project: Option<&'a str>,
    section: Option<&'a str>,
}

fn pinned_group_context(
    entries: &[ListEntry],
    offset: usize,
    visible_height: usize,
) -> Option<PinnedContext<'_>> {
    let visible_end = offset.saturating_add(visible_height).min(entries.len());
    let (task_index, item) = entries
        .iter()
        .enumerate()
        .take(visible_end)
        .skip(offset)
        .find_map(|(index, entry)| match entry {
            ListEntry::Task(item) => Some((index, item.as_ref())),
            _ => None,
        })?;
    let preceding_visible = &entries[offset..task_index];
    let project_visible = preceding_visible
        .iter()
        .any(|entry| matches!(entry, ListEntry::ProjectHeader(name) if name == &item.project_name));
    let section_visible = item.section_name == "No section"
        || preceding_visible.iter().any(
            |entry| matches!(entry, ListEntry::SectionHeader(name) if name == &item.section_name),
        );

    let context = PinnedContext {
        project: (!project_visible).then_some(item.project_name.as_str()),
        section: (!section_visible).then_some(item.section_name.as_str()),
    };
    (context.project.is_some() || context.section.is_some()).then_some(context)
}

fn pinned_context_line<'a>(theme: &'a Theme, context: PinnedContext<'a>, width: usize) -> Line<'a> {
    match (context.project, context.section) {
        (Some(project), Some(section)) => {
            let project_icon_width = UnicodeWidthStr::width(theme.project_icon.as_str());
            let section_icon = theme.section_icon.trim();
            let fixed_width = project_icon_width + 2 + UnicodeWidthStr::width(section_icon) + 1;
            let names_width = width.saturating_sub(fixed_width);
            let mut project_width = UnicodeWidthStr::width(project).min(names_width / 2);
            let mut section_width = names_width.saturating_sub(project_width);
            if UnicodeWidthStr::width(section) < section_width {
                project_width += section_width - UnicodeWidthStr::width(section);
                section_width = UnicodeWidthStr::width(section);
            }

            Line::from(vec![
                Span::styled(
                    theme.project_icon.as_str(),
                    Style::default().fg(theme.project_icon_color),
                ),
                Span::styled(
                    truncate_display_width(project, project_width),
                    Style::default()
                        .fg(theme.project)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(section_icon, Style::default().fg(theme.section_icon_color)),
                Span::raw(" "),
                Span::styled(
                    truncate_display_width(section, section_width),
                    Style::default()
                        .fg(theme.section)
                        .add_modifier(Modifier::ITALIC),
                ),
            ])
        }
        (Some(project), None) => {
            let available =
                width.saturating_sub(UnicodeWidthStr::width(theme.project_icon.as_str()));
            Line::from(vec![
                Span::styled(
                    theme.project_icon.as_str(),
                    Style::default().fg(theme.project_icon_color),
                ),
                Span::styled(
                    truncate_display_width(project, available),
                    Style::default()
                        .fg(theme.project)
                        .add_modifier(Modifier::BOLD),
                ),
            ])
        }
        (None, Some(section)) => {
            let icon = theme.section_icon.trim();
            let available = width
                .saturating_sub(UnicodeWidthStr::width(icon))
                .saturating_sub(1);
            Line::from(vec![
                Span::styled(icon, Style::default().fg(theme.section_icon_color)),
                Span::raw(" "),
                Span::styled(
                    truncate_display_width(section, available),
                    Style::default()
                        .fg(theme.section)
                        .add_modifier(Modifier::ITALIC),
                ),
            ])
        }
        (None, None) => Line::default(),
    }
}

fn truncate_display_width(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 3 {
        return ".".repeat(max_width);
    }

    let content_width = max_width - 3;
    let mut used = 0;
    let mut truncated = String::new();
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + character_width > content_width {
            break;
        }
        truncated.push(character);
        used += character_width;
    }
    truncated.push_str("...");
    truncated
}

fn pad_width(text: &str, width: usize) -> String {
    let text_width = text.chars().count();
    if text_width >= width {
        text.to_string()
    } else {
        format!("{}{}", text, " ".repeat(width - text_width))
    }
}

fn draw_detail_pane(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let theme = &app.theme;
    let block = Block::default()
        .title(theme.details_title.as_str())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.detail_border));

    let text = if let Some(item) = app.selected_task() {
        let task = &item.task;
        let added = parse_datetime(&task.added_at)
            .map(|dt| {
                dt.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|_| task.added_at.clone());
        let age = parse_datetime(&task.added_at)
            .map(|dt| format_age(Utc::now().signed_duration_since(dt)))
            .unwrap_or_else(|_| "?".to_string());

        let mut lines = vec![
            Line::from(vec![
                Span::styled("ID: ", Style::default().fg(theme.label)),
                Span::raw(&task.id),
            ]),
            Line::default(),
            Line::from(vec![
                Span::styled(
                    "Title: ",
                    Style::default()
                        .fg(theme.label)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(strip_markdown_links(&task.content)),
            ]),
            Line::default(),
        ];

        if app.is_completed(&task.id) {
            lines.push(Line::from(Span::styled(
                "✓ Completed this session — c to reopen, u to undo latest",
                Style::default().fg(theme.age_fresh),
            )));
            lines.push(Line::default());
        }

        if !task.description.is_empty() {
            lines.push(Line::from(vec![Span::styled(
                "Description:\n",
                Style::default()
                    .fg(theme.label)
                    .add_modifier(Modifier::BOLD),
            )]));
            for paragraph in task.description.lines() {
                lines.push(Line::raw(paragraph.to_string()));
            }
            lines.push(Line::default());
        }

        lines.push(Line::from(vec![
            Span::styled("Project: ", Style::default().fg(theme.label)),
            Span::raw(&item.project_name),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Section: ", Style::default().fg(theme.label)),
            Span::raw(&item.section_name),
        ]));
        if !app.filter.today {
            lines.push(Line::from(vec![
                Span::styled("Added: ", Style::default().fg(theme.label)),
                Span::raw(format!("{added} ({age})")),
            ]));
        }

        if let Some(due) = &task.due {
            let due_str = if app.filter.today {
                due.label(Local::now())
                    .map(|(label, _)| label)
                    .unwrap_or_else(|| "?".into())
            } else {
                due.datetime
                    .clone()
                    .or_else(|| due.date.clone())
                    .unwrap_or_else(|| due.string.clone())
            };
            let recurring = if due.is_recurring && !app.filter.today {
                " (recurring)"
            } else {
                ""
            };
            lines.push(Line::from(vec![
                Span::styled("Due: ", Style::default().fg(theme.label)),
                Span::raw(format!("{due_str}{recurring}")),
            ]));
        }

        let priority_label = 5 - task.priority.clamp(1, 4);
        lines.push(Line::from(vec![
            Span::styled("Priority: ", Style::default().fg(theme.label)),
            Span::raw(format!("p{priority_label}")),
        ]));

        if !task.labels.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("Labels: ", Style::default().fg(theme.label)),
                Span::raw(task.labels.join(", ")),
            ]));
        }

        lines.push(Line::from(vec![
            Span::styled("Comments: ", Style::default().fg(theme.label)),
            Span::raw(task.comment_count.to_string()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("URL: ", Style::default().fg(theme.label)),
            Span::raw(task_browser_url(task)),
        ]));

        Text::from(lines)
    } else {
        Text::from("No tasks to display.")
    };

    let paragraph = Paragraph::new(text)
        .block(block)
        .wrap(Wrap { trim: true })
        .scroll((0, 0));

    frame.render_widget(paragraph, area);
}

fn draw_status_bar(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let separator = app.theme.help_separator.as_str();
    let help = Text::from(vec![
        Line::from(format!(
            "↑↓/jk task {separator} ←→ section {separator} Shift+←→ project {separator} g jump {separator} Home/End"
        )),
        Line::from(format!(
            "o open {separator} c complete/reopen {separator} u undo {separator} d delete {separator} r refresh {separator} q quit"
        )),
    ]);
    let help_widget = Paragraph::new(help)
        .style(Style::default().fg(app.theme.status))
        .alignment(Alignment::Left);

    frame.render_widget(help_widget, area);
}

fn draw_jump_menu(frame: &mut ratatui::Frame, app: &App, menu: &JumpMenu, area: Rect) {
    let popup = centered_rect(
        area.width.saturating_sub(4).min(76),
        area.height.saturating_sub(2).min(20),
        area,
    );
    frame.render_widget(ClearWidget, popup);
    let block = Block::default()
        .title("Jump to project / section")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.list_border));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(format!("Search: {}", menu.query))
            .style(Style::default().fg(app.theme.task)),
        chunks[0],
    );
    let targets = app.filtered_jump_targets(&menu.query);
    if targets.is_empty() {
        frame.render_widget(
            Paragraph::new("No matching groups").style(Style::default().fg(app.theme.description)),
            chunks[1],
        );
    } else {
        let items: Vec<ListItem> = targets
            .iter()
            .map(|target| {
                let (icon, color) = if target.project {
                    (&app.theme.project_icon, app.theme.project)
                } else {
                    (&app.theme.section_icon, app.theme.section)
                };
                let label = format!("{icon}{}", target.label);
                ListItem::new(truncate_display_width(&label, chunks[1].width as usize))
                    .style(Style::default().fg(color))
            })
            .collect();
        let list = List::new(items).highlight_style(
            Style::default()
                .bg(app.theme.selected_bg)
                .fg(app.theme.selected_fg)
                .add_modifier(Modifier::BOLD),
        );
        let mut state = ratatui::widgets::ListState::default().with_selected(Some(menu.selected));
        frame.render_stateful_widget(list, chunks[1], &mut state);
    }
    frame.render_widget(
        Paragraph::new("Type to filter · ↑↓ select · Enter jump · Esc cancel")
            .style(Style::default().fg(app.theme.status)),
        chunks[2],
    );
}

fn draw_toast(frame: &mut ratatui::Frame, app: &App, toast: &Toast, area: Rect) {
    let available_width = area.width.saturating_sub(4);
    let width = (toast.message.chars().count() as u16 + 8)
        .min(available_width)
        .max(1);
    let popup = centered_rect(width, 5.min(area.height), area);
    let (title, color) = match toast.kind {
        ToastKind::Info => (app.theme.notice_title.as_str(), app.theme.info),
        ToastKind::Error => (app.theme.error_title.as_str(), app.theme.error),
    };

    frame.render_widget(ClearWidget, popup);
    let paragraph = Paragraph::new(Text::from(vec![
        Line::default(),
        Line::from(toast.message.as_str()),
    ]))
    .block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(color)),
    )
    .style(Style::default().fg(color))
    .alignment(Alignment::Center)
    .wrap(Wrap { trim: true });
    frame.render_widget(paragraph, popup);
}

fn draw_pending_request(
    frame: &mut ratatui::Frame,
    app: &App,
    pending: &PendingRequest,
    area: Rect,
) {
    let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spinner = frames[(pending.started_at.elapsed().as_millis() / 100) as usize % frames.len()];
    let popup = centered_rect(48.min(area.width), 5.min(area.height), area);
    frame.render_widget(ClearWidget, popup);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(format!("{spinner} {}…", pending.label())),
            Line::from("Waiting for Todoist"),
            Line::from("q / Esc / Ctrl+C to quit"),
        ])
        .block(
            Block::default()
                .title("Working")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(app.theme.confirm)),
        )
        .alignment(Alignment::Center),
        popup,
    );
}

fn draw_confirmation(frame: &mut ratatui::Frame, app: &App, confirm: &ConfirmState, area: Rect) {
    let width = (confirm.message.len() as u16 + 8)
        .min(area.width.saturating_sub(4))
        .max(40);
    let height = 5;
    let popup = centered_rect(width, height, area);

    frame.render_widget(ClearWidget, popup);

    let block = Block::default()
        .title(app.theme.confirm_title.as_str())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.confirm));

    let text = Text::from(vec![
        Line::raw(""),
        Line::from(vec![Span::raw(&confirm.message)]),
        Line::raw(""),
    ]);

    let paragraph = Paragraph::new(text)
        .block(block)
        .alignment(Alignment::Center);

    frame.render_widget(paragraph, popup);
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length((area.height.saturating_sub(height)) / 2),
            Constraint::Length(height),
            Constraint::Length((area.height.saturating_sub(height)) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length((area.width.saturating_sub(width)) / 2),
            Constraint::Length(width),
            Constraint::Length((area.width.saturating_sub(width)) / 2),
        ])
        .split(vertical[1])[1]
}

struct TaskRow {
    id: String,
    age: String,
    added: String,
    content: String,
    description: String,
    days: i64,
}

fn print_plain_list(
    projects: &[Project],
    sections: &[Section],
    tasks: &[Task],
    filter: &TaskFilter,
) -> Result<()> {
    let project_names: HashMap<String, String> = projects
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();

    let section_names: HashMap<String, (String, i64)> = sections
        .iter()
        .map(|s| (s.id.clone(), (s.name.clone(), s.order)))
        .collect();

    let today = Local::now().date_naive();
    let mut by_project: HashMap<String, Vec<&Task>> = HashMap::new();
    for task in tasks {
        let project_name = project_names
            .get(&task.project_id)
            .cloned()
            .unwrap_or_else(|| "Unknown".to_string());

        if !filter.matches(task, &project_name, today) {
            continue;
        }

        by_project
            .entry(task.project_id.clone())
            .or_default()
            .push(task);
    }

    let mut grouped: Vec<(String, Vec<&Task>)> = by_project
        .into_iter()
        .map(|(project_id, tasks)| {
            let name = project_names
                .get(&project_id)
                .cloned()
                .unwrap_or_else(|| "Unknown".to_string());
            (name, tasks)
        })
        .collect();
    grouped.sort_by(|a, b| a.0.cmp(&b.0));

    let now = Utc::now();
    for (project_name, tasks) in grouped {
        println!("\n{}", project_header(&project_name));

        let mut by_section: HashMap<Option<String>, Vec<&Task>> = HashMap::new();
        for task in tasks {
            by_section
                .entry(task.section_id.clone())
                .or_default()
                .push(task);
        }

        let mut sections_sorted: Vec<(String, i64, Vec<&Task>)> = by_section
            .into_iter()
            .map(|(section_id, tasks)| {
                let (name, order) = section_id
                    .as_ref()
                    .and_then(|id| section_names.get(id).cloned())
                    .unwrap_or_else(|| ("No section".to_string(), 0));
                (name, order, tasks)
            })
            .collect();
        sections_sorted.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));

        let mut first_section = true;
        for (section_name, _, section_tasks) in sections_sorted {
            if !first_section {
                println!();
            }
            first_section = false;

            if section_name != "No section" {
                println!("  {}", section_header(&section_name));
            }

            let mut section_tasks = section_tasks;
            section_tasks.sort_by(|a, b| a.added_at.cmp(&b.added_at));

            let rows: Result<Vec<TaskRow>> = section_tasks
                .iter()
                .map(|task| {
                    let (age, days) = task_timing(task, filter.today, now);
                    let date = if filter.today {
                        task.due
                            .as_ref()
                            .and_then(|due| due.local_date(&Local))
                            .map(|date| date.to_string())
                            .unwrap_or_default()
                    } else {
                        parse_datetime(&task.added_at)?
                            .with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    };
                    Ok(TaskRow {
                        id: task.id.clone(),
                        age,
                        added: date,
                        content: strip_markdown_links(&task.content),
                        description: truncate_description_preview(&task.description),
                        days,
                    })
                })
                .collect();
            let rows = rows?;

            let max_id = rows.iter().map(|r| r.id.len()).max().unwrap_or(0);
            let max_age = rows.iter().map(|r| r.age.len()).max().unwrap_or(0);
            let max_date = rows.iter().map(|r| r.added.len()).max().unwrap_or(0);

            for row in rows {
                let id_padded = format!("{:<width$}", row.id.dimmed(), width = max_id);
                let age_padded = format!("{:<width$}", row.age, width = max_age);
                let date_padded = format!("{:<width$}", row.added, width = max_date);
                let age_colored = if filter.today {
                    if row.days > 0 {
                        age_padded.red()
                    } else {
                        age_padded.green()
                    }
                } else {
                    match row.days {
                        ..7 => age_padded.green(),
                        7..30 => age_padded.yellow(),
                        _ => age_padded.red(),
                    }
                };
                let desc_part = if row.description.is_empty() {
                    String::new()
                } else {
                    format!(" | {}", row.description.dimmed())
                };
                println!(
                    "    {}  {}  {}  {}{}",
                    id_padded,
                    age_colored,
                    date_padded.dimmed(),
                    row.content,
                    desc_part
                );
            }
        }
    }

    Ok(())
}

async fn complete_task(client: &reqwest::Client, token: &str, id: &str, api: &str) -> Result<()> {
    client
        .post(format!("{api}/tasks/{id}/close"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()
        .context("failed to complete task")?;
    Ok(())
}

fn recurring_undo_command(task: &Task, command_id: &str) -> serde_json::Value {
    let due = task.due.as_ref().expect("recurring task has a due date");
    let mut original_due = serde_json::json!({
        "date": due.datetime.as_ref().or(due.date.as_ref()),
        "string": due.string,
        "is_recurring": true,
    });
    if let Some(timezone) = &due.timezone {
        original_due["timezone"] = serde_json::json!(timezone);
    }
    serde_json::json!({
        "type": "item_update_date_complete",
        "uuid": command_id,
        "args": {
            "id": task.id,
            "is_forward": 0,
            "due": original_due,
        },
    })
}

async fn reopen_task_at(
    client: &reqwest::Client,
    token: &str,
    task: &Task,
    api: &str,
) -> Result<()> {
    if task.due.as_ref().is_some_and(|due| due.is_recurring) {
        // The Sync undo command restores both the occurrence and completion history.
        let command_id = uuid::Uuid::new_v4().to_string();
        let commands = serde_json::json!([recurring_undo_command(task, &command_id)]);
        let result: serde_json::Value = client
            .post(format!("{api}/sync"))
            .bearer_auth(token)
            .form(&[("commands", commands.to_string())])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        anyhow::ensure!(
            result["sync_status"][&command_id] == "ok",
            "Todoist rejected recurring undo: {}",
            result["sync_status"][&command_id]
        );
    } else {
        client
            .post(format!("{api}/tasks/{}/reopen", task.id))
            .bearer_auth(token)
            .send()
            .await?
            .error_for_status()
            .context("failed to reopen task")?;
    }
    Ok(())
}

async fn delete_task(client: &reqwest::Client, token: &str, id: &str, api: &str) -> Result<()> {
    client
        .delete(format!("{api}/tasks/{id}"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()
        .context("failed to delete task")?;
    Ok(())
}

fn project_header(name: &str) -> String {
    format!("{} {}", "▶".yellow(), name.bold().cyan())
}

fn section_header(name: &str) -> String {
    format!("{} {}", "├".yellow(), name.italic().bright_white())
}

fn strip_markdown_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '[' {
            out.push(c);
            continue;
        }
        let mut label = String::new();
        let mut found_bracket = false;
        for c2 in chars.by_ref() {
            if c2 == ']' {
                found_bracket = true;
                break;
            }
            label.push(c2);
        }
        if !found_bracket {
            out.push('[');
            out.push_str(&label);
            continue;
        }
        if chars.peek() == Some(&'(') {
            chars.next();
            for c2 in chars.by_ref() {
                if c2 == ')' {
                    break;
                }
            }
        }
        out.push_str(&label);
    }
    out
}

fn task_browser_url(task: &Task) -> String {
    if task.url.trim().is_empty() {
        format!("https://app.todoist.com/app/task/{}", task.id)
    } else {
        task.url.clone()
    }
}

fn truncate_description_preview(desc: &str) -> String {
    let desc = desc.trim();
    if desc.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = desc.chars().collect();
    if chars.len() <= DESC_PREVIEW_LEN {
        desc.to_string()
    } else {
        format!(
            "{}...",
            chars[..DESC_PREVIEW_LEN].iter().collect::<String>()
        )
    }
}

fn truncate_text(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        text.to_string()
    } else {
        format!("{}...", chars[..max].iter().collect::<String>())
    }
}

async fn fetch_sections(client: &reqwest::Client, token: &str) -> Result<Vec<Section>> {
    fetch_pages(client, token, &format!("{TODOIST_API}/sections")).await
}

async fn fetch_projects(client: &reqwest::Client, token: &str) -> Result<Vec<Project>> {
    fetch_pages(client, token, &format!("{TODOIST_API}/projects")).await
}

async fn fetch_tasks(client: &reqwest::Client, token: &str) -> Result<Vec<Task>> {
    fetch_pages(client, token, &format!("{TODOIST_API}/tasks")).await
}

async fn fetch_pages<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    token: &str,
    url: &str,
) -> Result<Vec<T>> {
    let mut results = Vec::new();
    let mut cursor = None;
    loop {
        let mut request = client.get(url).bearer_auth(token);
        if let Some(cursor) = &cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let page: PaginatedResponse<T> = request
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("failed to parse paginated response")?;
        results.extend(page.results);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(results),
        }
    }
}

fn parse_datetime(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .with_context(|| format!("failed to parse datetime: {}", raw))
}

fn format_age(dur: chrono::TimeDelta) -> String {
    let days = dur.num_days();
    let hours = dur.num_hours() - days * 24;
    if days > 0 {
        format!("{}d {}h", days, hours)
    } else {
        format!("{}h", hours)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn navigation_app() -> App {
        let projects = vec![
            Project {
                id: "a".into(),
                name: "Alpha".into(),
            },
            Project {
                id: "b".into(),
                name: "Работа".into(),
            },
        ];
        let sections = vec![
            Section {
                id: "one".into(),
                name: "One".into(),
                order: 1,
            },
            Section {
                id: "two".into(),
                name: "Two".into(),
                order: 2,
            },
        ];
        let tasks = [
            ("a", None),
            ("a", None),
            ("a", Some("one")),
            ("a", Some("one")),
            ("a", Some("two")),
            ("b", Some("one")),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (project, section))| {
            let mut task = test_task(&i.to_string(), "");
            task.project_id = project.into();
            task.section_id = section.map(str::to_string);
            task.order = i as i64;
            task
        })
        .collect();
        App::new(
            reqwest::Client::new(),
            String::new(),
            TaskFilter::default(),
            projects,
            sections,
            tasks,
            theme::get("classic").unwrap(),
        )
    }

    fn drain_pending(app: &mut App, rt: &tokio::runtime::Runtime) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.pending.is_some() {
            assert!(
                Instant::now() < deadline,
                "background request did not finish"
            );
            finish_pending_request(app, rt);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn confirmation_shows_loading_before_slow_api_and_keeps_undo_retryable() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sent, received) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            for (index, (path, status, body)) in [
                ("POST /tasks/0/close HTTP", "200 OK", "null"),
                ("GET /tasks HTTP", "500 Internal Server Error", "null"),
                ("POST /tasks/0/reopen HTTP", "500 Internal Server Error", "null"),
                ("POST /tasks/0/reopen HTTP", "200 OK", "null"),
                ("GET /tasks HTTP", "200 OK", r#"{"results":[{"id":"0","content":"Restored task","project_id":"a","section_id":null}],"next_cursor":null}"#),
            ].into_iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = [0; 4096];
                let count = stream.read(&mut request).unwrap();
                assert!(String::from_utf8_lossy(&request[..count]).starts_with(path));
                if index == 0 {
                    sent.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = navigation_app();
        app.api_url = url;
        app.client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        app.confirmation = Some(ConfirmState {
            action: ConfirmAction::Complete("0".into()),
            message: "Complete?".into(),
        });
        handle_confirmation_key(
            &mut app,
            &KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &rt,
        )
        .unwrap();
        assert!(app.pending.is_none());
        assert!(app.completed.is_empty());
        app.confirmation = Some(ConfirmState {
            action: ConfirmAction::Complete("0".into()),
            message: "Complete?".into(),
        });
        handle_confirmation_key(
            &mut app,
            &KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &rt,
        )
        .unwrap();
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(app.confirmation.is_none());
        assert!(app.pending.is_some());
        assert!(!app.is_completed("0"));
        // Repeated actions during a request must not send duplicate mutations.
        start_request(&mut app, &rt, ConfirmAction::Complete("0".into()));
        for (width, height) in [(120, 24), (30, 8)] {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            let rendered: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(rendered.contains("Waiting for Todoist"));
        }
        assert!(is_quit_key(&KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        )));
        release.send(()).unwrap();
        drain_pending(&mut app, &rt);
        assert!(app.is_completed("0"));
        assert_eq!(app.selected_task().unwrap().task.id, "0");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Error);
        start_request(&mut app, &rt, ConfirmAction::Reopen("0".into()));
        drain_pending(&mut app, &rt);
        assert!(app.is_completed("0"));
        assert_eq!(app.completed.last().unwrap().id, "0");
        start_request(&mut app, &rt, ConfirmAction::Reopen("0".into()));
        drain_pending(&mut app, &rt);
        assert!(!app.is_completed("0"));
        assert!(app.completed.is_empty());
        assert_eq!(app.selected_task().unwrap().task.content, "Restored task");
        assert_eq!(app.toast.as_ref().unwrap().message, "Completion undone");
        server.join().unwrap();
    }

    #[test]
    fn completion_survives_refresh_without_moving_selection_and_undo_is_lifo() {
        let mut app = navigation_app();
        app.selected = 2;
        let original = app.selected_task().unwrap().task.clone();
        app.remember_completion(&original.id);
        app.remember_completion(&original.id);
        app.set_tasks(Vec::new());
        assert_eq!(app.selectable.len(), 1);
        assert_eq!(app.selected_task().unwrap().task.id, original.id);
        assert!(app.is_completed(&original.id));
        app.set_tasks(vec![original.clone()]);
        assert_eq!(app.selectable.len(), 1);
        assert_eq!(app.completed.len(), 1);
        assert!(navigation_app().completed.is_empty());

        let mut app = navigation_app();
        app.remember_completion("0");
        app.remember_completion("2");
        app.forget_completion("2");
        assert_eq!(app.completed.last().unwrap().id, "0");
        assert!(!app.is_completed("2"));
        // A failed refresh after successful undo must still remove the strikeout.
        assert!(
            app.entries
                .iter()
                .any(|entry| { matches!(entry, ListEntry::Task(item) if item.task.id == "2") })
        );
    }

    #[test]
    fn completed_occurrence_stays_visible_in_today_even_after_recurring_advances() {
        let mut app = navigation_app();
        let mut task = app.selected_task().unwrap().task.clone();
        let today = Local::now().date_naive();
        task.due = Some(Due {
            date: Some(today.to_string()),
            datetime: None,
            timezone: None,
            string: "every day".into(),
            is_recurring: true,
        });
        app.filter.today = true;
        app.set_tasks(vec![task.clone()]);
        app.remember_completion(&task.id);
        task.due.as_mut().unwrap().date = Some((today + TimeDelta::days(1)).to_string());
        app.set_tasks(vec![task.clone()]);
        assert_eq!(app.selectable.len(), 1);
        assert_eq!(
            app.selected_task().unwrap().task.due.as_ref().unwrap().date,
            Some(today.to_string())
        );
        app.forget_completion(&task.id);
        app.set_tasks(vec![task]);
        assert!(app.selectable.is_empty());
    }

    #[test]
    fn completion_keeps_columns_and_grays_timing_even_when_selected() {
        for name in ["classic", "forest", "sunset", "ocean", "midnight"] {
            for today in [false, true] {
                let mut app = navigation_app();
                app.theme = theme::get(name).unwrap();
                let mut task = app.selected_task().unwrap().task.clone();
                task.content = "Finished task".into();
                task.due = Some(due(&Local::now().date_naive().to_string(), None));
                app.filter.today = today;
                app.set_tasks(vec![task.clone()]);
                let mut terminal =
                    Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
                terminal
                    .draw(|frame| draw_task_list(frame, &mut app, frame.area()))
                    .unwrap();
                let before = terminal.backend().buffer().clone();
                let title_position = before
                    .content
                    .iter()
                    .position(|cell| cell.symbol() == "F")
                    .unwrap();
                let row_start = title_position / 100 * 100;
                let timing_position = before.content[row_start..title_position]
                    .iter()
                    .position(|cell| {
                        if today {
                            cell.symbol() == "T"
                        } else {
                            cell.symbol().chars().any(|c| c.is_ascii_digit())
                        }
                    })
                    .unwrap()
                    + row_start;
                app.remember_completion(&task.id);
                app.set_tasks(Vec::new());
                for selected in [true, false] {
                    if !selected {
                        let mut other = task.clone();
                        other.id = "other".into();
                        other.content = "Active task".into();
                        other.order += 1;
                        app.set_tasks(vec![other]);
                        app.selected = 1;
                    }
                    terminal
                        .draw(|frame| draw_task_list(frame, &mut app, frame.area()))
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    let after_title = buffer
                        .content
                        .iter()
                        .position(|cell| cell.symbol() == "F")
                        .unwrap();
                    assert_eq!(
                        after_title, title_position,
                        "{name}, today={today}, selected={selected}"
                    );
                    assert_eq!(
                        buffer.content[timing_position].symbol(),
                        before.content[timing_position].symbol()
                    );
                    for index in [timing_position, title_position] {
                        assert_eq!(buffer.content[index].fg, Color::DarkGray);
                        assert!(
                            buffer.content[index]
                                .modifier
                                .contains(Modifier::CROSSED_OUT)
                        );
                    }
                }
                app.forget_completion(&task.id);
                app.selected = 0;
                terminal
                    .draw(|frame| draw_task_list(frame, &mut app, frame.area()))
                    .unwrap();
                assert!(
                    !terminal.backend().buffer().content[timing_position]
                        .modifier
                        .contains(Modifier::CROSSED_OUT)
                );
            }
        }
    }

    #[test]
    fn completed_rows_render_struck_through_and_can_be_selected_in_every_theme() {
        for name in ["classic", "forest", "sunset", "ocean", "midnight"] {
            let mut app = navigation_app();
            app.theme = theme::get(name).unwrap();
            let mut task = app.selected_task().unwrap().task.clone();
            task.content = "Finished task".into();
            app.set_tasks(vec![task]);
            app.remember_completion("0");
            app.set_tasks(Vec::new());
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(150, 24)).unwrap();
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(text.contains("✓"));
            assert!(text.contains("Completed this session"));
            assert!(buffer.content.iter().any(|cell| {
                cell.symbol() == "F" && cell.modifier.contains(Modifier::CROSSED_OUT)
            }));
            app.forget_completion("0");
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            assert!(
                !terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .any(|cell| { cell.modifier.contains(Modifier::CROSSED_OUT) })
            );
        }
    }

    fn undo_server(recurring: bool, success: bool) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(header_end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..header_end]).to_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length: ")
                                .map(|v| v.parse().unwrap())
                        })
                        .unwrap_or(0);
                    if bytes.len() >= header_end + 4 + length {
                        break;
                    }
                }
            }
            let request = String::from_utf8(bytes).unwrap();
            assert!(
                request
                    .to_lowercase()
                    .contains("authorization: bearer test-token")
            );
            let (status, body) = if recurring {
                assert!(request.starts_with("POST /sync HTTP"));
                let encoded = request
                    .split("\r\n\r\n")
                    .nth(1)
                    .unwrap()
                    .strip_prefix("commands=")
                    .unwrap();
                let mut decoded = Vec::new();
                let mut chars = encoded.as_bytes().iter().copied();
                while let Some(c) = chars.next() {
                    decoded.push(if c == b'%' {
                        let hex = [chars.next().unwrap(), chars.next().unwrap()];
                        u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap()
                    } else if c == b'+' {
                        b' '
                    } else {
                        c
                    });
                }
                let commands: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
                assert_eq!(commands[0]["type"], "item_update_date_complete");
                assert_eq!(commands[0]["args"]["id"], "undo-task");
                assert_eq!(commands[0]["args"]["is_forward"], 0);
                assert_eq!(
                    commands[0]["args"]["due"]["date"],
                    "2026-10-13T15:00:00+02:00"
                );
                assert_eq!(commands[0]["args"]["due"]["string"], "every day at 15:00");
                assert_eq!(commands[0]["args"]["due"]["timezone"], "Europe/Warsaw");
                let id = commands[0]["uuid"].as_str().unwrap();
                assert!(uuid::Uuid::parse_str(id).is_ok());
                let result = if success {
                    serde_json::json!("ok")
                } else {
                    serde_json::json!({"error": "Task not found", "error_code": 22})
                };
                (
                    "200 OK",
                    serde_json::json!({"sync_status": {id: result}}).to_string(),
                )
            } else {
                assert!(request.starts_with("POST /tasks/undo-task/reopen HTTP"));
                (
                    if success { "200 OK" } else { "404 Not Found" },
                    "null".into(),
                )
            };
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        (url, server)
    }

    #[tokio::test]
    async fn undo_uses_todoist_contract_and_rejects_http_and_sync_failures() {
        for recurring in [false, true] {
            for success in [false, true] {
                let (url, server) = undo_server(recurring, success);
                let mut task = test_task("undo-task", "");
                if recurring {
                    task.due = Some(Due {
                        date: Some("2026-10-13".into()),
                        datetime: Some("2026-10-13T15:00:00+02:00".into()),
                        timezone: Some("Europe/Warsaw".into()),
                        string: "every day at 15:00".into(),
                        is_recurring: true,
                    });
                }
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap();
                let result = reopen_task_at(&client, "test-token", &task, &url).await;
                server.join().unwrap();
                assert_eq!(result.is_ok(), success);
            }
        }
    }

    #[test]
    fn horizontal_arrows_jump_sections_and_shift_arrows_jump_projects() {
        let mut app = navigation_app();
        for (code, modifiers, expected) in [
            (KeyCode::Down, KeyModifiers::NONE, "1"),
            (KeyCode::Right, KeyModifiers::NONE, "2"),
            (KeyCode::Right, KeyModifiers::NONE, "4"),
            (KeyCode::Right, KeyModifiers::SHIFT, "5"),
            (KeyCode::Left, KeyModifiers::SHIFT, "0"),
            (KeyCode::Right, KeyModifiers::NONE, "2"),
            (KeyCode::Left, KeyModifiers::NONE, "0"),
            (KeyCode::End, KeyModifiers::NONE, "5"),
            (KeyCode::Home, KeyModifiers::NONE, "0"),
        ] {
            assert!(handle_navigation_key(
                &mut app,
                &KeyEvent::new(code, modifiers)
            ));
            assert_eq!(app.selected_task().unwrap().task.id, expected);
        }
        for (code, modifiers) in [
            (KeyCode::Down, KeyModifiers::CONTROL),
            (KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SUPER),
            (KeyCode::Down, KeyModifiers::ALT),
            (KeyCode::Down, KeyModifiers::SUPER),
            (KeyCode::Right, KeyModifiers::CONTROL),
            (KeyCode::Tab, KeyModifiers::NONE),
        ] {
            assert!(!handle_navigation_key(
                &mut app,
                &KeyEvent::new(code, modifiers)
            ));
            assert_eq!(app.selected, 0);
        }
    }

    #[test]
    fn group_jumps_skip_tasks_and_stop_at_boundaries() {
        let mut app = navigation_app();
        app.selected = 1;
        app.jump_group(false, true);
        assert_eq!(app.selected_task().unwrap().task.id, "2");
        app.jump_group(false, true);
        assert_eq!(app.selected_task().unwrap().task.id, "4");
        app.jump_group(false, true);
        assert_eq!(app.selected_task().unwrap().task.id, "5");
        app.jump_group(false, true);
        assert_eq!(app.selected, 5);
        app.jump_group(false, false);
        assert_eq!(app.selected, 4);
        app.jump_group(true, false);
        assert_eq!(app.selected, 4); // First project: no wrapping or cursor reset.
        app.jump_group(true, true);
        assert_eq!(app.selected, 5);
        app.jump_group(true, false);
        assert_eq!(app.selected, 0);
        app.jump_group(false, false);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn jump_menu_filters_paths_and_keeps_cancel_and_empty_results_safe() {
        let mut app = navigation_app();
        app.selected = 3;
        app.open_jump_menu();
        let menu = app.jump_menu.as_ref().unwrap();
        assert_eq!(
            app.filtered_jump_targets(&menu.query)[menu.selected].label,
            "Alpha / One"
        );
        for c in "РАБОТА / ONE".chars() {
            handle_jump_key(
                &mut app,
                &KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_jump_key(&mut app, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.jump_menu.is_none());
        assert_eq!(app.selected_task().unwrap().task.id, "5");
        app.open_jump_menu();
        for c in "qcd".chars() {
            handle_jump_key(
                &mut app,
                &KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        handle_jump_key(&mut app, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.jump_menu.is_some());
        assert!(app.confirmation.is_none());
        assert_eq!(app.selected, 5);
        handle_jump_key(
            &mut app,
            &KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(app.jump_menu.as_ref().unwrap().query, "qc");
        handle_jump_key(&mut app, &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.jump_menu.is_none());
        assert_eq!(app.selected, 5);
        app.open_jump_menu();
        assert!(app.jump_menu.as_ref().unwrap().query.is_empty());
        assert_eq!(app.filtered_jump_targets("one").len(), 2); // Repeated names have distinct project paths.
        assert_eq!(app.filtered_jump_targets("no section")[0].task_index, 0);
        assert!(key_matches(
            &KeyEvent::new(KeyCode::Char('п'), KeyModifiers::NONE),
            'g'
        ));
    }

    #[test]
    fn jump_menu_renders_in_all_themes_and_empty_or_small_views() {
        let mut app = navigation_app();
        for name in ["classic", "forest", "sunset", "ocean", "midnight"] {
            app.theme = theme::get(name).unwrap();
            app.open_jump_menu();
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            let rendered: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(rendered.contains("Jump to project / section"));
            assert!(rendered.contains("Alpha / No section"));
            assert!(rendered.contains("Работа / One"));
        }
        app.set_tasks(Vec::new());
        app.jump_group(false, true);
        app.jump_group(true, false);
        app.open_jump_menu();
        handle_jump_key(&mut app, &KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        handle_jump_key(&mut app, &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.selected_task().is_none());
        for (width, height) in [(80, 24), (20, 5), (1, 1)] {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            if width == 80 {
                let rendered: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(rendered.contains("No matching groups"));
            }
        }
    }

    #[tokio::test]
    async fn fetches_every_page_with_the_returned_cursor() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/tasks", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (expected, body) in [
                (
                    "GET /tasks HTTP",
                    r#"{"results":[1],"next_cursor":"page2"}"#,
                ),
                (
                    "GET /tasks?cursor=page2 HTTP",
                    r#"{"results":[2],"next_cursor":null}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 4096];
                let count = stream.read(&mut request).unwrap();
                assert!(String::from_utf8_lossy(&request[..count]).starts_with(expected));
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let results: Vec<u32> = fetch_pages(&client, "test-token", &url).await.unwrap();
        server.join().unwrap();
        assert_eq!(results, vec![1, 2]);
    }

    #[test]
    fn today_timing_uses_current_occurrence_instead_of_creation_age() {
        let now = Local
            .with_ymd_and_hms(2026, 9, 5, 16, 30, 0)
            .unwrap()
            .with_timezone(&Utc);
        let mut task = test_task("1", "");
        task.added_at = "2020-01-01T00:00:00Z".into();
        task.due = Some(due("2026-09-05", None));
        task.due.as_mut().unwrap().is_recurring = true;
        assert_eq!(task_timing(&task, true, now), ("Today ↻".into(), 0));
        task.due = Some(due("2026-09-04T17:00:00", None));
        assert_eq!(
            task_timing(&task, true, now),
            ("Yesterday 17:00 (overdue)".into(), 1)
        );
        task.due = Some(due("2026-08-22", None));
        assert_eq!(
            task_timing(&task, true, now),
            ("2026-08-22 (overdue)".into(), 14)
        );
        assert!(task_timing(&task, false, now).1 > 2000);
    }

    #[test]
    fn today_view_renders_due_label_and_hides_creation_age() {
        let mut task = test_task("1", "");
        task.added_at = "2020-01-01T00:00:00Z".into();
        task.due = Some(due(&Local::now().date_naive().to_string(), None));
        let mut app = App::new(
            reqwest::Client::new(),
            String::new(),
            TaskFilter {
                project: None,
                today: true,
            },
            Vec::new(),
            Vec::new(),
            vec![task],
            theme::get("classic").unwrap(),
        );
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Today"));
        assert!(rendered.contains("Due: Today"));
        assert!(!rendered.contains("Added:"));
        assert!(!rendered.contains("2020-01-01"));
    }

    #[test]
    fn today_combines_with_existing_display_options() {
        let args =
            Args::try_parse_from(["gtd", "--today", "--plain", "--project", "Work"]).unwrap();
        assert!(args.today);
        assert!(args.plain);
        assert_eq!(args.project.as_deref(), Some("Work"));
        assert!(!Args::try_parse_from(["gtd"]).unwrap().today);
    }

    fn due(date: &str, datetime: Option<&str>) -> Due {
        Due {
            date: Some(date.to_string()),
            datetime: datetime.map(str::to_string),
            timezone: None,
            string: String::new(),
            is_recurring: false,
        }
    }

    #[test]
    fn due_dates_handle_local_calendar_and_timezone_boundaries() {
        let timezone = chrono::FixedOffset::east_opt(3 * 3600).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        for value in ["2026-09-05", "2026-09-05T12:30:00", "2026-09-04T22:30:00Z"] {
            assert_eq!(due(value, None).local_date(&timezone), Some(today));
        }
        assert_eq!(
            due("2026-09-04", Some("2026-09-04T22:30:00Z")).local_date(&timezone),
            Some(today)
        );
        assert_ne!(
            due("2026-09-05T23:30:00Z", None).local_date(&timezone),
            Some(today)
        );
        assert_eq!(due("invalid", None).local_date(&timezone), None);
    }

    #[test]
    fn today_filter_excludes_other_dates_and_combines_with_project() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        let filter = TaskFilter {
            project: Some("Work".into()),
            today: true,
        };
        let mut task = test_task("1", "");
        assert!(!filter.matches(&task, "Work", today));
        for date in ["2026-09-06", "invalid"] {
            task.due = Some(due(date, None));
            assert!(!filter.matches(&task, "Work", today));
            assert!(TaskFilter::default().matches(&task, "Work", today));
        }
        task.due = Some(due("2026-09-04", None));
        assert!(filter.matches(&task, "Work", today));
        task.due = Some(due("2026-09-05", None));
        assert!(filter.matches(&task, "work", today));
        assert!(!filter.matches(&task, "Personal", today));
        task.due.as_mut().unwrap().is_recurring = true;
        assert!(filter.matches(&task, "Work", today));
    }

    #[test]
    fn today_filter_survives_task_list_refresh() {
        let mut task = test_task("1", "");
        task.due = Some(due(&Local::now().date_naive().to_string(), None));
        let mut app = App::new(
            reqwest::Client::new(),
            String::new(),
            TaskFilter {
                project: None,
                today: true,
            },
            Vec::new(),
            Vec::new(),
            vec![task.clone(), test_task("2", "")],
            theme::get("classic").unwrap(),
        );
        assert_eq!(app.selectable.len(), 1);
        app.set_tasks(vec![test_task("3", ""), task]);
        assert_eq!(app.selectable.len(), 1);
        assert_eq!(app.selected_task().unwrap().task.id, "1");
    }

    #[test]
    fn strips_markdown_link_targets() {
        assert_eq!(
            strip_markdown_links("Read [the guide](https://example.com) today"),
            "Read the guide today"
        );
    }

    #[test]
    fn preserves_unclosed_markdown_label() {
        assert_eq!(strip_markdown_links("Read [the guide"), "Read [the guide");
    }

    #[test]
    fn truncates_description_on_character_boundaries() {
        let input = "абвгдеёжзийклмнопрстуфхцчшщъыьэюя";
        let preview = truncate_description_preview(input);

        assert_eq!(preview.chars().count(), DESC_PREVIEW_LEN + 3);
        assert!(preview.ends_with("..."));
    }

    #[test]
    fn leaves_short_description_unchanged() {
        assert_eq!(truncate_description_preview("  short note  "), "short note");
    }

    #[test]
    fn formats_age_in_days_and_hours() {
        assert_eq!(format_age(TimeDelta::hours(51)), "2d 3h");
        assert_eq!(format_age(TimeDelta::hours(5)), "5h");
    }

    #[test]
    fn parses_rfc3339_datetime_as_utc() {
        let parsed = parse_datetime("2026-08-22T12:30:00+03:00").unwrap();

        assert_eq!(parsed.to_rfc3339(), "2026-08-22T09:30:00+00:00");
    }

    #[test]
    fn builds_current_todoist_url_when_api_url_is_missing() {
        let task = test_task("6qQhr9Qrg3v2QpVR", "");

        assert_eq!(
            task_browser_url(&task),
            "https://app.todoist.com/app/task/6qQhr9Qrg3v2QpVR"
        );
    }

    #[test]
    fn keeps_api_url_when_present() {
        let task = test_task("task-id", "https://example.test/task");

        assert_eq!(task_browser_url(&task), "https://example.test/task");
    }

    #[test]
    fn keyboard_shortcuts_ignore_case_and_support_cyrillic_layout() {
        assert!(key_matches(
            &KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
            'o'
        ));
        assert!(key_matches(
            &KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT),
            'o'
        ));
        assert!(key_matches(
            &KeyEvent::new(KeyCode::Char('щ'), KeyModifiers::NONE),
            'o'
        ));
        assert!(key_matches(
            &KeyEvent::new(KeyCode::Char('Щ'), KeyModifiers::SHIFT),
            'o'
        ));
    }

    #[test]
    fn ctrl_c_quits_instead_of_matching_complete_shortcut() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        assert!(is_quit_key(&ctrl_c));
        assert!(!key_matches(&ctrl_c, 'c'));
    }

    #[test]
    fn parses_singular_and_plural_theme_commands() {
        let set = Args::try_parse_from(["gtd", "theme", "ocean"]).unwrap();
        let list = Args::try_parse_from(["gtd", "themes"]).unwrap();

        assert!(matches!(
            set.command,
            Some(Command::Theme { name }) if name == "ocean"
        ));
        assert!(matches!(list.command, Some(Command::Themes)));
    }

    #[test]
    fn separates_new_projects_and_sections_from_preceding_tasks() {
        let projects = vec![
            Project {
                id: "a".to_string(),
                name: "Alpha".to_string(),
            },
            Project {
                id: "b".to_string(),
                name: "Beta".to_string(),
            },
        ];
        let sections = vec![
            Section {
                id: "one".to_string(),
                name: "One".to_string(),
                order: 1,
            },
            Section {
                id: "two".to_string(),
                name: "Two".to_string(),
                order: 2,
            },
        ];
        let mut alpha_one = test_task("1", "");
        alpha_one.project_id = "a".to_string();
        alpha_one.section_id = Some("one".to_string());
        let mut alpha_two = test_task("2", "");
        alpha_two.project_id = "a".to_string();
        alpha_two.section_id = Some("two".to_string());
        let mut beta = test_task("3", "");
        beta.project_id = "b".to_string();

        let app = App::new(
            reqwest::Client::new(),
            String::new(),
            TaskFilter::default(),
            projects,
            sections,
            vec![alpha_one, alpha_two, beta],
            theme::get("classic").unwrap(),
        );

        assert!(matches!(app.entries[0], ListEntry::ProjectHeader(_)));
        assert!(matches!(app.entries[1], ListEntry::SectionHeader(_)));
        assert!(matches!(app.entries[2], ListEntry::Task(_)));
        assert!(matches!(app.entries[3], ListEntry::Spacer));
        assert!(matches!(app.entries[4], ListEntry::SectionHeader(_)));
        assert!(matches!(app.entries[5], ListEntry::Task(_)));
        assert!(matches!(app.entries[6], ListEntry::Spacer));
        assert!(matches!(app.entries[7], ListEntry::ProjectHeader(_)));
    }

    #[test]
    fn pins_only_group_headers_that_have_scrolled_away() {
        let item = TaskItem {
            task: test_task("1", ""),
            project_name: "Work".to_string(),
            section_name: "Latenode".to_string(),
            section_order: 1,
        };
        let entries = vec![
            ListEntry::ProjectHeader("Work".to_string()),
            ListEntry::SectionHeader("Latenode".to_string()),
            ListEntry::Task(Box::new(item)),
        ];

        assert_eq!(pinned_group_context(&entries, 0, 3), None);
        assert_eq!(
            pinned_group_context(&entries, 1, 2),
            Some(PinnedContext {
                project: Some("Work"),
                section: None,
            })
        );
        assert_eq!(
            pinned_group_context(&entries, 2, 1),
            Some(PinnedContext {
                project: Some("Work"),
                section: Some("Latenode"),
            })
        );
    }

    #[test]
    fn selection_stops_at_first_and_last_task() {
        assert_eq!(bounded_selection(0, 5, -1), 0);
        assert_eq!(bounded_selection(4, 5, 1), 4);
        assert_eq!(bounded_selection(2, 5, -10), 0);
        assert_eq!(bounded_selection(2, 5, 10), 4);
    }

    #[test]
    fn upward_navigation_keeps_the_viewport_until_cursor_reaches_its_padding() {
        let projects = vec![Project {
            id: "project".to_string(),
            name: "Work".to_string(),
        }];
        let tasks = (0..30)
            .map(|index| {
                let mut task = test_task(&index.to_string(), "");
                task.order = index;
                task
            })
            .collect();
        let mut app = App::new(
            reqwest::Client::new(),
            String::new(),
            TaskFilter::default(),
            projects,
            Vec::new(),
            tasks,
            theme::get("classic").unwrap(),
        );
        app.selected = app.selectable.len() - 1;
        let backend = ratatui::backend::TestBackend::new(60, 12);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| {
                let area = frame.area();
                draw_task_list(frame, &mut app, area);
            })
            .unwrap();
        let bottom_offset = app.list_offset;
        app.move_selection(-1);
        terminal
            .draw(|frame| {
                let area = frame.area();
                draw_task_list(frame, &mut app, area);
            })
            .unwrap();

        assert!(bottom_offset > 0);
        assert_eq!(app.list_offset, bottom_offset);
    }

    #[test]
    fn truncates_long_group_names_to_the_available_display_width() {
        let truncated = truncate_display_width("Try it: Capture → Clarify → Complete", 20);

        assert_eq!(UnicodeWidthStr::width(truncated.as_str()), 20);
        assert!(truncated.ends_with("..."));
    }

    fn test_task(id: &str, url: &str) -> Task {
        Task {
            id: id.to_string(),
            content: "Task".to_string(),
            description: String::new(),
            added_at: "2026-08-22T09:30:00Z".to_string(),
            project_id: "project".to_string(),
            section_id: None,
            labels: Vec::new(),
            priority: 1,
            due: None,
            url: url.to_string(),
            comment_count: 0,
            order: 0,
        }
    }
}
