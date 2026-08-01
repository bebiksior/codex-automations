use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use chrono::{Duration, Timelike, Utc};
use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    state: PathBuf,
    project: PathBuf,
    codex: PathBuf,
    capture: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let project = temp.path().join("project");
        let codex = temp.path().join("codex");
        let capture = temp.path().join("capture");
        fs::create_dir(&project).unwrap();
        fs::write(
            &codex,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$FAKE_CODEX_CAPTURE.args"
if [ -n "${FAKE_CODEX_STDIN_DELAY:-}" ]; then
  sleep "$FAKE_CODEX_STDIN_DELAY"
fi
cat > "$FAKE_CODEX_CAPTURE.prompt"
if [ -n "${FAKE_CODEX_SLEEP:-}" ]; then
  sleep "$FAKE_CODEX_SLEEP"
fi
printf '%s\n' '{"type":"thread.started","thread_id":"fake"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"fake-item","type":"agent_message","text":"fake final response"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
printf '%s\n' 'fake progress' >&2
"#,
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            temp,
            state,
            project,
            codex,
            capture,
        }
    }

    fn command(&self) -> Command {
        let path = env::var_os("PATH").unwrap_or_default();
        let path = env::join_paths(
            std::iter::once(self.temp.path().to_path_buf()).chain(env::split_paths(&path)),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_codex-automations"));
        command
            .env("CODEX_AUTOMATIONS_HOME", &self.state)
            .env("CODEX_AUTOMATIONS_NO_SYSTEMD", "1")
            .env("CODEX_HOME", self.temp.path().join("codex-home"))
            .env("FAKE_CODEX_CAPTURE", &self.capture)
            .env("PATH", path);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        let output = self.command().args(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "command {:?} failed\nstdout:\n{}\nstderr:\n{}",
            arguments,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn add(&self, name: &str, extra: &[&str]) -> Value {
        let mut arguments = vec![
            "--json",
            "add",
            "--name",
            name,
            "--prompt",
            "Inspect safely",
            "--rrule",
            "FREQ=DAILY;BYHOUR=9;BYMINUTE=0",
            "--timezone",
            "Europe/Warsaw",
            "--project",
            self.project.to_str().unwrap(),
            "--codex",
            self.codex.to_str().unwrap(),
            "--sandbox",
            "read-only",
        ];
        arguments.extend_from_slice(extra);
        serde_json::from_slice(&self.run(&arguments).stdout).unwrap()
    }
}

#[test]
fn crud_manual_run_history_and_logs_use_only_fake_codex() {
    let fixture = Fixture::new();
    let task = fixture.add("daily review", &[]);
    let id = task["id"].as_str().unwrap();

    let units = fixture.state.join("systemd-user");
    assert!(units.join("codex-automations.timer").is_file());
    assert_eq!(
        fs::metadata(&fixture.state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let task_file = fixture.state.join("tasks").join(format!("{id}.json"));
    assert_eq!(
        fs::metadata(task_file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let run: Value = serde_json::from_slice(&fixture.run(&["--json", "run", id]).stdout).unwrap();
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["final_message"], "fake final response");

    let arguments = fs::read_to_string(fixture.capture.with_extension("args")).unwrap();
    assert!(arguments.lines().any(|line| line == "exec"));
    assert!(arguments.lines().any(|line| line == "--ephemeral"));
    assert!(
        arguments
            .lines()
            .any(|line| line == "approval_policy=\"never\"")
    );
    assert!(!arguments.contains("Inspect safely"));
    assert_eq!(
        fs::read_to_string(fixture.capture.with_extension("prompt")).unwrap(),
        "Inspect safely\n"
    );

    let history: Value =
        serde_json::from_slice(&fixture.run(&["--json", "history", id]).stdout).unwrap();
    assert_eq!(history.as_array().unwrap().len(), 1);
    let run_id = run["run_id"].as_str().unwrap();
    let logs: Value =
        serde_json::from_slice(&fixture.run(&["--json", "logs", id, run_id]).stdout).unwrap();
    assert!(
        logs["events_jsonl"]
            .as_str()
            .unwrap()
            .contains("fake final response")
    );
    assert!(logs["stderr"].as_str().unwrap().contains("fake progress"));

    fixture.run(&["pause", id]);
    let paused: Value =
        serde_json::from_slice(&fixture.run(&["--json", "show", id]).stdout).unwrap();
    assert_eq!(paused["status"], "paused");
    fixture.run(&["resume", id]);
    fixture.run(&["update", id, "--timeout", "120", "--model", "example-model"]);
    fixture.run(&["delete", id]);
    assert!(!units.join("codex-automations.timer").exists());
    assert!(fixture.state.join("runs").join(id).is_dir());
}

#[test]
fn isolated_execution_creates_a_detached_git_worktree() {
    let fixture = Fixture::new();
    git(&fixture.project, &["init"]);
    fs::write(fixture.project.join("README.md"), "fixture\n").unwrap();
    git(&fixture.project, &["add", "README.md"]);
    git(
        &fixture.project,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "fixture",
        ],
    );

    let task = fixture.add("isolated", &["--execution", "worktree"]);
    let id = task["id"].as_str().unwrap();
    let run: Value = serde_json::from_slice(&fixture.run(&["--json", "run", id]).stdout).unwrap();
    assert_eq!(run["status"], "succeeded");
    let worktree = Path::new(run["worktree"].as_str().unwrap());
    assert!(worktree.join(".git").is_file());
    assert!(worktree.join("README.md").is_file());
}

#[test]
fn tick_evaluates_rrule_and_dispatches_scheduled_run_to_fake_codex() {
    let fixture = Fixture::new();
    let now = Utc::now()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let start = now.to_rfc3339();
    let task: Value = serde_json::from_slice(
        &fixture
            .run(&[
                "--json",
                "add",
                "--name",
                "minute task",
                "--prompt",
                "Scheduled fake prompt",
                "--rrule",
                "FREQ=MINUTELY;COUNT=5",
                "--timezone",
                "UTC",
                "--start",
                &start,
                "--project",
                fixture.project.to_str().unwrap(),
                "--codex",
                fixture.codex.to_str().unwrap(),
            ])
            .stdout,
    )
    .unwrap();
    let id = task["id"].as_str().unwrap();
    let task_path = fixture.state.join("tasks").join(format!("{id}.json"));
    let mut stored: Value = serde_json::from_slice(&fs::read(&task_path).unwrap()).unwrap();
    stored["last_evaluated_at"] = Value::String((now - Duration::minutes(2)).to_rfc3339());
    fs::write(&task_path, serde_json::to_vec_pretty(&stored).unwrap()).unwrap();

    fixture.run(&["__tick"]);
    let history: Value =
        serde_json::from_slice(&fixture.run(&["--json", "history", id]).stdout).unwrap();
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["source"], "scheduled");
    assert_eq!(history[0]["status"], "succeeded");
}

#[test]
fn overlap_skip_records_a_skipped_run() {
    let fixture = Fixture::new();
    let task = fixture.add("overlap", &["--timeout", "30"]);
    let id = task["id"].as_str().unwrap().to_owned();
    let mut first = fixture.command();
    let mut child = first
        .env("FAKE_CODEX_SLEEP", "2")
        .args(["--json", "run", &id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..50 {
        if fixture.capture.with_extension("prompt").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(fixture.capture.with_extension("prompt").exists());

    let second: Value =
        serde_json::from_slice(&fixture.run(&["--json", "run", &id]).stdout).unwrap();
    assert_eq!(second["status"], "skipped_overlap");
    assert!(child.wait().unwrap().success());
    let history: Value =
        serde_json::from_slice(&fixture.run(&["--json", "history", &id]).stdout).unwrap();
    assert_eq!(history.as_array().unwrap().len(), 2);
}

#[test]
fn timeout_terminates_fake_codex_and_returns_nonzero() {
    let fixture = Fixture::new();
    let task = fixture.add("timeout", &["--timeout", "1"]);
    let id = task["id"].as_str().unwrap();
    let output = fixture
        .command()
        .env("FAKE_CODEX_SLEEP", "30")
        .args(["--json", "run", id])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let run: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(run["status"], "timed_out");
}

#[test]
fn timeout_includes_prompt_delivery() {
    let fixture = Fixture::new();
    let prompt = fixture.temp.path().join("large-prompt.txt");
    fs::write(&prompt, "x".repeat(256 * 1024)).unwrap();
    let task: Value = serde_json::from_slice(
        &fixture
            .run(&[
                "--json",
                "add",
                "--name",
                "blocked stdin",
                "--prompt-file",
                prompt.to_str().unwrap(),
                "--rrule",
                "FREQ=DAILY",
                "--timezone",
                "UTC",
                "--project",
                fixture.project.to_str().unwrap(),
                "--codex",
                fixture.codex.to_str().unwrap(),
                "--timeout",
                "1",
            ])
            .stdout,
    )
    .unwrap();
    let id = task["id"].as_str().unwrap();

    let output = fixture
        .command()
        .env("FAKE_CODEX_STDIN_DELAY", "30")
        .args(["--json", "run", id])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let run: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(run["status"], "timed_out");
}

#[test]
fn setup_installs_the_bundled_global_skill_and_is_idempotent() {
    let fixture = Fixture::new();
    let first: Value =
        serde_json::from_slice(&fixture.run(&["setup", "--yes", "--json"]).stdout).unwrap();
    assert_eq!(first["scheduler"], "enabled");
    assert_eq!(first["codex_authenticated"], true);
    assert_eq!(first["skill"], "installed");
    assert_eq!(first["restart_codex"], true);
    let skill_path = Path::new(first["skill_path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(skill_path.join("SKILL.md")).unwrap(),
        include_str!("../bundled-skill/codex-automations/SKILL.md")
    );
    assert_eq!(
        fs::read_to_string(skill_path.join("agents/openai.yaml")).unwrap(),
        include_str!("../bundled-skill/codex-automations/agents/openai.yaml")
    );
    assert!(
        fixture
            .state
            .join("systemd-user/codex-automations.timer")
            .is_file()
    );

    let second: Value =
        serde_json::from_slice(&fixture.run(&["setup", "--yes", "--json"]).stdout).unwrap();
    assert_eq!(second["skill"], "already_current");
    assert_eq!(second["restart_codex"], false);

    fs::write(skill_path.join("SKILL.md"), "customized\n").unwrap();
    let guarded = fixture
        .command()
        .args(["setup", "--install-skill", "--json"])
        .output()
        .unwrap();
    assert!(!guarded.status.success());
    assert_eq!(
        fs::read_to_string(skill_path.join("SKILL.md")).unwrap(),
        "customized\n"
    );
    let updated: Value =
        serde_json::from_slice(&fixture.run(&["setup", "--force-skill", "--json"]).stdout).unwrap();
    assert_eq!(updated["skill"], "updated");
}

#[test]
fn noninteractive_setup_requires_an_explicit_skill_choice() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .args(["setup", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("pass --install-skill, --no-skill, or --yes")
    );
    assert!(!fixture.state.join("systemd-user").exists());

    let report: Value =
        serde_json::from_slice(&fixture.run(&["setup", "--no-skill", "--json"]).stdout).unwrap();
    assert_eq!(report["skill"], "skipped");
    assert!(report["skill_path"].is_null());
}

fn git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
}
