//! The Claude Code plugin in `plugin/`: the `implement`, `review` and `fix-ci` skills every
//! session loads with `--plugin-dir`, and the issue format they expect.
//!
//! Release builds embed the folder and write it to `<data_dir>/plugin/<version>/` at startup,
//! so the one executable carries the skills. Debug builds use the source folder, so an edited
//! skill applies to the next session without a rebuild.

use std::{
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

/// Replaces `dir` with the embedded files, so no file of an earlier build stays behind.
fn write_embedded(dir: &Path) -> anyhow::Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("cannot clear {}", dir.display()));
        }
    }
    for path in PluginFiles::iter() {
        let file = PluginFiles::get(&path).expect("iter lists only embedded files");
        let target = path
            .split('/')
            .fold(dir.to_owned(), |dir, part| dir.join(part));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&target, &file.data)
            .with_context(|| format!("cannot write {}", target.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Every file under `dir`, keyed by its path relative to `dir` with `/` separators.
    fn files_under(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, files);
                } else {
                    let relative = path.strip_prefix(root).unwrap();
                    let key = relative
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/");
                    files.insert(key, fs::read(&path).unwrap());
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(dir, dir, &mut files);
        files
    }

    fn embedded() -> BTreeMap<String, Vec<u8>> {
        PluginFiles::iter()
            .map(|path| {
                let data = PluginFiles::get(&path).unwrap().data.into_owned();
                (path.into_owned(), data)
            })
            .collect()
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

        // A second start over the same folder gives the same result.
        write_embedded(&dir).unwrap();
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

    #[test]
    fn each_skill_is_named_after_its_folder() {
        for skill in ["implement", "review", "fix-ci"] {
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
