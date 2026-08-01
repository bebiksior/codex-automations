use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::model::{
    ExecutionMode, MissedRunPolicy, OverlapPolicy, ReasoningEffort, RunRecord, RunSource,
    SandboxMode, TASK_SCHEMA_VERSION, Task,
};
use crate::store::Store;
use crate::{runner, schedule, setup, systemd};

const DEFAULT_TIMEOUT_SECONDS: u64 = 3_600;
const MAX_TIMEOUT_SECONDS: u64 = 7 * 24 * 3_600;
const MAX_PROMPT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(
    name = "codex-automations",
    version,
    about = "Run local Codex tasks on RFC 5545 schedules with systemd user timers"
)]
struct Cli {
    /// Emit one JSON value instead of human-readable output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a scheduled task.
    Add(AddArgs),
    /// List tasks.
    List,
    /// Show a task.
    Show(SelectorArgs),
    /// Update a task.
    Update(UpdateArgs),
    /// Pause scheduled runs.
    Pause(SelectorArgs),
    /// Resume scheduled runs without catching up the paused interval.
    Resume(SelectorArgs),
    /// Delete a task while retaining its run history and worktrees.
    Delete(SelectorArgs),
    /// Run a task immediately and wait for completion.
    Run(SelectorArgs),
    /// Show recent run history.
    History(HistoryArgs),
    /// Print captured output for one run (the newest by default).
    Logs(LogsArgs),
    /// Reinstall and enable the scheduler unit files.
    Sync,
    /// Configure the scheduler and optionally install the global Codex skill.
    Setup(SetupArgs),
    #[command(name = "__tick", hide = true)]
    Tick,
    #[command(name = "__run", hide = true)]
    InternalRun(InternalRunArgs),
}

#[derive(Debug, Args)]
struct SelectorArgs {
    /// Task UUID, unique UUID prefix, or exact name.
    task: String,
}

#[derive(Debug, Args)]
#[command(group(
    clap::ArgGroup::new("prompt_source")
        .required(true)
        .args(["prompt", "prompt_file"])
))]
struct AddArgs {
    #[arg(long)]
    name: String,
    /// Inline prompt. Prefer --prompt-file to keep it out of shell history.
    #[arg(long)]
    prompt: Option<String>,
    #[arg(long, value_name = "PATH")]
    prompt_file: Option<PathBuf>,
    /// RFC 5545 recurrence rule, with or without the RRULE: prefix.
    #[arg(long)]
    rrule: String,
    /// IANA timezone, for example Europe/Warsaw.
    #[arg(long)]
    timezone: Option<String>,
    /// RFC 3339 or local YYYY-MM-DDTHH:MM[:SS] DTSTART.
    #[arg(long)]
    start: Option<String>,
    /// Local project directory (defaults to the current directory).
    #[arg(long)]
    project: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t)]
    execution: ExecutionMode,
    /// Codex executable. Resolved to an absolute path when the task is created.
    #[arg(long)]
    codex: Option<PathBuf>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long, value_enum)]
    reasoning: Option<ReasoningEffort>,
    #[arg(long, value_enum)]
    sandbox: Option<SandboxMode>,
    /// Allow command network access in workspace-write mode.
    #[arg(long)]
    network: bool,
    #[arg(long, value_enum, default_value_t)]
    overlap: OverlapPolicy,
    #[arg(long, value_enum, default_value_t)]
    missed: MissedRunPolicy,
    #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECONDS)]
    timeout: u64,
    /// Create the task paused.
    #[arg(long)]
    paused: bool,
}

#[derive(Debug, Args)]
struct UpdateArgs {
    task: String,
    #[arg(long)]
    name: Option<String>,
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,
    #[arg(long, value_name = "PATH")]
    prompt_file: Option<PathBuf>,
    #[arg(long)]
    rrule: Option<String>,
    #[arg(long)]
    timezone: Option<String>,
    #[arg(long)]
    start: Option<String>,
    #[arg(long)]
    project: Option<PathBuf>,
    #[arg(long, value_enum)]
    execution: Option<ExecutionMode>,
    #[arg(long)]
    codex: Option<PathBuf>,
    /// Model slug, or "default" to inherit Codex configuration.
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort, or "default".
    #[arg(long)]
    reasoning: Option<String>,
    /// Sandbox mode, or "default".
    #[arg(long)]
    sandbox: Option<String>,
    /// Set command network access explicitly.
    #[arg(long)]
    network: Option<bool>,
    #[arg(long, value_enum)]
    overlap: Option<OverlapPolicy>,
    #[arg(long, value_enum)]
    missed: Option<MissedRunPolicy>,
    #[arg(long)]
    timeout: Option<u64>,
}

#[derive(Debug, Args)]
struct HistoryArgs {
    task: String,
    #[arg(long, default_value_t = 20)]
    limit: usize,
}

#[derive(Debug, Args)]
struct LogsArgs {
    task: String,
    run: Option<Uuid>,
    /// Print stderr in addition to the JSONL Codex event stream.
    #[arg(long)]
    stderr: bool,
}

#[derive(Debug, Args)]
struct InternalRunArgs {
    task_id: Uuid,
    #[arg(long)]
    scheduled_for: String,
}

#[derive(Debug, Args)]
struct SetupArgs {
    /// Accept recommended choices, including skill installation and updates.
    #[arg(long, conflicts_with = "no_skill")]
    yes: bool,
    /// Install the bundled global Codex skill.
    #[arg(long, conflicts_with = "no_skill")]
    install_skill: bool,
    /// Do not install or change the global Codex skill.
    #[arg(long, conflicts_with_all = ["yes", "install_skill", "force_skill"])]
    no_skill: bool,
    /// Replace managed skill files when an existing copy differs.
    #[arg(long, conflicts_with = "no_skill")]
    force_skill: bool,
    /// Override CODEX_HOME for skill installation.
    #[arg(long, value_name = "PATH")]
    codex_home: Option<PathBuf>,
}

#[derive(Serialize)]
struct TaskView<'a> {
    #[serde(flatten)]
    task: &'a Task,
    status: &'static str,
    next_run: Option<DateTime<Utc>>,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::discover()?;
    match cli.command {
        Command::Add(args) => add(&store, args, cli.json),
        Command::List => list(&store, cli.json),
        Command::Show(args) => show(&store, &args.task, cli.json),
        Command::Update(args) => update(&store, args, cli.json),
        Command::Pause(args) => set_paused(&store, &args.task, true, cli.json),
        Command::Resume(args) => set_paused(&store, &args.task, false, cli.json),
        Command::Delete(args) => delete(&store, &args.task, cli.json),
        Command::Run(args) => manual_run(&store, &args.task, cli.json),
        Command::History(args) => history(&store, &args.task, args.limit, cli.json),
        Command::Logs(args) => logs(&store, &args, cli.json),
        Command::Sync => sync(&store, cli.json),
        Command::Setup(args) => setup_host(&store, args, cli.json),
        Command::Tick => runner::tick(&store),
        Command::InternalRun(args) => internal_run(&store, &args),
    }
}

fn add(store: &Store, args: AddArgs, json_output: bool) -> Result<()> {
    validate_name(&args.name)?;
    validate_timeout(args.timeout)?;
    let prompt = read_prompt(args.prompt, args.prompt_file.as_deref())?;
    let rrule = schedule::normalize_rrule(&args.rrule)?;
    let timezone = args.timezone.unwrap_or_else(system_timezone);
    let tz = schedule::parse_timezone(&timezone)?;
    let now = Utc::now();
    let dtstart = schedule::resolve_start(args.start.as_deref(), tz, now)?;
    schedule::validate_schedule(&rrule, &timezone, &dtstart)?;
    let project = canonical_project(args.project.as_deref())?;
    if args.execution == ExecutionMode::Worktree {
        runner::verify_worktree_project(&project)?;
    }
    validate_network(args.network, args.sandbox)?;
    let codex_path = resolve_executable(args.codex.as_deref().unwrap_or(Path::new("codex")))?;
    let model = args.model.map(validate_model).transpose()?;
    let task = Task {
        schema_version: TASK_SCHEMA_VERSION,
        id: Uuid::now_v7(),
        name: args.name,
        prompt,
        rrule,
        timezone,
        dtstart,
        project,
        execution: args.execution,
        codex_path,
        model,
        reasoning: args.reasoning,
        sandbox: args.sandbox,
        network: args.network,
        overlap: args.overlap,
        missed: args.missed,
        timeout_seconds: args.timeout,
        paused: args.paused,
        created_at: now,
        updated_at: now,
        last_evaluated_at: now,
    };
    store.save_task(&task)?;
    systemd::install_scheduler(store).context(
        "task was saved, but the timer could not be enabled; fix systemd and run `codex-automations sync`",
    )?;
    warn_dangerous(&task);
    emit_task(&task, json_output, "created")
}

fn list(store: &Store, json_output: bool) -> Result<()> {
    let tasks = store.list_tasks()?;
    let now = Utc::now();
    let views = task_views(&tasks, now)?;
    if json_output {
        print_json(&views)
    } else if views.is_empty() {
        println!("No tasks.");
        Ok(())
    } else {
        println!(
            "{:<10}  {:<24}  {:<9}  {:<10}  NEXT (UTC)",
            "ID", "NAME", "STATUS", "EXECUTION"
        );
        for view in views {
            println!(
                "{:<10}  {:<24}  {:<9}  {:<10}  {}",
                short_id(view.task.id),
                truncate(&view.task.name, 24),
                view.status,
                view.task.execution,
                view.next_run
                    .map_or_else(|| "-".to_owned(), |value| value.to_rfc3339())
            );
        }
        Ok(())
    }
}

fn show(store: &Store, selector: &str, json_output: bool) -> Result<()> {
    let task = store.resolve_task(selector)?;
    let next = schedule::next_after(&task, Utc::now())?;
    let status = task_status(&task, next);
    if json_output {
        print_json(&TaskView {
            task: &task,
            status,
            next_run: next,
        })
    } else {
        println!("ID:          {}", task.id);
        println!("Name:        {}", task.name);
        println!("Status:      {status}");
        println!("Schedule:    RRULE:{}", task.rrule);
        println!("Timezone:    {}", task.timezone);
        println!("DTSTART:     {}", task.dtstart);
        println!(
            "Next (UTC):  {}",
            next.map_or_else(|| "-".into(), |value| value.to_rfc3339())
        );
        println!("Project:     {}", task.project.display());
        println!("Execution:   {}", task.execution);
        println!("Codex:       {}", task.codex_path.display());
        println!(
            "Model:       {}",
            task.model.as_deref().unwrap_or("default")
        );
        println!(
            "Reasoning:   {}",
            task.reasoning
                .map_or_else(|| "default".into(), |value| value.to_string())
        );
        println!(
            "Sandbox:     {}",
            task.sandbox
                .map_or_else(|| "default".into(), |value| value.to_string())
        );
        println!("Network:     {}", task.network);
        println!("Overlap:     {}", task.overlap);
        println!("Missed:      {}", task.missed);
        println!("Timeout:     {}s", task.timeout_seconds);
        println!("Prompt:\n{}", task.prompt);
        Ok(())
    }
}

fn update(store: &Store, args: UpdateArgs, json_output: bool) -> Result<()> {
    let original = store.resolve_task(&args.task)?;
    let task_lock = store.task_lock(original.id)?;
    let mut task = store.load_task(original.id)?;
    let now = Utc::now();
    if let Some(name) = args.name {
        validate_name(&name)?;
        task.name = name;
    }
    if args.prompt.is_some() || args.prompt_file.is_some() {
        task.prompt = read_prompt(args.prompt, args.prompt_file.as_deref())?;
    }
    let schedule_changed = args.rrule.is_some() || args.timezone.is_some() || args.start.is_some();
    if let Some(rrule) = args.rrule {
        task.rrule = schedule::normalize_rrule(&rrule)?;
    }
    if let Some(timezone) = args.timezone {
        schedule::parse_timezone(&timezone)?;
        task.timezone = timezone;
    }
    if let Some(start) = args.start {
        let tz = schedule::parse_timezone(&task.timezone)?;
        task.dtstart = schedule::resolve_start(Some(&start), tz, now)?;
    }
    schedule::validate_schedule(&task.rrule, &task.timezone, &task.dtstart)?;
    if let Some(project) = args.project {
        task.project = canonical_project(Some(&project))?;
    }
    if let Some(execution) = args.execution {
        task.execution = execution;
    }
    if task.execution == ExecutionMode::Worktree {
        runner::verify_worktree_project(&task.project)?;
    }
    if let Some(codex) = args.codex {
        task.codex_path = resolve_executable(&codex)?;
    }
    if let Some(model) = args.model {
        task.model = if model == "default" {
            None
        } else {
            Some(validate_model(model)?)
        };
    }
    if let Some(reasoning) = args.reasoning {
        task.reasoning = if reasoning == "default" {
            None
        } else {
            Some(ReasoningEffort::from_str(&reasoning)?)
        };
    }
    if let Some(sandbox) = args.sandbox {
        task.sandbox = if sandbox == "default" {
            None
        } else {
            Some(SandboxMode::from_str(&sandbox)?)
        };
    }
    if let Some(network) = args.network {
        task.network = network;
    }
    if let Some(overlap) = args.overlap {
        task.overlap = overlap;
    }
    if let Some(missed) = args.missed {
        task.missed = missed;
    }
    if let Some(timeout) = args.timeout {
        validate_timeout(timeout)?;
        task.timeout_seconds = timeout;
    }
    validate_network(task.network, task.sandbox)?;
    if schedule_changed {
        task.last_evaluated_at = now;
    }
    task.updated_at = now;
    store.save_task(&task)?;
    drop(task_lock);
    warn_dangerous(&task);
    emit_task(&task, json_output, "updated")
}

fn set_paused(store: &Store, selector: &str, paused: bool, json_output: bool) -> Result<()> {
    let selected = store.resolve_task(selector)?;
    let task_lock = store.task_lock(selected.id)?;
    let mut task = store.load_task(selected.id)?;
    let now = Utc::now();
    task.paused = paused;
    task.last_evaluated_at = now;
    task.updated_at = now;
    store.save_task(&task)?;
    drop(task_lock);
    emit_task(
        &task,
        json_output,
        if paused { "paused" } else { "resumed" },
    )
}

fn delete(store: &Store, selector: &str, json_output: bool) -> Result<()> {
    let task = store.resolve_task(selector)?;
    let task_lock = store.task_lock(task.id)?;
    store.delete_task(task.id)?;
    drop(task_lock);
    if store.list_tasks()?.is_empty() {
        systemd::remove_scheduler(store)?;
    }
    if json_output {
        print_json(
            &json!({"deleted": task.id, "history_retained": true, "worktrees_retained": true}),
        )
    } else {
        println!(
            "Deleted {} ({}). Run history and worktrees were retained.",
            task.name, task.id
        );
        Ok(())
    }
}

fn manual_run(store: &Store, selector: &str, json_output: bool) -> Result<()> {
    let task = store.resolve_task(selector)?;
    let record = runner::execute(store, &task, RunSource::Manual, None)?;
    emit_run(&record, json_output)?;
    if matches!(
        record.status,
        crate::model::RunStatus::Failed | crate::model::RunStatus::TimedOut
    ) {
        bail!("run {} {}", record.run_id, record.status);
    }
    Ok(())
}

fn internal_run(store: &Store, args: &InternalRunArgs) -> Result<()> {
    let task = store.load_task(args.task_id)?;
    if task.paused {
        return Ok(());
    }
    let scheduled_for = runner::parse_scheduled_for(&args.scheduled_for)?;
    let record = runner::execute(store, &task, RunSource::Scheduled, Some(scheduled_for))?;
    if matches!(
        record.status,
        crate::model::RunStatus::Failed | crate::model::RunStatus::TimedOut
    ) {
        bail!("scheduled run {} {}", record.run_id, record.status);
    }
    Ok(())
}

fn history(store: &Store, selector: &str, limit: usize, json_output: bool) -> Result<()> {
    let task_id = resolve_task_id_for_history(store, selector)?;
    let records = store.history(task_id, limit)?;
    if json_output {
        print_json(&records)
    } else if records.is_empty() {
        println!("No runs.");
        Ok(())
    } else {
        println!(
            "{:<10}  {:<20}  {:<16}  {:<9}  FINISHED (UTC)",
            "RUN", "STARTED (UTC)", "STATUS", "SOURCE"
        );
        for record in records {
            println!(
                "{:<10}  {:<20}  {:<16}  {:<9}  {}",
                short_id(record.run_id),
                record.started_at.format("%Y-%m-%dT%H:%M:%SZ"),
                record.status,
                record.source,
                record
                    .finished_at
                    .map_or_else(|| "-".into(), |value| value.to_rfc3339())
            );
        }
        Ok(())
    }
}

fn logs(store: &Store, args: &LogsArgs, json_output: bool) -> Result<()> {
    let task_id = resolve_task_id_for_history(store, &args.task)?;
    let record = match args.run {
        Some(run_id) => store.load_run(task_id, run_id)?,
        None => store
            .history(task_id, 1)?
            .into_iter()
            .next()
            .context("task has no run history")?,
    };
    let events = read_optional(record.events_path.as_ref())?;
    let stderr = read_optional(record.stderr_path.as_ref())?;
    if json_output {
        print_json(&json!({"run": record, "events_jsonl": events, "stderr": stderr}))
    } else {
        if let Some(events) = events {
            print!("{events}");
        }
        if args.stderr {
            if let Some(stderr) = stderr {
                if !stderr.is_empty() {
                    eprintln!("--- stderr ---\n{stderr}");
                }
            }
        }
        io::stdout().flush()?;
        Ok(())
    }
}

fn sync(store: &Store, json_output: bool) -> Result<()> {
    systemd::install_scheduler(store)?;
    if json_output {
        print_json(&json!({"scheduler": "enabled"}))
    } else {
        println!("Scheduler installed and enabled.");
        Ok(())
    }
}

fn setup_host(store: &Store, args: SetupArgs, json_output: bool) -> Result<()> {
    let codex_path = resolve_executable(Path::new("codex"))
        .context("Codex CLI was not found; install and authenticate Codex, then rerun setup")?;
    let report = setup::perform(
        store,
        &setup::SetupOptions {
            yes: args.yes,
            install_skill: args.install_skill,
            no_skill: args.no_skill,
            force_skill: args.force_skill,
            codex_home: args.codex_home,
            codex_path,
        },
    )?;
    if json_output {
        print_json(&report)
    } else {
        println!("Setup complete.");
        println!("Codex:     {}", report.codex_path.display());
        println!("Auth:      ready");
        println!("Scheduler: {}", report.scheduler);
        match &report.skill_path {
            Some(path) => println!("Skill:     {} ({})", report.skill, path.display()),
            None => println!("Skill:     {}", report.skill),
        }
        if report.restart_codex {
            println!("Start a new Codex task so it discovers the global skill.");
        }
        Ok(())
    }
}

fn task_views(tasks: &[Task], now: DateTime<Utc>) -> Result<Vec<TaskView<'_>>> {
    tasks
        .iter()
        .map(|task| {
            let next = schedule::next_after(task, now)?;
            Ok(TaskView {
                task,
                status: task_status(task, next),
                next_run: next,
            })
        })
        .collect()
}

fn task_status(task: &Task, next: Option<DateTime<Utc>>) -> &'static str {
    if task.paused {
        "paused"
    } else if next.is_none() {
        "completed"
    } else {
        "active"
    }
}

fn emit_task(task: &Task, json_output: bool, verb: &str) -> Result<()> {
    if json_output {
        let next = schedule::next_after(task, Utc::now())?;
        print_json(&TaskView {
            task,
            status: task_status(task, next),
            next_run: next,
        })
    } else {
        println!("{} {} ({})", capitalize(verb), task.name, task.id);
        Ok(())
    }
}

fn emit_run(record: &RunRecord, json_output: bool) -> Result<()> {
    if json_output {
        print_json(record)
    } else {
        println!("Run {}: {}", record.run_id, record.status);
        if let Some(message) = &record.final_message {
            println!("\n{message}");
        }
        if let Some(error) = &record.error {
            eprintln!("{error}");
        }
        Ok(())
    }
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    serde_json::to_writer_pretty(io::stdout().lock(), value)?;
    println!();
    Ok(())
}

fn read_prompt(inline: Option<String>, file: Option<&Path>) -> Result<String> {
    let prompt = match (inline, file) {
        (Some(prompt), None) => prompt,
        (None, Some(path)) => fs::read_to_string(path)
            .with_context(|| format!("cannot read prompt file {}", path.display()))?,
        (None, None) => bail!("provide --prompt or --prompt-file"),
        (Some(_), Some(_)) => bail!("--prompt and --prompt-file are mutually exclusive"),
    };
    if prompt.trim().is_empty() {
        bail!("prompt cannot be empty");
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        bail!("prompt exceeds the {MAX_PROMPT_BYTES}-byte limit");
    }
    Ok(prompt)
}

fn canonical_project(project: Option<&Path>) -> Result<PathBuf> {
    let project = project.map_or_else(env::current_dir, |path| Ok(path.to_path_buf()))?;
    let project = fs::canonicalize(&project)
        .with_context(|| format!("cannot resolve project {}", project.display()))?;
    if !project.is_dir() {
        bail!("project {} is not a directory", project.display());
    }
    Ok(project)
}

fn resolve_executable(executable: &Path) -> Result<PathBuf> {
    let candidate = if executable.components().count() > 1 || executable.is_absolute() {
        executable.to_path_buf()
    } else {
        let path = env::var_os("PATH").context("PATH is not set")?;
        env::split_paths(&path)
            .map(|directory| directory.join(executable))
            .find(|candidate| candidate.is_file())
            .with_context(|| format!("cannot find `{}` in PATH", executable.display()))?
    };
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        env::current_dir()?.join(candidate)
    };
    let mode = fs::metadata(&resolved)
        .with_context(|| format!("cannot inspect executable {}", resolved.display()))?
        .permissions()
        .mode();
    if mode & 0o111 == 0 {
        bail!("{} is not executable", resolved.display());
    }
    Ok(resolved)
}

fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > 120 {
        bail!("name must contain 1 to 120 bytes");
    }
    if name.chars().any(char::is_control) {
        bail!("name cannot contain control characters");
    }
    Ok(())
}

fn validate_model(model: String) -> Result<String> {
    if model.is_empty() || model.len() > 128 || model.chars().any(char::is_whitespace) {
        bail!("model must contain 1 to 128 non-whitespace characters");
    }
    Ok(model)
}

fn validate_timeout(timeout: u64) -> Result<()> {
    if timeout == 0 || timeout > MAX_TIMEOUT_SECONDS {
        bail!("timeout must be between 1 and {MAX_TIMEOUT_SECONDS} seconds");
    }
    Ok(())
}

fn validate_network(network: bool, sandbox: Option<SandboxMode>) -> Result<()> {
    if network && sandbox != Some(SandboxMode::WorkspaceWrite) {
        bail!(
            "--network requires --sandbox workspace-write (full access already includes network)"
        );
    }
    Ok(())
}

fn system_timezone() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_owned())
}

fn warn_dangerous(task: &Task) {
    if task.sandbox == Some(SandboxMode::DangerFullAccess) {
        eprintln!("warning: this unattended task has danger-full-access to the host");
    }
}

fn resolve_task_id_for_history(store: &Store, selector: &str) -> Result<Uuid> {
    if let Ok(id) = Uuid::parse_str(selector) {
        if store.load_task(id).is_ok() || store.runs_dir.join(id.to_string()).is_dir() {
            return Ok(id);
        }
    }
    Ok(store.resolve_task(selector)?.id)
}

fn read_optional(path: Option<&PathBuf>) -> Result<Option<String>> {
    path.map(|path| {
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
    })
    .transpose()
}

fn short_id(id: Uuid) -> String {
    id.to_string()[..8].to_owned()
}

fn truncate(value: &str, width: usize) -> String {
    if value.chars().count() <= width {
        value.to_owned()
    } else {
        let mut result: String = value.chars().take(width.saturating_sub(1)).collect();
        result.push('…');
        result
    }
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

#[allow(dead_code)]
fn parse_stored_dtstart(value: &str) -> Result<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").context("invalid stored DTSTART")
}
