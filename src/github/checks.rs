//! What the checks on a commit say together.
//!
//! GitHub's own sum counts a cancelled check as a failure for good, also when a newer run on the
//! same commit passed. A workflow with `cancel-in-progress` leaves such checks whenever two things
//! happen to a PR in a row, such as a push and then that it gets ready.

use std::collections::HashMap;

use serde::Deserialize;

use super::CiStatus;

/// GitHub's `StatusCheckRollup`: the checks on a commit, 100 at most.
#[derive(Deserialize)]
pub(super) struct Rollup {
    /// GitHub's own sum.
    state: String,
    contexts: Contexts,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contexts {
    total_count: usize,
    nodes: Vec<Check>,
}

/// A check, or a commit status, the older kind, which only has a `state`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Check {
    state: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    check_suite: Option<CheckSuite>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckSuite {
    /// Only GitHub Actions has these.
    workflow_run: Option<WorkflowRun>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRun {
    /// Counts up for each workflow. A run that is started again keeps its number, and GitHub
    /// leaves out what it said before.
    run_number: u64,
    event: String,
    workflow: Workflow,
}

#[derive(Deserialize)]
struct Workflow {
    /// Two workflows may have the same name.
    id: String,
}

/// What one check says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    Passed,
    Failed,
    Cancelled,
    /// It has not ended, or not begun.
    Runs,
    Skipped,
}

/// GitHub's own sum of the checks on a commit.
pub(super) fn summed(state: &str) -> CiStatus {
    match state {
        "SUCCESS" => CiStatus::Success,
        "FAILURE" | "ERROR" => CiStatus::Failure,
        _ => CiStatus::Pending,
    }
}

impl Rollup {
    /// The combined status of the checks.
    ///
    /// The newest run of a workflow for the same event replaces the older ones as a whole. One by
    /// one would not do: a run that was cancelled early leaves checks under names the next run
    /// never uses (`Windows (${{ matrix.config }})`), and a failed last job that the next run
    /// only makes at its end. A skipped check says nothing, so a run that skipped everything
    /// replaces none.
    pub(super) fn status(&self) -> CiStatus {
        let checks = &self.contexts.nodes;
        if checks.is_empty() || checks.len() < self.contexts.total_count {
            return summed(&self.state);
        }
        let said = checks.iter().map(|check| (check.run(), check.said()));
        let said: Vec<_> = said.filter(|(_, said)| *said != Said::Skipped).collect();
        let mut newest: HashMap<(&str, &str), u64> = HashMap::new();
        for run in said.iter().filter_map(|(run, _)| *run) {
            let number = newest.entry(run.kind()).or_default();
            *number = run.run_number.max(*number);
        }
        let any = |what: Said| {
            said.iter().any(|(run, said)| {
                *said == what && run.is_none_or(|run| newest[&run.kind()] == run.run_number)
            })
        };
        if any(Said::Failed) {
            CiStatus::Failure
        } else if any(Said::Runs) {
            CiStatus::Pending
        } else if any(Said::Cancelled) {
            // Only once nothing runs any more: a run that was cancelled for a newer one still
            // does its last job, and the newer one shows after that.
            CiStatus::Failure
        } else {
            CiStatus::Success
        }
    }
}

impl WorkflowRun {
    /// What a newer run has to share to replace this one.
    fn kind(&self) -> (&str, &str) {
        (&self.workflow.id, &self.event)
    }
}

impl Check {
    fn run(&self) -> Option<&WorkflowRun> {
        self.check_suite.as_ref()?.workflow_run.as_ref()
    }

    fn said(&self) -> Said {
        if let Some(state) = &self.state {
            return match state.as_str() {
                "SUCCESS" => Said::Passed,
                "FAILURE" | "ERROR" => Said::Failed,
                _ => Said::Runs,
            };
        }
        if self.status.as_deref() != Some("COMPLETED") {
            return Said::Runs;
        }
        match self.conclusion.as_deref() {
            Some("SUCCESS" | "NEUTRAL") => Said::Passed,
            Some("SKIPPED") => Said::Skipped,
            Some("CANCELLED") => Said::Cancelled,
            // Timed out, wants something, or one GitHub adds later: not green.
            _ => Said::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// The checks of three commits as GitHub gave them, with other names and some left out. A
    /// draft's run that was cancelled in its first job; a PR that got ready on the commit of its
    /// draft, so a run follows one that skipped nearly all; and one of a public repository whose
    /// spelling check was cancelled for a newer run and passed there.
    const CHECKS: &str = include_str!("../../tests/fixtures/github/checks.json");

    fn recorded(name: &str) -> Value {
        let mut all: Value = serde_json::from_str(CHECKS).unwrap();
        all[name].take()
    }

    fn status(rollup: &Value) -> CiStatus {
        let rollup: Rollup = serde_json::from_value(rollup.clone()).unwrap();
        rollup.status()
    }

    /// These checks, with the wrong sum.
    fn sum(checks: Vec<Value>, state: &str) -> CiStatus {
        status(&json!({
            "state": state,
            "contexts": { "totalCount": checks.len(), "nodes": checks },
        }))
    }

    /// The nodes of `rollup` that `run` made.
    fn of_run(rollup: &Value, run: u64) -> Vec<Value> {
        let nodes = rollup["contexts"]["nodes"].as_array().unwrap().iter();
        let made = |node: &&Value| node["checkSuite"]["workflowRun"]["runNumber"] == run;
        nodes.filter(made).cloned().collect()
    }

    /// A check of run `run` of workflow `workflow` with this conclusion, or `None` while it runs.
    fn check(workflow: &str, run: u64, conclusion: Option<&str>) -> Value {
        json!({
            "status": if conclusion.is_some() { "COMPLETED" } else { "IN_PROGRESS" },
            "conclusion": conclusion,
            "checkSuite": { "workflowRun": {
                "runNumber": run, "event": "pull_request", "workflow": { "id": workflow },
            } },
        })
    }

    #[test]
    fn a_cancelled_run_that_a_newer_one_replaced_is_no_failure() {
        let replaced = recorded("replaced");
        assert_eq!(replaced["state"], "FAILURE", "what GitHub says for good");
        assert_eq!(status(&replaced), CiStatus::Success);
    }

    #[test]
    fn a_cancelled_run_that_nothing_replaced_is_a_failure() {
        assert_eq!(status(&recorded("cancelled")), CiStatus::Failure);
        // Also without the job at its end that says so.
        let alone = vec![check("W_1", 7, Some("CANCELLED"))];
        assert_eq!(sum(alone, "SUCCESS"), CiStatus::Failure);
        let both = vec![
            check("W_1", 7, Some("SUCCESS")),
            check("W_1", 8, Some("CANCELLED")),
        ];
        assert_eq!(sum(both, "SUCCESS"), CiStatus::Failure, "the newest counts");
    }

    /// The draft's run is cancelled when the PR gets ready. The next one has other names for the
    /// jobs of a matrix, and makes its last job only once the others are through.
    #[test]
    fn a_newer_run_replaces_all_that_a_cancelled_one_left() {
        let cancelled = of_run(&recorded("cancelled"), 1211);
        assert_eq!(cancelled.len(), 6);
        let ready = of_run(&recorded("draft_then_ready"), 1256);
        let with = |newer: &[Value]| sum([cancelled.as_slice(), newer].concat(), "FAILURE");
        assert_eq!(with(&ready), CiStatus::Success);

        let mut first = ready[0].clone();
        first["conclusion"] = Value::Null;
        first["status"] = json!("QUEUED");
        assert_eq!(with(&[first]), CiStatus::Pending);
        let mut red = ready.clone();
        red[3]["conclusion"] = json!("FAILURE");
        assert_eq!(with(&red), CiStatus::Failure);
    }

    /// The newer run shows only once the cancelled one is over, which still does its last job.
    #[test]
    fn a_cancelled_check_is_no_failure_while_others_run() {
        let mut cancelled = of_run(&recorded("cancelled"), 1211);
        let last = cancelled.last_mut().unwrap();
        last["conclusion"] = Value::Null;
        last["status"] = json!("IN_PROGRESS");
        assert_eq!(sum(cancelled, "FAILURE"), CiStatus::Pending);
        // A real failure is one at once.
        let red = vec![
            check("W_1", 7, Some("FAILURE")),
            check("W_1", 7, Some("CANCELLED")),
            check("W_1", 7, None),
        ];
        assert_eq!(sum(red, "PENDING"), CiStatus::Failure);
    }

    #[test]
    fn a_run_replaces_only_older_ones_of_its_workflow_and_event() {
        let red = || check("W_1", 7, Some("FAILURE"));
        let green = |workflow, run| check(workflow, run, Some("SUCCESS"));
        assert_eq!(sum(vec![red(), green("W_1", 8)], "x"), CiStatus::Success);
        for other in [green("W_1", 6), green("W_2", 8), green("W_1", 7)] {
            assert_eq!(sum(vec![red(), other], "x"), CiStatus::Failure);
        }
        let mut push = green("W_1", 8);
        push["checkSuite"]["workflowRun"]["event"] = json!("push");
        assert_eq!(sum(vec![red(), push], "x"), CiStatus::Failure);
        // The check of an app has no run: nothing replaces it.
        let mut app = red();
        app["checkSuite"]["workflowRun"] = Value::Null;
        assert_eq!(sum(vec![app, green("W_1", 8)], "x"), CiStatus::Failure);
    }

    #[test]
    fn a_skipped_check_says_nothing() {
        assert_eq!(status(&recorded("draft_then_ready")), CiStatus::Success);
        // As when a label starts the workflow, which then has nothing to do.
        let skipped = |run| check("W_1", run, Some("SKIPPED"));
        let red = vec![check("W_1", 7, Some("FAILURE")), skipped(8)];
        assert_eq!(sum(red, "x"), CiStatus::Failure);
        assert_eq!(sum(vec![skipped(8)], "x"), CiStatus::Success);
    }

    #[test]
    fn every_kind_of_result_counts_as_what_it_is() {
        let ended = |conclusion| sum(vec![check("W_1", 1, Some(conclusion))], "x");
        assert_eq!(ended("NEUTRAL"), CiStatus::Success);
        for red in ["TIMED_OUT", "ACTION_REQUIRED", "STARTUP_FAILURE", "NEW"] {
            assert_eq!(ended(red), CiStatus::Failure, "{red}");
        }
        let status = |state: &str| sum(vec![json!({ "state": state })], "x");
        assert_eq!(status("SUCCESS"), CiStatus::Success);
        assert_eq!(status("ERROR"), CiStatus::Failure);
        assert_eq!(status("EXPECTED"), CiStatus::Pending);
    }

    #[test]
    fn with_more_checks_than_are_read_githubs_own_sum_counts() {
        let mut many = recorded("replaced");
        many["contexts"]["totalCount"] = json!(101);
        assert_eq!(status(&many), CiStatus::Failure);
        many["state"] = json!("EXPECTED");
        assert_eq!(status(&many), CiStatus::Pending);
        assert_eq!(sum(Vec::new(), "SUCCESS"), CiStatus::Success);
    }
}
