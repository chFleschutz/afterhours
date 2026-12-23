//! Which PR belongs to which issue, and where an issue's PR merges. Pure functions of what one
//! read of GitHub and the run log say.
//!
//! GitHub itself links a PR to the issues its text closes only when the PR merges into the
//! default branch. The PRs of a round merge into the round's branch, so the driver looks at the
//! run log and at the text too.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{PrState, PullRequest, Snapshot};

/// What the driver knows and GitHub does not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Known {
    /// The issues that ran on a branch, by the branch's name.
    pub branches: BTreeMap<String, BTreeSet<u64>>,
    /// The branch of each open round, by the title of its milestone.
    pub rounds: BTreeMap<String, String>,
    /// The branches of all rounds, also of those that are over. Their PRs are no issue's.
    pub round_branches: BTreeSet<String>,
    /// The issues that were switched on by themselves: their PRs merge into the default branch
    /// although their milestone has an open round.
    pub singles: BTreeSet<u64>,
}

/// Gives every issue of the snapshot its PRs, its target and whether it landed, and every PR
/// its issues ([`PullRequest::closes`]), closed ones too.
///
/// A PR from a fork belongs to no issue: anyone can open one. Nor does the PR of a round's
/// branch, whose text names every issue of the round. Another one belongs to an issue when its
/// head is a branch the issue ran on, when its text closes the issue, or when GitHub says so.
pub fn link_prs(snapshot: &mut Snapshot, known: &Known) {
    let mut linked: HashMap<u64, Vec<PullRequest>> = HashMap::new();
    for pr in &mut snapshot.prs {
        if pr.from_fork || known.is_round(&pr.head_branch) {
            pr.closes.clear();
            continue;
        }
        pr.closes = issues_of(pr, known).into_iter().collect();
        for number in &pr.closes {
            linked.entry(*number).or_default().push(pr.clone());
        }
    }
    for issue in &mut snapshot.issues {
        let milestone = issue.milestone.as_ref();
        let round = milestone.and_then(|title| known.rounds.get(title));
        issue.pull_requests = linked.remove(&issue.number).unwrap_or_default();
        issue.landed = issue.open
            && round.is_some_and(|branch| {
                let mut prs = issue.pull_requests.iter();
                prs.any(|pr| pr.state == PrState::Merged && pr.base_branch == *branch)
            });
        issue.target = round
            .filter(|_| !known.singles.contains(&issue.number))
            .unwrap_or(&snapshot.repo.default_branch)
            .clone();
    }
}

impl Known {
    fn is_round(&self, branch: &str) -> bool {
        self.round_branches.contains(branch) || self.rounds.values().any(|round| round == branch)
    }
}

/// The issues `pr` belongs to.
fn issues_of(pr: &PullRequest, known: &Known) -> BTreeSet<u64> {
    let mut issues = closing_numbers(&pr.body);
    issues.extend(&pr.closes);
    issues.extend(known.branches.get(&pr.head_branch).into_iter().flatten());
    issues
}

/// The issues of the same repository that a PR's text closes: `Closes #7`, `fixed: #8`. Like
/// GitHub it looks at neither comments nor code, where a template explains the very words.
pub fn closing_numbers(text: &str) -> BTreeSet<u64> {
    let text = shown(text);
    let mut numbers = BTreeSet::new();
    let mut closes = false;
    for word in text.split_whitespace() {
        if closes {
            numbers.extend(issue_number(word));
        }
        closes = is_closing_word(word);
    }
    numbers
}

/// `Closes`, `(fixes:` and the like. Not `prefixes` or `foreclosed`.
pub(crate) fn is_closing_word(word: &str) -> bool {
    const CLOSING: [&str; 9] = [
        "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
    ];
    let word = word.strip_suffix(':').unwrap_or(word);
    let last = word
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next();
    last.is_some_and(|last| {
        CLOSING
            .iter()
            .any(|closing| last.eq_ignore_ascii_case(closing))
    })
}

/// 7 for `#7`, `#7,` and `#7)`, but nothing for `#7a`.
fn issue_number(word: &str) -> Option<u64> {
    let rest = word.strip_prefix('#')?;
    let end = rest.find(|c: char| !c.is_ascii_digit());
    let (digits, after) = rest.split_at(end.unwrap_or(rest.len()));
    if after.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    digits.parse().ok()
}

/// The text without HTML comments and code.
fn shown(text: &str) -> String {
    let mut rest = text;
    let mut open = String::new();
    while let Some(start) = rest.find("<!--") {
        open.push_str(&rest[..start]);
        // An unfinished comment hides everything after it.
        rest = match rest[start..].find("-->") {
            Some(end) => &rest[start + end + "-->".len()..],
            None => "",
        };
    }
    open.push_str(rest);

    let mut shown = String::new();
    let mut fence = None;
    for line in open.lines() {
        let start = line.trim_start();
        let mark = ["```", "~~~"].into_iter().find(|m| start.starts_with(m));
        match (fence, mark) {
            (None, Some(mark)) => fence = Some(mark),
            (Some(open), Some(mark)) if open == mark => fence = None,
            (Some(_), _) => {}
            (None, None) => {
                let parts: Vec<&str> = line.split('`').collect();
                for (index, part) in parts.iter().enumerate() {
                    // The last backtick of an odd number of them starts no code.
                    if index % 2 == 0 || index + 1 == parts.len() {
                        shown.push_str(part);
                    } else {
                        shown.push_str(" code ");
                    }
                }
                shown.push('\n');
            }
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::{green_pr, issue, snapshot};

    const ROUND: &str = "milestone/m1-first-things";

    fn numbers(text: &str) -> Vec<u64> {
        closing_numbers(text).into_iter().collect()
    }

    #[test]
    fn a_closing_word_before_the_number_closes_the_issue() {
        for text in [
            "Closes #7",
            "closes #7.",
            "CLOSED #7",
            "This change (fix #7) is small",
            "fixes: #7",
            "Fixed\n#7",
            "resolve #7, and more",
            "Some text.\n\n- Resolves #7\n- Resolved #7",
            "auto-closes #7",
        ] {
            assert_eq!(numbers(text), [7], "{text:?}");
        }
        assert_eq!(numbers("Closes #7, closes #8 and fixes #9"), [7, 8, 9]);
        // GitHub takes the first one only.
        assert_eq!(numbers("Closes #7, #8"), [7]);
    }

    #[test]
    fn anything_else_closes_nothing() {
        for text in [
            "",
            "#7",
            "See #7",
            "prefixes #7",
            "Closes 7",
            "Closes the bug of #7",
            "Closes #7a",
            "Closes #",
            "Closes o/other#7",
            "<!-- Closes #7 -->",
            "<!-- write\nCloses #7\nhere",
            "Write `Closes #7` here",
            "```\nCloses #7\n```",
            "~~~md\n```\nCloses #7\n~~~",
        ] {
            assert_eq!(numbers(text), Vec::<u64>::new(), "{text:?}");
        }
        assert_eq!(numbers("<!-- the issue -->\nCloses #7"), [7]);
        assert_eq!(numbers("```\nx\n```\nCloses #7"), [7]);
        assert_eq!(numbers("a ` tick, closes #7"), [7]);
    }

    /// An open PR on `head` into `base`.
    fn pr(number: u64, head: &str, base: &str) -> PullRequest {
        PullRequest {
            head_branch: head.to_owned(),
            base_branch: base.to_owned(),
            ..green_pr(number)
        }
    }

    fn linked(issues: &[u64], prs: Vec<PullRequest>, known: &Known) -> Vec<Vec<u64>> {
        let issues = issues.iter().map(|&number| issue(number, "owner"));
        let mut read = snapshot(issues.collect(), prs);
        link_prs(&mut read, known);
        let prs = |issue: &crate::github::Issue| -> Vec<u64> {
            issue.pull_requests.iter().map(|pr| pr.number).collect()
        };
        read.issues.iter().map(prs).collect()
    }

    #[test]
    fn a_pr_belongs_to_the_issue_whose_branch_it_is_on() {
        let known = Known {
            branches: BTreeMap::from([("feat/a".to_owned(), BTreeSet::from([1]))]),
            ..Known::default()
        };
        let prs = vec![pr(9, "feat/a", ROUND), pr(10, "feat/b", ROUND)];
        assert_eq!(linked(&[1, 2], prs, &known), [vec![9], vec![]]);
    }

    #[test]
    fn a_pr_belongs_to_the_issues_its_text_or_github_names() {
        let mut by_text = pr(9, "feat/a", ROUND);
        by_text.body = "Closes #1, closes #2".to_owned();
        let mut by_github = pr(10, "feat/b", "main");
        by_github.closes = vec![2];
        assert_eq!(
            linked(&[1, 2], vec![by_text, by_github], &Known::default()),
            [vec![9], vec![9, 10]]
        );
    }

    #[test]
    fn a_pr_knows_its_issues_also_when_they_are_closed() {
        let known = Known {
            branches: BTreeMap::from([("feat/a".to_owned(), BTreeSet::from([3]))]),
            round_branches: BTreeSet::from([ROUND.to_owned()]),
            ..Known::default()
        };
        let mut merged = pr(9, "feat/a", ROUND);
        merged.state = PrState::Merged;
        merged.body = "Closes #1".to_owned();
        let mut rounds = pr(10, ROUND, "main");
        rounds.closes = vec![1];
        let mut read = snapshot(Vec::new(), vec![merged, rounds]);
        link_prs(&mut read, &known);
        assert_eq!(read.prs[0].closes, [1, 3]);
        assert_eq!(read.prs[1].closes, [0; 0]);
    }

    #[test]
    fn a_pr_belongs_once_to_an_issue_that_several_signs_name() {
        let known = Known {
            branches: BTreeMap::from([("feat/a".to_owned(), BTreeSet::from([1]))]),
            ..Known::default()
        };
        let mut all = pr(9, "feat/a", "main");
        all.body = "Closes #1".to_owned();
        all.closes = vec![1];
        assert_eq!(linked(&[1], vec![all], &known), [vec![9]]);
    }

    #[test]
    fn a_rounds_pr_and_one_from_a_fork_belong_to_no_issue() {
        let mut rounds = pr(9, ROUND, "main");
        rounds.body = "Closes #1".to_owned();
        rounds.closes = vec![1];
        let open = Known {
            rounds: BTreeMap::from([("M1".to_owned(), ROUND.to_owned())]),
            ..Known::default()
        };
        let over = Known {
            round_branches: BTreeSet::from([ROUND.to_owned()]),
            ..Known::default()
        };
        assert_eq!(linked(&[1], vec![rounds.clone()], &open), [vec![0; 0]]);
        assert_eq!(linked(&[1], vec![rounds], &over), [vec![0; 0]]);

        let mut fork = pr(10, "feat/a", "main");
        fork.from_fork = true;
        fork.closes = vec![1];
        let known = Known {
            branches: BTreeMap::from([("feat/a".to_owned(), BTreeSet::from([1]))]),
            ..Known::default()
        };
        assert_eq!(linked(&[1], vec![fork], &known), [vec![0; 0]]);
    }

    #[test]
    fn an_issue_merges_into_its_round_unless_it_was_switched_on_by_itself() {
        let mut elsewhere = issue(3, "owner");
        elsewhere.milestone = Some("M2".to_owned());
        let mut loose = issue(4, "owner");
        loose.milestone = None;
        let mut read = snapshot(
            vec![issue(1, "owner"), issue(2, "owner"), elsewhere, loose],
            Vec::new(),
        );
        read.repo.default_branch = "trunk".to_owned();
        let known = Known {
            rounds: BTreeMap::from([("M1".to_owned(), ROUND.to_owned())]),
            singles: BTreeSet::from([2]),
            ..Known::default()
        };
        link_prs(&mut read, &known);
        let targets: Vec<&str> = read.issues.iter().map(|i| i.target.as_str()).collect();
        assert_eq!(targets, [ROUND, "trunk", "trunk", "trunk"]);
    }

    #[test]
    fn an_issue_landed_once_its_pr_merged_into_the_open_round() {
        let landed = |state, base: &str, rounds: &[(&str, &str)]| {
            let mut own = pr(9, "feat/a", base);
            own.body = "Closes #1".to_owned();
            own.state = state;
            let mut read = snapshot(vec![issue(1, "owner")], vec![own]);
            let known = Known {
                rounds: rounds
                    .iter()
                    .map(|&(title, branch)| (title.to_owned(), branch.to_owned()))
                    .collect(),
                ..Known::default()
            };
            link_prs(&mut read, &known);
            read.issues[0].landed
        };
        let open = [("M1", ROUND)];
        assert!(landed(PrState::Merged, ROUND, &open));
        assert!(!landed(PrState::Open, ROUND, &open));
        assert!(!landed(PrState::Merged, "main", &open));
        // The round before is over: the issue is free for the next one.
        assert!(!landed(
            PrState::Merged,
            ROUND,
            &[("M1", "milestone/m1-first-things-2")]
        ));
        assert!(!landed(PrState::Merged, ROUND, &[]));
    }
}
