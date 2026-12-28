//! Which tests and checks the commits on a round's branch changed, and for which issue. Pure
//! functions of what git and GitHub say: a session's words have no part in it.
//!
//! It only informs the owner. Nothing lands or merges by it.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::github::PullRequest;
use crate::model::ProjectSettings;

/// How many files a line names.
const MOST_FILES: usize = 20;
/// What GitHub shows as a picture.
const PICTURES: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".webp"];

/// A commit on a round's own line, and what it changed against its first parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    /// Its first parent.
    pub parent: String,
    /// None for a merge of the default branch: that is no work of the round.
    pub files: Vec<FileChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// From the repository's root, with `/`.
    pub path: String,
    pub kind: ChangeKind,
    /// How many lines it added and removed. `None` when git counts none, as for a picture.
    pub lines: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Changed,
    Deleted,
}

/// What git says of a round's own line now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    /// Every commit on it that the default branch lacks, the oldest first.
    pub commits: Vec<String>,
    /// Those of them that were not known yet.
    pub new: Vec<Commit>,
}

/// The commits on the rounds' own lines, the oldest first, by the round's branch.
pub type Commits = BTreeMap<String, Vec<Commit>>;

/// The files the owner wants to hear of, as patterns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watched {
    /// Any change of them counts.
    pub checks: Vec<String>,
    /// Only a loss counts: a deleted file, or removed lines.
    pub tests: Vec<String>,
}

impl Watched {
    pub fn of(settings: &ProjectSettings) -> Self {
        Self {
            checks: settings.checks.clone(),
            tests: settings.tests.clone(),
        }
    }
}

/// The tests and checks that one issue changed, or the own work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    /// `None` for the own work: every commit on the branch that no issue's PR brought.
    pub issue: Option<u64>,
    /// The own work's commits that changed them, shortened.
    pub commits: Vec<String>,
    /// The checks first, then the tests, each by path.
    pub files: Vec<ChangedFile>,
    /// How many files there are beside those.
    pub more: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    /// `new`, `deleted`, `changed`, `+1 −2`, or `−2` for a test.
    pub what: String,
    /// Of a picture that changed: where it is as it was before, and as it is now.
    pub pictures: Option<(String, String)>,
}

/// What the `commits` of a round changed of what is `watched`: a line for each issue in the order
/// they landed, then one for the own work. `landed`: the PRs that merged into the round's branch,
/// each with its issue. `repo` is `owner/name`.
pub fn changed(
    repo: &str,
    commits: &[Commit],
    landed: &[(u64, &PullRequest)],
    watched: &Watched,
) -> Vec<Changed> {
    let (checks, tests) = (globs(&watched.checks), globs(&watched.tests));
    let of = |issue: Option<u64>, commits: &[&Commit]| {
        // `false` sorts first: the checks.
        let mut files: BTreeMap<(bool, &str), ChangedFile> = BTreeMap::new();
        for (path, sum) in sums(commits) {
            let is_check = checks.is_match(path);
            let what = match is_check {
                true => sum.as_check(),
                false if tests.is_match(path) => sum.as_test(),
                false => None,
            };
            if let Some(what) = what {
                let file = ChangedFile {
                    path: path.to_owned(),
                    what,
                    pictures: sum.pictures(repo, path),
                };
                files.insert((!is_check, path), file);
            }
        }
        let touches = |commit: &&&Commit| {
            let mut paths = commit.files.iter().map(|file| file.path.as_str());
            paths.any(|path| files.keys().any(|(_, shown)| *shown == path))
        };
        let own = commits.iter().filter(|_| issue.is_none());
        let shas = own.filter(touches).map(|commit| short(&commit.sha));
        Changed {
            issue,
            commits: shas.collect(),
            more: files.len().saturating_sub(MOST_FILES),
            files: files.into_values().take(MOST_FILES).collect(),
        }
    };
    let brought = |commit: &Commit, pr: &PullRequest| pr.merge_commit.as_ref() == Some(&commit.sha);
    let mut issues: Vec<u64> = Vec::new();
    for (issue, _) in landed {
        if !issues.contains(issue) {
            issues.push(*issue);
        }
    }
    let mut all = Vec::new();
    for issue in issues {
        let prs = || landed.iter().filter(|(of, _)| *of == issue);
        let its = commits
            .iter()
            .filter(|commit| prs().any(|(_, pr)| brought(commit, pr)));
        all.push(of(Some(issue), &its.collect::<Vec<_>>()));
    }
    let own = commits
        .iter()
        .filter(|commit| !landed.iter().any(|(_, pr)| brought(commit, pr)));
    all.push(of(None, &own.collect::<Vec<_>>()));
    all.retain(|one| !one.files.is_empty());
    all
}

/// The beginning of a commit's name, as people write it.
fn short(sha: &str) -> String {
    sha.get(..7).unwrap_or(sha).to_owned()
}

/// All that some commits did to one file.
struct Sum<'a> {
    first: (&'a Commit, ChangeKind),
    last: (&'a Commit, ChangeKind),
    lines: Option<(u32, u32)>,
}

/// What `commits`, the oldest first, did to each file.
fn sums<'a>(commits: &[&'a Commit]) -> BTreeMap<&'a str, Sum<'a>> {
    let mut sums: BTreeMap<&str, Sum> = BTreeMap::new();
    for &commit in commits {
        for file in &commit.files {
            let this = (commit, file.kind);
            sums.entry(&file.path)
                .and_modify(|sum| {
                    sum.last = this;
                    let both = sum.lines.zip(file.lines);
                    sum.lines = both.map(|((a, b), (c, d))| (a + c, b + d));
                })
                .or_insert(Sum {
                    first: this,
                    last: this,
                    lines: file.lines,
                });
        }
    }
    sums
}

impl Sum<'_> {
    /// `None` when the file came and went.
    fn kind(&self) -> Option<ChangeKind> {
        use ChangeKind::{Added, Changed, Deleted};
        match (self.first.1, self.last.1) {
            (Added, Deleted) => None,
            (Added, _) => Some(Added),
            (_, Deleted) => Some(Deleted),
            _ => Some(Changed),
        }
    }

    fn as_check(&self) -> Option<String> {
        Some(match self.kind()? {
            ChangeKind::Added => "new".to_owned(),
            ChangeKind::Deleted => "deleted".to_owned(),
            ChangeKind::Changed => match self.lines {
                // Without a line it is a picture, or only its mode changed.
                None | Some((0, 0)) => "changed".to_owned(),
                Some((added, removed)) => format!("+{added} −{removed}"),
            },
        })
    }

    fn as_test(&self) -> Option<String> {
        match (self.kind()?, self.lines) {
            (ChangeKind::Deleted, _) => Some("deleted".to_owned()),
            (ChangeKind::Changed, Some((_, removed))) if removed > 0 => Some(format!("−{removed}")),
            _ => None,
        }
    }

    fn pictures(&self, repo: &str, path: &str) -> Option<(String, String)> {
        let name = path.to_ascii_lowercase();
        let is_picture = PICTURES.iter().any(|end| name.ends_with(end));
        if !is_picture || self.kind() != Some(ChangeKind::Changed) {
            return None;
        }
        let path = encoded(path);
        let at = |commit: &str| format!("https://github.com/{repo}/raw/{commit}/{path}");
        Some((at(&self.first.0.parent), at(&self.last.0.sha)))
    }
}

/// A file's path as part of an address, with nothing in it that means something there or in HTML.
fn encoded(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// `*` stays inside one folder and `**` crosses folders. Everything else stands for itself.
fn globs(patterns: &[String]) -> GlobSet {
    /// `**` beside other characters: alone, globset takes it there for a `*`.
    const ACROSS: &str = "{*,*/**/*}";
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let folders = pattern.split('/').map(|folder| match folder {
            "**" => folder.to_owned(),
            _ => folder
                .split("**")
                .map(plain)
                .collect::<Vec<_>>()
                .join(ACROSS),
        });
        let glob = folders.collect::<Vec<_>>().join("/");
        match GlobBuilder::new(&glob).literal_separator(true).build() {
            Ok(glob) => {
                set.add(glob);
            }
            Err(error) => tracing::warn!(%pattern, "not a pattern: {error}"),
        }
    }
    set.build().unwrap_or_else(|error| {
        tracing::warn!("cannot look for these patterns: {error}");
        GlobSet::empty()
    })
}

/// A part of a pattern in which only `*` means something.
fn plain(part: &str) -> String {
    let mut out = String::new();
    for c in part.chars() {
        match c {
            '?' | '[' | ']' | '{' | '}' => {
                let _ = write!(out, "[{c}]");
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::green_pr;

    use ChangeKind::{Added, Changed as Edited, Deleted};

    /// Path, kind and lines of a changed file.
    type File<'a> = (&'a str, ChangeKind, Option<(u32, u32)>);

    fn commit(sha: &str, files: &[File]) -> Commit {
        let files = files.iter().map(|(path, kind, lines)| FileChange {
            path: (*path).to_owned(),
            kind: *kind,
            lines: *lines,
        });
        Commit {
            sha: sha.to_owned(),
            parent: format!("before-{sha}"),
            files: files.collect(),
        }
    }

    /// The PR that `sha` merged.
    fn merged(number: u64, sha: &str) -> PullRequest {
        PullRequest {
            merge_commit: Some(sha.to_owned()),
            ..green_pr(number)
        }
    }

    fn watched() -> Watched {
        Watched {
            checks: vec![".github/**".to_owned(), "tests/**/snapshots/**".to_owned()],
            tests: vec!["tests/**".to_owned()],
        }
    }

    /// Whose they are, with each file and what happened to it.
    type Lines<'a> = Vec<(Option<u64>, Vec<(&'a str, &'a str)>)>;

    fn lines(all: &[Changed]) -> Lines<'_> {
        all.iter()
            .map(|one| {
                let files = one.files.iter();
                let files = files.map(|file| (file.path.as_str(), file.what.as_str()));
                (one.issue, files.collect())
            })
            .collect()
    }

    fn matches(pattern: &str, path: &str) -> bool {
        globs(&[pattern.to_owned()]).is_match(path)
    }

    #[test]
    fn a_pattern_knows_one_star_and_two() {
        assert!(matches("tools/check-*", "tools/check-all.sh"));
        assert!(!matches("tools/check-*", "tools/check-all/run.sh"));
        assert!(!matches("tools/check-*", "sub/tools/check-all.sh"));
        assert!(matches(".github/**", ".github/workflows/ci.yml"));
        assert!(matches(
            "tests/**/snapshots/**",
            "tests/a/b/snapshots/c.txt"
        ));
        assert!(matches("tests/**/snapshots/**", "tests/snapshots/c.txt"));
        assert!(matches("**/*.png", "a.png") && matches("**/*.png", "a/b/c.png"));
        assert!(!matches("*.png", "a/b.png"));
        assert!(!matches("tests/**", "Tests/a") && !matches("tests/**", "mytests/a"));
        // Also beside other characters.
        for path in ["tests/render.cpp", "tests/render/a", "tests/render_b/c/d"] {
            assert!(matches("tests/render**", path), "{path}");
        }
        assert!(
            matches("tests/**.png", "tests/a.png") && matches("tests/**.png", "tests/a/b/c.png")
        );
        assert!(
            !matches("tests/**.png", "tests/a/b.txt")
                && !matches("tests/render**", "tests/a/render")
        );
        // Nothing else means anything.
        assert!(matches("a/[x]{y,z}?.ts", "a/[x]{y,z}?.ts"));
        assert!(!matches("a/[x]{y,z}?.ts", "a/xyq.ts"));
        assert!(!matches("!tests/**", "src/a"));
    }

    #[test]
    fn an_issue_that_only_adds_tests_changed_none() {
        let commits = [commit(
            "m1",
            &[
                ("tests/new.cpp", Added, Some((50, 0))),
                ("tests/old.cpp", Edited, Some((9, 0))),
                ("src/a.cpp", Edited, Some((1, 80))),
            ],
        )];
        let pr = merged(17, "m1");
        assert_eq!(changed("o/r", &commits, &[(7, &pr)], &watched()), []);
    }

    #[test]
    fn a_test_shows_when_something_of_it_is_gone_and_a_check_with_any_change() {
        let commits = [commit(
            "m1",
            &[
                ("tests/a.cpp", Edited, Some((3, 7))),
                ("tests/b.cpp", Deleted, Some((0, 40))),
                (".github/ci.yml", Edited, Some((4, 1))),
                ("tests/x/snapshots/new.txt", Added, Some((9, 0))),
                ("tests/x/snapshots/old.txt", Deleted, Some((0, 9))),
                ("tests/x/snapshots/mode.sh", Edited, Some((0, 0))),
            ],
        )];
        let pr = merged(17, "m1");
        let all = changed("o/r", &commits, &[(7, &pr)], &watched());
        let files = vec![
            (".github/ci.yml", "+4 −1"),
            ("tests/x/snapshots/mode.sh", "changed"),
            ("tests/x/snapshots/new.txt", "new"),
            ("tests/x/snapshots/old.txt", "deleted"),
            ("tests/a.cpp", "−7"),
            ("tests/b.cpp", "deleted"),
        ];
        assert_eq!(lines(&all), [(Some(7), files)]);
        assert_eq!(all[0].commits, [""; 0], "its PR says which");
        assert_eq!(
            changed("o/r", &commits, &[(7, &pr)], &Watched::default()),
            []
        );
    }

    #[test]
    fn a_changed_picture_has_its_addresses_at_both_commits() {
        let commits = [commit(
            "m1",
            &[
                ("tests/snapshots/a b#1.PNG", Edited, None),
                ("tests/snapshots/new.png", Added, None),
                ("tests/snapshots/old.png", Deleted, None),
                ("tests/snapshots/data.bin", Edited, None),
            ],
        )];
        let pr = merged(17, "m1");
        let all = changed("o/r", &commits, &[(7, &pr)], &watched());
        let pictures: Vec<_> = all[0]
            .files
            .iter()
            .filter_map(|on| on.pictures.as_ref())
            .collect();
        let at =
            |commit| format!("https://github.com/o/r/raw/{commit}/tests/snapshots/a%20b%231.PNG");
        assert_eq!(pictures, [&(at("before-m1"), at("m1"))]);
        assert_eq!(all[0].files[0].what, "changed");
    }

    #[test]
    fn a_commit_that_no_issue_brought_is_the_own_works() {
        let commits = [
            commit("m8", &[(".github/a.yml", Edited, Some((1, 1)))]),
            // The default branch came in.
            commit("d1", &[]),
            commit("0123456789", &[(".github/b.yml", Added, Some((1, 0)))]),
            commit("abcdef0123", &[("src/a.cpp", Edited, Some((1, 1)))]),
            commit("m7", &[(".github/c.yml", Edited, Some((2, 0)))]),
        ];
        let (seven, eight) = (merged(17, "m7"), merged(18, "m8"));
        // #7 landed last, and its first PR has no commit any more.
        let gone = merged(16, "elsewhere");
        let landed = [(8, &eight), (7, &gone), (7, &seven)];
        let all = changed("o/r", &commits, &landed, &watched());
        assert_eq!(
            lines(&all),
            [
                (Some(8), vec![(".github/a.yml", "+1 −1")]),
                (Some(7), vec![(".github/c.yml", "+2 −0")]),
                (None, vec![(".github/b.yml", "new")]),
            ]
        );
        assert_eq!(all[2].commits, ["0123456"], "only the one that changed it");
        assert_eq!(changed("o/r", &commits[1..2], &[], &watched()), []);
    }

    #[test]
    fn several_commits_that_change_a_file_are_one_change() {
        let png = "tests/snapshots/a.png";
        let commits = [
            commit(
                "c1",
                &[
                    (".github/a", Edited, Some((1, 2))),
                    (".github/came", Added, Some((5, 0))),
                    (".github/went", Added, Some((5, 0))),
                    ("tests/new", Added, Some((5, 0))),
                    ("tests/back", Deleted, Some((0, 5))),
                    (png, Edited, None),
                ],
            ),
            commit(
                "c2",
                &[
                    (".github/a", Edited, Some((3, 4))),
                    (".github/came", Edited, Some((1, 1))),
                    (".github/went", Deleted, Some((0, 5))),
                    ("tests/new", Edited, Some((0, 2))),
                    ("tests/back", Added, Some((4, 0))),
                    (png, Edited, None),
                ],
            ),
        ];
        let all = changed("o/r", &commits, &[], &watched());
        let files = vec![
            (".github/a", "+4 −6"),
            (".github/came", "new"),
            (png, "changed"),
            ("tests/back", "−5"),
        ];
        assert_eq!(lines(&all), [(None, files)]);
        let (before, after) = all[0].files[2].pictures.as_ref().unwrap();
        assert!(before.contains("/raw/before-c1/") && after.contains("/raw/c2/"));
        assert_eq!(all[0].commits, ["c1", "c2"]);
    }

    #[test]
    fn a_long_line_is_cut_and_the_checks_stay() {
        let names: Vec<String> = (0..30).map(|n| format!("tests/{n:02}")).collect();
        let mut files: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), Deleted, Some((0, 1))))
            .collect();
        files.push(("tests/z/snapshots/a", Edited, Some((1, 1))));
        let all = changed("o/r", &[commit("c1", &files)], &[], &watched());
        assert_eq!((all[0].files.len(), all[0].more), (MOST_FILES, 11));
        assert_eq!(all[0].files[0].path, "tests/z/snapshots/a");
    }
}
