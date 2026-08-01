use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde_json::Value;
use uuid::Uuid;

use crate::model::{ExecutionMode, OverlapPolicy, RunRecord, RunSource, RunStatus, Task};
use crate::schedule;
use crate::store::{Store, create_secure_file, secure_dir};
use crate::systemd;

const POLL_INTERVAL: StdDuration = StdDuration::from_millis(200);
const TERMINATION_GRACE: StdDuration = StdDuration::from_secs(5);

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            kill_process_group(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

pub fn tick(store: &Store) -> Result<()> {
    let now = Utc::now();
    let tasks = store.list_tasks()?;
    let mut failures = 0_u32;
    for listed in tasks {
        if let Err(error) = tick_task(store, listed.id, now) {
            failures += 1;
            eprintln!("task {} schedule evaluation failed: {error:#}", listed.id);
        }
    }
    if failures > 0 {
        bail!("{failures} task schedule(s) could not be evaluated");
    }
    Ok(())
}

fn tick_task(store: &Store, task_id: Uuid, now: DateTime<Utc>) -> Result<()> {
    let task_lock = store.task_lock(task_id)?;
    let mut task = store.load_task(task_id)?;
    if task.paused {
        return Ok(());
    }
    let due = schedule::due_occurrences(&task, now)?;
    task.last_evaluated_at = now;
    task.updated_at = now;
    store.save_task(&task)?;
    drop(task_lock);

    for scheduled_for in due {
        if let Err(error) = systemd::dispatch(store, task.id, scheduled_for) {
            record_dispatch_failure(store, task.id, scheduled_for, &error)?;
        }
    }
    Ok(())
}

fn record_dispatch_failure(
    store: &Store,
    task_id: Uuid,
    scheduled_for: DateTime<Utc>,
    error: &anyhow::Error,
) -> Result<()> {
    let mut record = RunRecord::new(task_id, RunSource::Scheduled, Some(scheduled_for));
    record.status = RunStatus::DispatchFailed;
    record.finished_at = Some(Utc::now());
    record.error = Some(format!("{error:#}"));
    store.prepare_run(&record)?;
    Ok(())
}

pub fn execute(
    store: &Store,
    task: &Task,
    source: RunSource,
    scheduled_for: Option<DateTime<Utc>>,
) -> Result<RunRecord> {
    store.ensure_layout()?;
    let mut record = RunRecord::new(task.id, source, scheduled_for);
    let run_lock = acquire_run_lock(store, task, &mut record)?;
    if record.status == RunStatus::SkippedOverlap {
        store.prepare_run(&record)?;
        return Ok(record);
    }

    let run_dir = store.prepare_run(&record)?;
    let outcome = execute_inner(store, task, &run_dir, &mut record);
    if let Err(error) = outcome {
        record.status = RunStatus::Failed;
        record.finished_at = Some(Utc::now());
        record.error = Some(format!("{error:#}"));
    }
    store.save_run(&record)?;
    drop(run_lock);
    Ok(record)
}

fn acquire_run_lock(store: &Store, task: &Task, record: &mut RunRecord) -> Result<Option<File>> {
    if task.overlap == OverlapPolicy::Allow {
        return Ok(None);
    }
    let file = store.open_run_lock(task.id)?;
    match task.overlap {
        OverlapPolicy::Skip => match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                record.status = RunStatus::SkippedOverlap;
                record.finished_at = Some(Utc::now());
                record.error = Some("another run of this task is active".to_owned());
                Ok(None)
            }
            Err(error) => Err(error).context("cannot acquire task run lock"),
        },
        OverlapPolicy::Wait => {
            file.lock_exclusive()
                .context("cannot wait for task run lock")?;
            Ok(Some(file))
        }
        OverlapPolicy::Allow => unreachable!(),
    }
}

fn execute_inner(store: &Store, task: &Task, run_dir: &Path, record: &mut RunRecord) -> Result<()> {
    let (working_directory, worktree) = prepare_working_directory(store, task, record.run_id)?;
    record.working_directory = Some(working_directory.clone());
    record.worktree = worktree;

    let events_path = run_dir.join("events.jsonl");
    let stderr_path = run_dir.join("stderr.log");
    record.events_path = Some(events_path.clone());
    record.stderr_path = Some(stderr_path.clone());
    store.save_run(record)?;

    let stdout = create_secure_file(&events_path)?;
    let stderr = create_secure_file(&stderr_path)?;
    let mut command = codex_command(task, &working_directory);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .process_group(0);

    let child = command
        .spawn()
        .with_context(|| format!("cannot start Codex at {}", task.codex_path.display()))?;
    let mut child = ChildGuard::new(child);
    let mut stdin = child
        .child_mut()
        .stdin
        .take()
        .context("Codex stdin was not available")?;
    let prompt = task.prompt.clone();
    let prompt_writer = thread::Builder::new()
        .name("codex-prompt-writer".to_owned())
        .spawn(move || -> io::Result<()> {
            stdin.write_all(prompt.as_bytes())?;
            stdin.write_all(b"\n")
        })
        .context("cannot start the Codex prompt writer")?;

    let wait_result = wait_with_timeout(child.child_mut(), task.timeout_seconds);
    if wait_result.is_err() {
        kill_process_group(child.child_mut());
        let _ = child.child_mut().wait();
    }
    let prompt_result = prompt_writer
        .join()
        .map_err(|_| anyhow!("Codex prompt writer panicked"))?;
    let (status, timed_out) = wait_result?;
    if !timed_out {
        prompt_result.context("cannot send the prompt to Codex")?;
    }
    record.finished_at = Some(Utc::now());
    record.exit_code = status.code();
    record.final_message = final_agent_message(&events_path)?;
    record.status = if timed_out {
        RunStatus::TimedOut
    } else if status.success() {
        RunStatus::Succeeded
    } else {
        RunStatus::Failed
    };
    if timed_out {
        record.error = Some(format!("run exceeded {} seconds", task.timeout_seconds));
    } else if !status.success() {
        record.error = Some(format!("Codex exited with {status}"));
    }
    Ok(())
}

fn codex_command(task: &Task, working_directory: &Path) -> Command {
    let mut command = Command::new(&task.codex_path);
    command
        .arg("exec")
        .arg("--json")
        .arg("--ephemeral")
        .arg("--color=never")
        .arg("-C")
        .arg(working_directory)
        .arg("-c")
        .arg("approval_policy=\"never\"");
    if let Some(model) = &task.model {
        command.arg("--model").arg(model);
    }
    if let Some(reasoning) = task.reasoning {
        command
            .arg("-c")
            .arg(format!("model_reasoning_effort=\"{reasoning}\""));
    }
    if let Some(sandbox) = task.sandbox {
        command.arg("--sandbox").arg(sandbox.to_string());
    }
    if task.network {
        command
            .arg("-c")
            .arg("sandbox_workspace_write.network_access=true");
    }
    command.arg("-");
    command
}

fn wait_with_timeout(child: &mut Child, seconds: u64) -> Result<(ExitStatus, bool)> {
    let deadline = Instant::now()
        .checked_add(StdDuration::from_secs(seconds))
        .context("run timeout is outside the supported range")?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, false));
        }
        if Instant::now() >= deadline {
            terminate_process_group(child);
            let grace_deadline = Instant::now() + TERMINATION_GRACE;
            while Instant::now() < grace_deadline {
                if let Some(status) = child.try_wait()? {
                    return Ok((status, true));
                }
                thread::sleep(POLL_INTERVAL);
            }
            kill_process_group(child);
            return Ok((child.wait()?, true));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn terminate_process_group(child: &mut Child) {
    let group = format!("-{}", child.id());
    if !Command::new("/bin/kill")
        .args(["-TERM", &group])
        .status()
        .is_ok_and(|status| status.success())
    {
        let _ = child.kill();
    }
}

fn kill_process_group(child: &mut Child) {
    let group = format!("-{}", child.id());
    if !Command::new("/bin/kill")
        .args(["-KILL", &group])
        .status()
        .is_ok_and(|status| status.success())
    {
        let _ = child.kill();
    }
}

fn prepare_working_directory(
    store: &Store,
    task: &Task,
    run_id: Uuid,
) -> Result<(PathBuf, Option<PathBuf>)> {
    if task.execution == ExecutionMode::Project {
        if !task.project.is_dir() {
            bail!(
                "project directory {} is unavailable",
                task.project.display()
            );
        }
        return Ok((task.project.clone(), None));
    }

    let repository = git_output(&task.project, ["rev-parse", "--show-toplevel"])?;
    let repository = fs::canonicalize(repository.trim())
        .context("cannot canonicalize the Git repository root")?;
    let relative = task.project.strip_prefix(&repository).with_context(|| {
        format!(
            "project {} is not inside repository {}",
            task.project.display(),
            repository.display()
        )
    })?;
    let worktree = store
        .worktrees_dir
        .join(task.id.to_string())
        .join(run_id.to_string());
    secure_dir(worktree.parent().context("worktree path has no parent")?)?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&repository)
        .args(["worktree", "add", "--detach"])
        .arg(&worktree)
        .arg("HEAD")
        .output()
        .context("cannot create isolated Git worktree")?;
    if !output.status.success() {
        bail!(
            "git worktree add exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok((worktree.join(relative), Some(worktree)))
}

pub fn verify_worktree_project(project: &Path) -> Result<()> {
    git_output(project, ["rev-parse", "--is-inside-work-tree"])
        .context("worktree execution requires a Git repository")?;
    Ok(())
}

fn git_output<const N: usize>(directory: &Path, arguments: [&str; N]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .context("cannot invoke git")?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        bail!("git exited with {}: {}", output.status, message.trim());
    }
    String::from_utf8(output.stdout).context("git returned non-UTF-8 output")
}

fn final_agent_message(path: &Path) -> Result<Option<String>> {
    let file = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut result = None;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("item.completed") {
            continue;
        }
        let item = &event["item"];
        if item.get("type").and_then(Value::as_str) == Some("agent_message") {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                result = Some(text.to_owned());
            }
        }
    }
    Ok(result)
}

pub fn parse_scheduled_for(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| anyhow!("invalid scheduled time `{value}`: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        ExecutionMode, MissedRunPolicy, OverlapPolicy, SandboxMode, TASK_SCHEMA_VERSION,
    };
    use chrono::TimeZone;

    #[test]
    fn extracts_last_agent_message() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"one\"}}\n",
                "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"two\"}}\n"
            ),
        )
        .unwrap();
        assert_eq!(final_agent_message(&path).unwrap().as_deref(), Some("two"));
    }

    #[test]
    fn codex_invocation_is_noninteractive_and_reads_stdin() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let task = Task {
            schema_version: TASK_SCHEMA_VERSION,
            id: Uuid::nil(),
            name: "test".into(),
            prompt: "secret prompt".into(),
            rrule: "FREQ=DAILY".into(),
            timezone: "UTC".into(),
            dtstart: "20260101T000000".into(),
            project: PathBuf::from("/tmp"),
            execution: ExecutionMode::Project,
            codex_path: PathBuf::from("/fake/codex"),
            model: Some("example-model".into()),
            reasoning: None,
            sandbox: Some(SandboxMode::ReadOnly),
            network: false,
            overlap: OverlapPolicy::Skip,
            missed: MissedRunPolicy::RunOnce,
            timeout_seconds: 60,
            paused: false,
            created_at: now,
            updated_at: now,
            last_evaluated_at: now,
        };
        let command = codex_command(&task, Path::new("/tmp"));
        let arguments: Vec<_> = command
            .get_args()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        assert!(arguments.contains(&"exec".to_owned()));
        assert!(arguments.contains(&"--ephemeral".to_owned()));
        assert!(arguments.contains(&"approval_policy=\"never\"".to_owned()));
        assert_eq!(arguments.last().map(String::as_str), Some("-"));
        assert!(
            !arguments
                .iter()
                .any(|value| value.contains("secret prompt"))
        );
    }

    #[test]
    fn child_guard_terminates_an_unreaped_process() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let child = command.spawn().unwrap();
        let process_id = child.id().to_string();

        drop(ChildGuard::new(child));

        let status = Command::new("/bin/kill")
            .args(["-0", &process_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
    }
}
