use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::store::Store;

const SERVICE_NAME: &str = "codex-automations.service";
const TIMER_NAME: &str = "codex-automations.timer";

fn disabled() -> bool {
    env::var_os("CODEX_AUTOMATIONS_NO_SYSTEMD").is_some()
}

pub fn install_scheduler(store: &Store) -> Result<()> {
    let executable = env::current_exe().context("cannot locate the running executable")?;
    fs::create_dir_all(&store.unit_dir)
        .with_context(|| format!("cannot create {}", store.unit_dir.display()))?;
    let service = format!(
        "[Unit]\nDescription=Evaluate local Codex automation schedules\n\n\
         [Service]\nType=oneshot\nExecStart={} __tick\nEnvironment={}\n",
        unit_quote(&executable),
        env_quote("CODEX_AUTOMATIONS_HOME", &store.root)
    );
    let timer = "[Unit]\nDescription=Evaluate local Codex automations every minute\n\n\
                 [Timer]\nOnCalendar=*-*-* *:*:00\nAccuracySec=1s\nPersistent=true\n\
                 Unit=codex-automations.service\n\n\
                 [Install]\nWantedBy=timers.target\n";
    write_if_changed(&store.unit_dir.join(SERVICE_NAME), service.as_bytes())?;
    write_if_changed(&store.unit_dir.join(TIMER_NAME), timer.as_bytes())?;
    if disabled() {
        return Ok(());
    }
    systemctl(["daemon-reload"])?;
    systemctl(["enable", "--now", TIMER_NAME])
}

pub fn remove_scheduler(store: &Store) -> Result<()> {
    let systemd_enabled = !disabled();
    let stop_result = if systemd_enabled {
        systemctl(["disable", "--now", TIMER_NAME])
    } else {
        Ok(())
    };
    for name in [SERVICE_NAME, TIMER_NAME] {
        let path = store.unit_dir.join(name);
        if path.exists() {
            fs::remove_file(&path).with_context(|| format!("cannot remove {}", path.display()))?;
        }
    }
    let reload_result = if systemd_enabled {
        systemctl(["daemon-reload"])
    } else {
        Ok(())
    };
    stop_result?;
    reload_result
}

pub fn dispatch(store: &Store, task_id: Uuid, scheduled_for: DateTime<Utc>) -> Result<()> {
    let executable = env::current_exe().context("cannot locate the running executable")?;
    if disabled() {
        let status = Command::new(executable)
            .env("CODEX_AUTOMATIONS_HOME", &store.root)
            .arg("__run")
            .arg(task_id.to_string())
            .arg("--scheduled-for")
            .arg(scheduled_for.to_rfc3339())
            .status()
            .context("cannot launch scheduled run")?;
        if !status.success() {
            bail!("scheduled runner exited with {status}");
        }
        return Ok(());
    }

    let run_unit = format!("codex-automation-run-{}", Uuid::now_v7().simple());
    let mut state_environment = OsString::from("--setenv=CODEX_AUTOMATIONS_HOME=");
    state_environment.push(&store.root);
    let status = Command::new("systemd-run")
        .args(["--user", "--collect", "--quiet"])
        .arg(format!("--unit={run_unit}"))
        .arg("--property=Type=exec")
        .arg(state_environment)
        .arg("--")
        .arg(executable)
        .arg("__run")
        .arg(task_id.to_string())
        .arg("--scheduled-for")
        .arg(scheduled_for.to_rfc3339())
        .status()
        .context("cannot invoke systemd-run")?;
    if !status.success() {
        bail!("systemd-run exited with {status}");
    }
    Ok(())
}

fn systemctl<const N: usize>(arguments: [&str; N]) -> Result<()> {
    let binary = env::var_os("CODEX_AUTOMATIONS_SYSTEMCTL").unwrap_or_else(|| "systemctl".into());
    let status = Command::new(binary)
        .arg("--user")
        .args(arguments)
        .status()
        .context("cannot invoke systemctl --user")?;
    if !status.success() {
        bail!("systemctl --user exited with {status}");
    }
    Ok(())
}

fn write_if_changed(path: &Path, contents: &[u8]) -> Result<()> {
    if fs::read(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    let parent = path.parent().context("unit path has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unit"),
        Uuid::now_v7()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("cannot atomically write {}", path.display()))
}

fn unit_quote(path: &Path) -> String {
    quote_bytes(path.as_os_str().as_bytes())
}

fn env_quote(name: &str, value: &Path) -> String {
    let mut pair = Vec::from(name.as_bytes());
    pair.push(b'=');
    pair.extend_from_slice(value.as_os_str().as_bytes());
    quote_bytes(&pair)
}

fn quote_bytes(value: &[u8]) -> String {
    let mut result = String::from("\"");
    for byte in value {
        match byte {
            b'%' => result.push_str("%%"),
            b'\\' => result.push_str("\\\\"),
            b'"' => result.push_str("\\\""),
            0x20..=0x7e => result.push(char::from(*byte)),
            _ => write!(result, "\\x{byte:02x}").expect("writing to a String cannot fail"),
        }
    }
    result.push('"');
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_systemd_specifiers() {
        assert_eq!(unit_quote(Path::new("/tmp/a%b c")), "\"/tmp/a%%b c\"");
    }
}
