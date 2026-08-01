use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::model::{RUN_SCHEMA_VERSION, RunRecord, TASK_SCHEMA_VERSION, Task};

const MAX_STATE_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    pub tasks_dir: PathBuf,
    pub runs_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub unit_dir: PathBuf,
}

impl Store {
    pub fn discover() -> Result<Self> {
        if let Some(root) = env::var_os("CODEX_AUTOMATIONS_HOME") {
            let root = absolute(PathBuf::from(root))?;
            let unit_dir = env::var_os("CODEX_AUTOMATIONS_UNIT_DIR")
                .map_or_else(|| root.join("systemd-user"), PathBuf::from);
            return Ok(Self::under(root, unit_dir));
        }

        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set; set CODEX_AUTOMATIONS_HOME explicitly")?;
        let state_home =
            env::var_os("XDG_STATE_HOME").map_or_else(|| home.join(".local/state"), PathBuf::from);
        let config_home =
            env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        let root = absolute(state_home.join("codex-automations"))?;
        let unit_dir = env::var_os("CODEX_AUTOMATIONS_UNIT_DIR")
            .map_or_else(|| config_home.join("systemd/user"), PathBuf::from);
        Ok(Self::under(root, unit_dir))
    }

    fn under(root: PathBuf, unit_dir: PathBuf) -> Self {
        Self {
            tasks_dir: root.join("tasks"),
            runs_dir: root.join("runs"),
            locks_dir: root.join("locks"),
            worktrees_dir: root.join("worktrees"),
            root,
            unit_dir,
        }
    }

    pub fn ensure_layout(&self) -> Result<()> {
        for directory in [
            &self.root,
            &self.tasks_dir,
            &self.runs_dir,
            &self.locks_dir,
            &self.worktrees_dir,
        ] {
            secure_dir(directory)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn task_path(&self, id: Uuid) -> PathBuf {
        self.tasks_dir.join(format!("{id}.json"))
    }

    pub fn save_task(&self, task: &Task) -> Result<()> {
        self.ensure_layout()?;
        write_json_atomic(&self.task_path(task.id), task)
    }

    pub fn load_task(&self, id: Uuid) -> Result<Task> {
        let path = self.task_path(id);
        let task: Task = read_json(&path).with_context(|| format!("cannot load task {id}"))?;
        validate_task_record(&task, id, &path)?;
        Ok(task)
    }

    pub fn resolve_task(&self, selector: &str) -> Result<Task> {
        if let Ok(id) = Uuid::parse_str(selector) {
            return self.load_task(id);
        }
        let tasks = self.list_tasks()?;
        let matches: Vec<Task> = tasks
            .into_iter()
            .filter(|task| task.name == selector || task.id.to_string().starts_with(selector))
            .collect();
        match matches.as_slice() {
            [] => bail!("no task matches `{selector}`"),
            [task] => Ok(task.clone()),
            _ => bail!("task selector `{selector}` is ambiguous"),
        }
    }

    pub fn list_tasks(&self) -> Result<Vec<Task>> {
        self.ensure_layout()?;
        let mut tasks = Vec::new();
        for entry in fs::read_dir(&self.tasks_dir).context("cannot list tasks")? {
            let entry = entry?;
            let path = entry.path();
            if path.extension() != Some(OsStr::new("json")) {
                continue;
            }
            let id = parse_uuid_component(path.file_stem(), "task file", &path)?;
            let task: Task = read_json(&path)
                .with_context(|| format!("cannot read task file {}", path.display()))?;
            validate_task_record(&task, id, &path)?;
            tasks.push(task);
        }
        tasks.sort_by(|left, right| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
        Ok(tasks)
    }

    pub fn delete_task(&self, id: Uuid) -> Result<()> {
        let path = self.task_path(id);
        fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))
    }

    pub fn task_lock(&self, id: Uuid) -> Result<File> {
        self.ensure_layout()?;
        lock_file(&self.locks_dir.join(format!("{id}.task.lock")))
    }

    #[must_use]
    pub fn run_lock_path(&self, id: Uuid) -> PathBuf {
        self.locks_dir.join(format!("{id}.run.lock"))
    }

    pub fn open_run_lock(&self, id: Uuid) -> Result<File> {
        self.ensure_layout()?;
        open_lock_file(&self.run_lock_path(id))
    }

    #[must_use]
    pub fn run_dir(&self, task_id: Uuid, run_id: Uuid) -> PathBuf {
        self.runs_dir
            .join(task_id.to_string())
            .join(run_id.to_string())
    }

    pub fn prepare_run(&self, record: &RunRecord) -> Result<PathBuf> {
        let directory = self.run_dir(record.task_id, record.run_id);
        secure_dir(&directory)?;
        self.save_run(record)?;
        Ok(directory)
    }

    pub fn save_run(&self, record: &RunRecord) -> Result<()> {
        let directory = self.run_dir(record.task_id, record.run_id);
        secure_dir(&directory)?;
        write_json_atomic(&directory.join("run.json"), record)
    }

    pub fn load_run(&self, task_id: Uuid, run_id: Uuid) -> Result<RunRecord> {
        let path = self.run_dir(task_id, run_id).join("run.json");
        let record: RunRecord = read_json(&path)?;
        validate_run_record(&record, task_id, run_id, &path)?;
        Ok(record)
    }

    pub fn history(&self, task_id: Uuid, limit: usize) -> Result<Vec<RunRecord>> {
        let directory = self.runs_dir.join(task_id.to_string());
        if !directory.exists() {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("cannot list history for task {task_id}"))?
        {
            let entry = entry?;
            let run_id =
                parse_uuid_component(Some(&entry.file_name()), "run directory", &entry.path())?;
            let path = entry.path().join("run.json");
            if !path.is_file() {
                continue;
            }
            let record: RunRecord = read_json(&path)
                .with_context(|| format!("cannot read run record {}", path.display()))?;
            validate_run_record(&record, task_id, run_id, &path)?;
            records.push(record);
        }
        records.sort_by_key(|record| std::cmp::Reverse(record.started_at));
        records.truncate(limit);
        Ok(records)
    }
}

fn parse_uuid_component(value: Option<&OsStr>, kind: &str, path: &Path) -> Result<Uuid> {
    let value = value
        .and_then(OsStr::to_str)
        .with_context(|| format!("{kind} {} is not valid UTF-8", path.display()))?;
    Uuid::parse_str(value)
        .with_context(|| format!("{kind} {} is not named with a UUID", path.display()))
}

fn validate_task_record(task: &Task, expected_id: Uuid, path: &Path) -> Result<()> {
    if task.schema_version != TASK_SCHEMA_VERSION {
        bail!(
            "task {} uses unsupported schema version {}",
            path.display(),
            task.schema_version
        );
    }
    if task.id != expected_id {
        bail!(
            "task {} contains ID {}, expected {expected_id}",
            path.display(),
            task.id
        );
    }
    Ok(())
}

fn validate_run_record(
    record: &RunRecord,
    expected_task_id: Uuid,
    expected_run_id: Uuid,
    path: &Path,
) -> Result<()> {
    if record.schema_version != RUN_SCHEMA_VERSION {
        bail!(
            "run {} uses unsupported schema version {}",
            path.display(),
            record.schema_version
        );
    }
    if record.task_id != expected_task_id || record.run_id != expected_run_id {
        bail!(
            "run {} contains task/run IDs {}/{}, expected {expected_task_id}/{expected_run_id}",
            path.display(),
            record.task_id,
            record.run_id
        );
    }
    Ok(())
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

pub fn secure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot secure {}", path.display()))
}

pub fn create_secure_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

fn open_lock_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot open lock {}", path.display()))
}

fn lock_file(path: &Path) -> Result<File> {
    let file = open_lock_file(path)?;
    file.lock_exclusive()
        .with_context(|| format!("cannot lock {}", path.display()))?;
    Ok(file)
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    secure_dir(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(OsStr::to_str).unwrap_or("state"),
        Uuid::now_v7()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .with_context(|| format!("cannot create {}", temporary.display()))?;
        serde_json::to_writer_pretty(&mut file, value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)
            .with_context(|| format!("cannot replace {}", path.display()))?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_STATE_FILE_BYTES {
        bail!("{} is unexpectedly large", path.display());
    }
    let capacity =
        usize::try_from(metadata.len()).context("state file is too large for this host")?;
    let mut contents = Vec::with_capacity(capacity);
    file.read_to_end(&mut contents)?;
    serde_json::from_slice(&contents).with_context(|| format!("invalid JSON in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RunSource;

    #[test]
    fn history_rejects_a_record_stored_under_the_wrong_task() {
        let temporary = tempfile::tempdir().unwrap();
        let store = Store::under(
            temporary.path().join("state"),
            temporary.path().join("units"),
        );
        let expected_task_id = Uuid::now_v7();
        let mut record = RunRecord::new(expected_task_id, RunSource::Manual, None);
        let path = store
            .run_dir(expected_task_id, record.run_id)
            .join("run.json");
        record.task_id = Uuid::now_v7();
        write_json_atomic(&path, &record).unwrap();

        let error = store.history(expected_task_id, 20).unwrap_err();

        assert!(error.to_string().contains("contains task/run IDs"));
    }
}
