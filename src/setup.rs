use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use uuid::Uuid;

use crate::store::Store;
use crate::systemd;

const SKILL_MD: &str = include_str!("../bundled-skill/codex-automations/SKILL.md");
const OPENAI_YAML: &str = include_str!("../bundled-skill/codex-automations/agents/openai.yaml");

#[derive(Clone, Debug)]
pub struct SetupOptions {
    pub yes: bool,
    pub install_skill: bool,
    pub no_skill: bool,
    pub force_skill: bool,
    pub codex_home: Option<PathBuf>,
    pub codex_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSetupStatus {
    Installed,
    Updated,
    AlreadyCurrent,
    Skipped,
}

impl fmt::Display for SkillSetupStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Installed => "installed",
            Self::Updated => "updated",
            Self::AlreadyCurrent => "already current",
            Self::Skipped => "skipped",
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SetupReport {
    pub scheduler: &'static str,
    pub codex_path: PathBuf,
    pub codex_authenticated: bool,
    pub skill: SkillSetupStatus,
    pub skill_path: Option<PathBuf>,
    pub restart_codex: bool,
}

pub fn perform(store: &Store, options: &SetupOptions) -> Result<SetupReport> {
    verify_codex_login(&options.codex_path)?;
    let should_install = choose_skill_installation(options)?;
    let skill_path = if should_install {
        Some(skill_path(options.codex_home.as_deref())?)
    } else {
        None
    };
    let existed = skill_path.as_deref().is_some_and(Path::exists);
    let current = skill_path
        .as_deref()
        .map(skill_is_current)
        .transpose()?
        .unwrap_or(false);
    let replace = match skill_path.as_deref() {
        Some(path) if existed && !current => skill_needs_replacement(path, options)?,
        _ => false,
    };

    systemd::install_scheduler(store)?;
    let skill = match skill_path.as_deref() {
        None => SkillSetupStatus::Skipped,
        Some(_) if current => SkillSetupStatus::AlreadyCurrent,
        Some(_) if existed && !replace => SkillSetupStatus::Skipped,
        Some(path) => {
            install_skill(path)?;
            if existed {
                SkillSetupStatus::Updated
            } else {
                SkillSetupStatus::Installed
            }
        }
    };

    Ok(SetupReport {
        scheduler: "enabled",
        codex_path: options.codex_path.clone(),
        codex_authenticated: true,
        skill,
        skill_path,
        restart_codex: matches!(
            skill,
            SkillSetupStatus::Installed | SkillSetupStatus::Updated
        ),
    })
}

fn verify_codex_login(codex_path: &Path) -> Result<()> {
    let output = Command::new(codex_path)
        .args(["login", "status"])
        .output()
        .with_context(|| format!("cannot run {} login status", codex_path.display()))?;
    if !output.status.success() {
        bail!("Codex is not authenticated for unattended runs; run `codex login` and retry setup");
    }
    Ok(())
}

fn choose_skill_installation(options: &SetupOptions) -> Result<bool> {
    if options.no_skill {
        return Ok(false);
    }
    if options.yes || options.install_skill || options.force_skill {
        return Ok(true);
    }
    if !io::stdin().is_terminal() {
        bail!(
            "setup needs a skill choice without a terminal; pass --install-skill, --no-skill, or --yes"
        );
    }
    prompt_yes_no(
        "Install the global Codex skill for managing scheduled tasks?",
        true,
    )
}

fn skill_needs_replacement(path: &Path, options: &SetupOptions) -> Result<bool> {
    if !path.exists() || skill_is_current(path)? {
        return Ok(false);
    }
    if options.yes || options.force_skill {
        return Ok(true);
    }
    if !io::stdin().is_terminal() {
        bail!(
            "{} already exists with different content; pass --force-skill to replace the managed files",
            path.display()
        );
    }
    prompt_yes_no(
        &format!(
            "{} already exists with different content. Replace its managed files?",
            path.display()
        ),
        false,
    )
}

fn prompt_yes_no(question: &str, default_yes: bool) -> Result<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    loop {
        eprint!("{question} {suffix} ");
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default_yes),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => eprintln!("Please answer yes or no."),
        }
    }
}

fn skill_path(override_home: Option<&Path>) -> Result<PathBuf> {
    let codex_home = match override_home {
        Some(path) => path.to_path_buf(),
        None => env::var_os("CODEX_HOME").map_or_else(
            || {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join(".codex"))
                    .context("HOME is not set; pass --codex-home")
            },
            |path| Ok(PathBuf::from(path)),
        )?,
    };
    let codex_home = if codex_home.is_absolute() {
        codex_home
    } else {
        env::current_dir()?.join(codex_home)
    };
    Ok(codex_home.join("skills/codex-automations"))
}

fn skill_is_current(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    refuse_symlink(path)?;
    if !path.is_dir() {
        bail!("skill path {} is not a directory", path.display());
    }
    refuse_symlink(&path.join("agents"))?;
    let skill = fs::read(path.join("SKILL.md"));
    let metadata = fs::read(path.join("agents/openai.yaml"));
    Ok(skill.is_ok_and(|value| value == SKILL_MD.as_bytes())
        && metadata.is_ok_and(|value| value == OPENAI_YAML.as_bytes()))
}

fn install_skill(path: &Path) -> Result<()> {
    refuse_symlink(path)?;
    refuse_symlink(&path.join("agents"))?;
    fs::create_dir_all(path.join("agents"))
        .with_context(|| format!("cannot create skill directory {}", path.display()))?;
    write_atomic(&path.join("SKILL.md"), SKILL_MD.as_bytes())?;
    write_atomic(&path.join("agents/openai.yaml"), OPENAI_YAML.as_bytes())?;
    Ok(())
}

fn refuse_symlink(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("refusing to use symlinked path {}", path.display())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().context("skill file has no parent")?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("skill"),
        Uuid::now_v7()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o644)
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
    result.with_context(|| format!("cannot install {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn bundled_skill_has_required_metadata_and_no_placeholders() {
        assert!(SKILL_MD.starts_with("---\nname: codex-automations\ndescription:"));
        assert!(SKILL_MD.contains("codex-automations list --json"));
        assert!(!SKILL_MD.contains("TODO"));
        assert!(OPENAI_YAML.contains("$codex-automations"));
    }

    #[test]
    fn install_skill_refuses_a_symlinked_agents_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let skill = temporary.path().join("skill");
        let target = temporary.path().join("target");
        fs::create_dir_all(&skill).unwrap();
        fs::create_dir_all(&target).unwrap();
        symlink(&target, skill.join("agents")).unwrap();

        let error = install_skill(&skill).unwrap_err();

        assert!(error.to_string().contains("refusing to use symlinked path"));
        assert!(!target.join("openai.yaml").exists());
    }
}
