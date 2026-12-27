//! The Claude Code plugin in `plugin/`: the `implement`, `review`, `fix-ci` and `finish` skills every
//! session loads with `--plugin-dir`, and the issue format they expect.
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
}
