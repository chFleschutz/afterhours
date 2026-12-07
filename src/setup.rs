//! Preparing the PC and a project: the hidden Task Scheduler task that runs `serve` at
//! logon (`afterhours install` / `uninstall`), and the labels the pipeline reads
//! (`afterhours labels`).
//!
//! [`task_xml`] and [`missing_labels`] are the pure parts; [`register_task`] and
//! [`delete_task`] call `schtasks`, [`create_labels`] goes through the [`Github`] trait.
//!
//! Design doc: "Stack and structure" (One process, CLI).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::github::{Github, NewLabel};
use crate::picker::NEEDS_DESIGN;

/// The Task Scheduler task's name.
pub const TASK_NAME: &str = "afterhours";

/// What the logon task runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    /// The user whose logon starts it, as `DOMAIN\user`.
    pub user: String,
    /// The `afterhours` executable.
    pub exe: PathBuf,
    /// The config file, absolute.
    pub config: PathBuf,
}

/// The task as Task Scheduler XML. It starts `serve` at `user`'s logon with that user's
/// rights, through `conhost.exe --headless` so no console window opens, and runs with no
/// time limit, on battery too. One instance at a time.
pub fn task_xml(spec: &TaskSpec) -> String {
    let user = xml_escape(&spec.user);
    let arguments = xml_escape(&format!(
        "--headless \"{}\" serve --config \"{}\"",
        spec.exe.display(),
        spec.config.display()
    ));
    let workdir = spec.config.parent().unwrap_or(Path::new(""));
    let workdir = xml_escape(&workdir.display().to_string());
    let mut xml = String::new();
    let _ = write!(
        xml,
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Runs the afterhours daemon (afterhours serve) at logon.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>conhost.exe</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{workdir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    );
    xml
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The task for this executable and `config`, run by the signed-in user.
pub fn this_task(config: &Path) -> anyhow::Result<TaskSpec> {
    let config = std::path::absolute(config)
        .with_context(|| format!("cannot resolve {}", config.display()))?;
    if !config.is_file() {
        bail!(
            "no config file at {}: run `afterhours init` in the project's checkout first",
            config.display()
        );
    }
    let exe = std::env::current_exe().context("cannot find the afterhours executable")?;
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(domain), Ok(name)) if !domain.is_empty() && !name.is_empty() => {
            format!("{domain}\\{name}")
        }
        _ => bail!("USERDOMAIN and USERNAME are not set: cannot tell whose logon starts it"),
    };
    Ok(TaskSpec { user, exe, config })
}

/// Whether `exe` sits in a cargo `target/debug` or `target/release` folder.
pub fn is_build_output(exe: &Path) -> bool {
    let mut parents = exe.ancestors().skip(1);
    let profile = parents.next().and_then(Path::file_name);
    let target = parents.next().and_then(Path::file_name);
    matches!(profile.and_then(|p| p.to_str()), Some("debug" | "release"))
        && target.is_some_and(|t| t.eq_ignore_ascii_case("target"))
}

/// Registers (or replaces) task `name` from `xml` with `schtasks /Create /XML`.
pub fn register_task(name: &str, xml: &str) -> anyhow::Result<()> {
    let file = std::env::temp_dir().join(format!("{name}-task.xml"));
    // schtasks reads task XML reliably as UTF-16 with a byte order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFF_u16)
        .chain(xml.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&file, bytes).with_context(|| format!("cannot write {}", file.display()))?;
    let path = file.to_string_lossy().into_owned();
    let result = schtasks(&["/Create", "/TN", name, "/XML", &path, "/F"]);
    let _ = std::fs::remove_file(&file);
    result
}

/// Deletes task `name`.
pub fn delete_task(name: &str) -> anyhow::Result<()> {
    schtasks(&["/Delete", "/TN", name, "/F"])
}

fn schtasks(args: &[&str]) -> anyhow::Result<()> {
    let output = std::process::Command::new("schtasks")
        .args(args)
        .output()
        .context("cannot run schtasks")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "schtasks {} failed: {}{}",
            args[0],
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok(())
}

/// The labels the pipeline reads, which `afterhours labels` creates.
pub fn pipeline_labels() -> Vec<NewLabel> {
    let label = |name: &str, color: &str, description: &str| NewLabel {
        name: name.to_owned(),
        color: color.to_owned(),
        description: description.to_owned(),
    };
    vec![
        label(
            NEEDS_DESIGN,
            "d93f0b",
            "afterhours skips it until the owner answers and removes the label",
        ),
        label("idea", "c5def5", "Not planned yet: afterhours skips it"),
        label(
            "auto-merge",
            "0e8a16",
            "The owner approved: afterhours merges the PR once review and CI pass",
        ),
    ]
}

/// The labels of `wanted` that `existing` lacks, names compared as GitHub does, ignoring
/// case.
pub fn missing_labels(wanted: Vec<NewLabel>, existing: &[String]) -> Vec<NewLabel> {
    wanted
        .into_iter()
        .filter(|label| {
            !existing
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&label.name))
        })
        .collect()
}

/// Creates the pipeline's labels the repository lacks and returns their names.
pub async fn create_labels<G: Github>(github: &G) -> anyhow::Result<Vec<String>> {
    let existing = github.labels().await?;
    let mut created = Vec::new();
    for label in missing_labels(pipeline_labels(), &existing) {
        github.create_label(&label).await?;
        created.push(label.name);
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::FakeGithub;

    fn spec() -> TaskSpec {
        TaskSpec {
            user: r"PC\me".to_owned(),
            exe: PathBuf::from(r"C:\Program Files\after & hours\afterhours.exe"),
            config: PathBuf::from(r"C:\Users\me\after hours\config.toml"),
        }
    }

    #[test]
    fn the_task_runs_serve_hidden_at_the_users_logon() {
        let xml = task_xml(&spec());
        for part in [
            "<LogonTrigger>\n      <Enabled>true</Enabled>\n      <UserId>PC\\me</UserId>",
            "<LogonType>InteractiveToken</LogonType>",
            "<RunLevel>LeastPrivilege</RunLevel>",
            "<Command>conhost.exe</Command>",
            "<Arguments>--headless &quot;C:\\Program Files\\after &amp; hours\\afterhours.exe&quot; \
             serve --config &quot;C:\\Users\\me\\after hours\\config.toml&quot;</Arguments>",
            "<WorkingDirectory>C:\\Users\\me\\after hours</WorkingDirectory>",
            "<Hidden>true</Hidden>",
            "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
        ] {
            assert!(xml.contains(part), "missing {part:?} in\n{xml}");
        }
    }

    #[test]
    fn the_task_is_never_stopped_by_time_battery_or_idle() {
        let xml = task_xml(&spec());
        for part in [
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<StopOnIdleEnd>false</StopOnIdleEnd>",
        ] {
            assert!(xml.contains(part), "missing {part:?}");
        }
    }

    #[test]
    fn cargo_build_output_is_recognised() {
        assert!(is_build_output(Path::new(
            r"C:\repo\target\debug\afterhours.exe"
        )));
        assert!(is_build_output(Path::new(
            r"C:\repo\target\release\afterhours.exe"
        )));
        assert!(!is_build_output(Path::new(
            r"C:\Program Files\afterhours\afterhours.exe"
        )));
        assert!(!is_build_output(Path::new(
            r"C:\tools\debug\afterhours.exe"
        )));
    }

    #[test]
    fn a_missing_config_is_refused() {
        let error = this_task(Path::new("no-such-config.toml")).unwrap_err();
        assert!(error.to_string().contains("no config file"), "{error}");
    }

    #[test]
    fn only_missing_labels_are_wanted() {
        let missing = missing_labels(
            pipeline_labels(),
            &["Needs-Design".to_owned(), "bug".to_owned()],
        );
        let names: Vec<&str> = missing.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["idea", "auto-merge"]);
        assert!(
            missing
                .iter()
                .all(|l| l.color.len() == 6 && l.color.chars().all(|c| c.is_ascii_hexdigit()))
        );
    }

    #[tokio::test]
    async fn labels_creates_the_missing_ones_once() {
        let github = FakeGithub::default();
        github.set_repo_labels(&["auto-merge"]);
        assert_eq!(
            create_labels(&github).await.unwrap(),
            ["needs-design", "idea"]
        );
        assert!(create_labels(&github).await.unwrap().is_empty());
        assert_eq!(github.labels_created().len(), 2);
    }

    /// Registers a task under a test name, checks Task Scheduler has it, and deletes it.
    /// Changes the PC, so it runs only when asked: `cargo test -- --ignored schtasks`.
    #[test]
    #[ignore = "registers a real Task Scheduler task"]
    fn schtasks_registers_and_deletes_a_test_task() {
        let name = "afterhours-test";
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let spec = this_task(&config).unwrap();
        register_task(name, &task_xml(&spec)).unwrap();
        let query = std::process::Command::new("schtasks")
            .args(["/Query", "/TN", name, "/XML"])
            .output()
            .unwrap();
        let delete = delete_task(name);
        assert!(query.status.success());
        let stored = String::from_utf8_lossy(&query.stdout);
        assert!(stored.contains("--headless"), "{stored}");
        assert!(stored.contains("<ExecutionTimeLimit>PT0S"), "{stored}");
        delete.unwrap();
    }
}
