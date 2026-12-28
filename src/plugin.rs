//! The Claude Code plugin in `plugin/`: the `implement`, `review`, `fix-ci` and `finish` skills every
//! session loads with `--plugin-dir`, the issue format they expect, and the hook that holds an
//! implement session until its PR is open or its question asked.
//!
//! Release builds embed the folder and write it to `<data_dir>/plugin/<version>/` at startup,
//! so the one executable carries the skills. Debug builds use the source folder, so an edited
//! skill applies to the next session without a rebuild.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::Context;
use rust_embed::RustEmbed;

/// The plugin's name: sessions call its skills as `/afterhours:<skill>`.
pub const NAME: &str = "afterhours";

/// The line with which sessions mark what they post, so nobody takes it for the owner's.
pub const MARK: &str = "<!-- afterhours -->";

#[derive(RustEmbed)]
#[folder = "plugin/"]
struct PluginFiles;

/// Makes the plugin folder ready and returns it, for `--plugin-dir`.
pub fn install(data_dir: &Path) -> anyhow::Result<PathBuf> {
    if cfg!(debug_assertions) {
        return Ok(source_dir());
    }
    let dir = data_dir.join("plugin").join(env!("CARGO_PKG_VERSION"));
    write_embedded(&dir)?;
    Ok(dir)
}

/// The `plugin/` folder of the source tree.
pub fn source_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin")
}

/// By the path below the folder, with `/` between its parts.
type Files = BTreeMap<String, Vec<u8>>;

fn embedded() -> Files {
    PluginFiles::iter()
        .map(|path| {
            let file = PluginFiles::get(&path).expect("iter lists only embedded files");
            (path.into_owned(), file.data.into_owned())
        })
        .collect()
}

fn files_under(root: &Path) -> io::Result<Files> {
    fn walk(root: &Path, dir: &Path, files: &mut Files) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                walk(root, &path, files)?;
                continue;
            }
            let below = path.strip_prefix(root).expect("it was found below root");
            let parts = below.components().map(|part| part.as_os_str());
            let parts: Vec<_> = parts.map(|part| part.to_string_lossy()).collect();
            files.insert(parts.join("/"), fs::read(&path)?);
        }
        Ok(())
    }
    let mut files = Files::new();
    walk(root, root, &mut files)?;
    Ok(files)
}

/// Makes `dir` hold the embedded files and none of an earlier build. When it does already, it is
/// left alone: a session in a terminal may outlive the app and still read them.
fn write_embedded(dir: &Path) -> anyhow::Result<()> {
    let files = embedded();
    if files_under(dir).is_ok_and(|there| there == files) {
        return Ok(());
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("cannot clear {}", dir.display()));
        }
    }
    for (path, data) in files {
        let target = path
            .split('/')
            .fold(dir.to_owned(), |dir, part| dir.join(part));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&target, data).with_context(|| format!("cannot write {}", target.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files_under(dir: &Path) -> Files {
        super::files_under(dir).unwrap()
    }

    #[test]
    fn the_embedded_files_match_the_plugin_folder() {
        let source = files_under(&source_dir());
        assert!(source.contains_key(".claude-plugin/plugin.json"));
        assert_eq!(embedded(), source);
    }

    #[test]
    fn writing_the_embedded_files_reproduces_the_plugin_folder() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("plugin").join("0.0.0");
        fs::create_dir_all(dir.join("skills")).unwrap();
        fs::write(dir.join("skills").join("stale.md"), "from an earlier build").unwrap();

        write_embedded(&dir).unwrap();
        assert_eq!(files_under(&dir), files_under(&source_dir()));

        // A second start leaves them alone, even one that somebody has open.
        let manifest = dir.join(".claude-plugin").join("plugin.json");
        let written = || fs::metadata(&manifest).unwrap().modified().unwrap();
        let before = written();
        write_embedded(&dir).unwrap();
        assert_eq!(written(), before);
        assert_eq!(files_under(&dir), files_under(&source_dir()));
    }

    #[test]
    fn debug_builds_use_the_source_folder() {
        let data = tempfile::tempdir().unwrap();
        assert_eq!(install(data.path()).unwrap(), source_dir());
        assert!(!data.path().join("plugin").exists());
    }

    #[test]
    fn the_manifest_names_the_plugin_and_the_crate_version() {
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(source_dir().join(".claude-plugin").join("plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["name"], NAME);
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    }

    fn skill(name: &str) -> String {
        let path = source_dir().join("skills").join(name).join("SKILL.md");
        let text = fs::read_to_string(path).unwrap();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// afterhours waits for CI without a place on the PC, a session keeps its own.
    #[test]
    fn no_skill_lets_an_unattended_session_wait_for_ci() {
        for name in ["implement", "review", "fix-ci", "finish"] {
            let text = skill(name);
            assert!(!text.contains("--watch"), "{name}");
            assert!(text.contains("Do not wait for"), "{name}");
        }
    }

    #[test]
    fn every_skill_has_its_session_leave_nothing_behind() {
        for name in ["implement", "review", "fix-ci", "finish"] {
            let text = skill(name);
            for rule in [
                "Files for your own use (texts to post, notes, logs) go outside the repository",
                "stop every server, watcher and other background program you started",
            ] {
                assert!(text.contains(rule), "{name}: {rule}");
            }
        }
    }

    /// A command left in the background holds its session until the step's time is up.
    #[test]
    fn every_skill_has_its_session_run_commands_in_the_foreground() {
        let (_, longest) = crate::runner::LONGEST_COMMAND;
        for name in ["implement", "review", "fix-ci", "finish"] {
            let text = skill(name);
            for rule in [
                "Run every command in the foreground",
                &format!("up to 45 minutes (`{longest}`)"),
                "Never loop until a line shows up in a log",
            ] {
                assert!(text.contains(rule), "{name}: {rule}");
            }
            assert!(!text.contains("in the background"), "{name}");
        }
    }

    #[test]
    fn each_skill_is_named_after_its_folder() {
        for skill in ["implement", "review", "fix-ci", "finish"] {
            let path = source_dir().join("skills").join(skill).join("SKILL.md");
            let text = fs::read_to_string(&path).unwrap();
            let front_matter = text
                .strip_prefix("---")
                .and_then(|rest| rest.split_once("\n---"))
                .map(|(front, _)| front)
                .unwrap_or_else(|| panic!("{} has no front matter", path.display()));
            assert!(
                front_matter
                    .lines()
                    .any(|line| line.trim() == format!("name: {skill}")),
                "{} is not named {skill}",
                path.display()
            );
        }
    }

    #[cfg(windows)]
    mod exit_contract {
        use std::process::Output;

        use super::*;
        use crate::{quiet, worktree::DEFAULT_GIT_BASH};

        /// What the stub `gh` answers; `None` fails.
        #[derive(Clone, Copy)]
        struct Gh {
            issue: Option<&'static str>,
            prs: Option<&'static str>,
        }

        /// Writes down each call, answers from two files, and knows the repository only in the
        /// session's folder.
        const GH: &str = r#"#!/usr/bin/env bash
here="$(dirname "$0")"
printf '%s\n' "$*" >> "$here/calls"
[ -f the-worktree ] || exit 1
cat "$here/$1" 2>/dev/null
"#;

        /// Runs the hook as Claude Code does, from the files as a release build writes them.
        /// Returns how it ended and the calls of `gh`. `None` without Git Bash.
        async fn end_turn(contract: bool, gh: Gh) -> Option<(Output, Vec<String>)> {
            if !Path::new(DEFAULT_GIT_BASH).is_file() {
                eprintln!("Git Bash is not installed; skipped");
                return None;
            }
            let root = tempfile::tempdir().unwrap();
            let folder = |name: &str| {
                let folder = root.path().join(name);
                fs::create_dir_all(&folder).unwrap();
                folder
            };
            let (plugin, stub) = (folder("the plugin"), folder("stub"));
            let (worktree, elsewhere) = (folder("a worktree"), folder("elsewhere"));
            write_embedded(&plugin).unwrap();
            fs::write(worktree.join("the-worktree"), "").unwrap();
            fs::write(stub.join("gh"), GH).unwrap();
            for (name, answer) in [("issue", gh.issue), ("pr", gh.prs)] {
                if let Some(answer) = answer {
                    fs::write(stub.join(name), format!("{answer}\n")).unwrap();
                }
            }

            let hooks = fs::read(plugin.join("hooks").join("hooks.json")).unwrap();
            let hooks: serde_json::Value = serde_json::from_slice(&hooks).unwrap();
            let line = hooks["hooks"]["Stop"][0]["hooks"][0]["command"].as_str();
            let mut paths = vec![stub.clone()];
            paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
            let mut bash = quiet::command(DEFAULT_GIT_BASH);
            bash.args(["-c", line.unwrap()])
                .current_dir(&elsewhere)
                .env("PATH", std::env::join_paths(paths).unwrap())
                .env("CLAUDE_PLUGIN_ROOT", &plugin)
                .env("CLAUDE_PROJECT_DIR", &worktree)
                // A session of afterhours may run this test.
                .env_remove("AFTERHOURS_ISSUE")
                .env_remove("AFTERHOURS_BRANCH");
            if contract {
                bash.env("AFTERHOURS_ISSUE", "31")
                    .env("AFTERHOURS_BRANCH", "feat/x");
            }
            let output = bash.output().await.unwrap();
            let calls = fs::read_to_string(stub.join("calls")).unwrap_or_default();
            Some((output, calls.lines().map(str::to_owned).collect()))
        }

        async fn ends_freely(contract: bool, gh: Gh, asks: usize) {
            let Some((output, calls)) = end_turn(contract, gh).await else {
                return;
            };
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            assert_eq!(calls.len(), asks, "{calls:?}");
        }

        /// The hook holds a session with this.
        const NOTHING: Gh = Gh {
            issue: Some("OPEN 1 false"),
            prs: Some("0"),
        };

        #[tokio::test]
        async fn a_session_without_a_contract_ends_and_asks_github_nothing() {
            ends_freely(false, NOTHING, 0).await;
        }

        #[tokio::test]
        async fn a_session_ends_when_github_does_not_answer() {
            let issue = None;
            ends_freely(true, Gh { issue, ..NOTHING }, 1).await;
            let prs = None;
            ends_freely(true, Gh { prs, ..NOTHING }, 2).await;
        }

        #[tokio::test]
        async fn a_session_ends_when_its_issue_is_closed() {
            let issue = Some("CLOSED 1 false");
            ends_freely(true, Gh { issue, ..NOTHING }, 1).await;
        }

        #[tokio::test]
        async fn a_session_ends_once_its_pr_is_open() {
            let prs = Some("1");
            ends_freely(true, Gh { prs, ..NOTHING }, 2).await;
        }

        #[tokio::test]
        async fn a_session_ends_once_it_asked_its_question() {
            let issue = Some("OPEN 0 true");
            ends_freely(true, Gh { issue, ..NOTHING }, 1).await;
        }

        #[tokio::test]
        async fn a_session_with_neither_is_held_and_told_both_ways_to_end() {
            let Some((output, calls)) = end_turn(true, NOTHING).await else {
                return;
            };
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            let says = String::from_utf8(output.stderr).unwrap();
            for part in [
                "#31",
                "feat/x",
                "open the PR",
                "unassign",
                "comment",
                "needs-design",
            ] {
                assert!(says.contains(part), "{part}: {says}");
            }
            // With one of these Claude Code takes the script for missing and ends the session.
            for missing in ["no such file", "can't open"] {
                assert!(!says.to_lowercase().contains(missing), "{says}");
            }
            let calls = calls.join("\n");
            assert!(calls.contains("needs-design"), "{calls}");
            assert!(calls.contains("issue view 31 "), "{calls}");
            assert!(calls.contains("pr list --head feat/x "), "{calls}");
        }

        /// The driver takes the issue again, or takes it for work that goes on.
        #[tokio::test]
        async fn half_a_question_does_not_end_a_session() {
            for issue in ["OPEN 1 true", "OPEN 0 false"] {
                let issue = Some(issue);
                let Some((output, _)) = end_turn(true, Gh { issue, ..NOTHING }).await else {
                    return;
                };
                assert_eq!(output.status.code(), Some(2), "{issue:?}: {output:?}");
            }
        }
    }
}
