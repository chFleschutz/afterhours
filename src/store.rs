//! The run log in SQLite: the run (milestone, run state, consecutive failures), each step's
//! session id and worktree, and the "needs you" items, so a restarted daemon shows the same
//! dashboard and can pick up where it stopped. Session transcripts are files beside it.
//!
//! Design doc: "Safety and failures" (the driver or PC dies mid-issue) and "Stack and
//! structure" (Run log).
//!
//! A "needs you" item keeps its issue's number, title and URL; the PR link and note are
//! GitHub's to fill in again.
//!
//! One [`Store`] holds one connection. The driver task owns it and calls it through
//! `spawn_blocking`, so a slow disk never stalls the async runtime.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::model::{DashboardState, IssueRef, NeedsYouItem, NeedsYouKind, RunState, Step};

/// File name of the database inside the data directory.
pub const DB_FILE: &str = "afterhours.db";
/// Folder inside the data directory where the runner writes session transcripts.
pub const TRANSCRIPTS_DIR: &str = "transcripts";

/// The schema, one entry per version. Entry `i` takes a database from version `i` to
/// `i + 1`; `PRAGMA user_version` holds the version reached. Never edit a released entry:
/// add a new one.
const MIGRATIONS: &[&str] = &[
    // 1: the run, its steps and the "needs you" items.
    "CREATE TABLE run (
         id                   INTEGER PRIMARY KEY CHECK (id = 1),
         milestone            TEXT,
         run_state            TEXT    NOT NULL,
         consecutive_failures INTEGER NOT NULL DEFAULT 0
     );
     INSERT INTO run (id, milestone, run_state) VALUES (1, NULL, 'idle');
     CREATE TABLE steps (
         id         INTEGER PRIMARY KEY,
         issue      INTEGER NOT NULL,
         step       TEXT    NOT NULL,
         attempt    INTEGER NOT NULL,
         session_id TEXT,
         worktree   TEXT,
         branch     TEXT,
         started_at INTEGER NOT NULL,
         ended_at   INTEGER,
         outcome    TEXT
     );
     CREATE INDEX steps_issue ON steps (issue);
     CREATE TABLE needs_you (
         id       INTEGER PRIMARY KEY,
         issue    INTEGER NOT NULL,
         title    TEXT    NOT NULL,
         url      TEXT    NOT NULL,
         reason   TEXT    NOT NULL,
         resolved INTEGER NOT NULL DEFAULT 0
     );",
    // 2: what kind of item it is, told from the reasons version 1 wrote.
    "ALTER TABLE needs_you ADD COLUMN kind TEXT NOT NULL DEFAULT 'failed';
     UPDATE needs_you SET kind = CASE
         WHEN reason = 'stopped by the owner'                  THEN 'stopped'
         WHEN reason LIKE 'stopped with a question%'           THEN 'question'
         WHEN reason LIKE 'two failures in a row%'             THEN 'paused'
         WHEN reason LIKE 'worktree kept after the merge%'     THEN 'worktree_kept'
         WHEN reason LIKE 'cannot merge PR #%'                 THEN 'merge_refused'
         ELSE 'failed'
     END;",
];

/// The schema version a fully migrated database has.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// The run as the store keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunRecord {
    pub milestone: Option<String>,
    pub run_state: RunState,
    /// Issues in a row that ended without a green PR. Two pause the pipeline.
    pub consecutive_failures: u32,
}

/// How a step ended, as the driver learns it from GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// An open PR is linked to the issue.
    Done,
    /// The session stopped with a question for the owner.
    Stopped,
    /// Neither: the step failed.
    Failed,
    /// The owner's Stop ended it.
    Killed,
}

/// A step to record when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewStep {
    pub issue: u64,
    pub step: Step,
    pub attempt: u32,
    pub session_id: Option<String>,
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    /// Unix seconds.
    pub started_at: u64,
}

/// A recorded step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRecord {
    pub id: i64,
    pub issue: u64,
    pub step: Step,
    pub attempt: u32,
    pub session_id: Option<String>,
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    /// Unix seconds.
    pub started_at: u64,
    /// Unix seconds; `None` while the step runs or when it was interrupted.
    pub ended_at: Option<u64>,
    pub outcome: Option<Outcome>,
}

/// The run log.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens the store in a data directory: creates the directory and its `transcripts/`
    /// folder, then opens (or creates) `afterhours.db` and migrates it.
    pub fn open_data_dir(dir: &Path) -> anyhow::Result<Self> {
        let transcripts = dir.join(TRANSCRIPTS_DIR);
        fs::create_dir_all(&transcripts)
            .with_context(|| format!("cannot create {}", transcripts.display()))?;
        Self::open(&dir.join(DB_FILE))
    }

    /// Opens (or creates) a database file and migrates it.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open the run log {}", path.display()))?;
        Self::from_connection(conn)
            .with_context(|| format!("cannot use the run log {}", path.display()))
    }

    /// A fresh, migrated database in memory, for tests.
    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    /// A named in-memory database that every connection opened with the same name shares
    /// while at least one stays open. Tests use it to simulate a restart.
    #[cfg(test)]
    pub(crate) fn open_shared_memory(name: &str) -> anyhow::Result<Self> {
        let conn = Connection::open(format!("file:{name}?mode=memory&cache=shared"))?;
        // Without this, a test that reads the log locks the driver's writes out.
        conn.pragma_update(None, "read_uncommitted", true)?;
        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> anyhow::Result<Self> {
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// The schema version of the open database.
    pub fn schema_version(&self) -> anyhow::Result<u32> {
        schema_version(&self.conn)
    }

    // --- The run ---

    pub fn load_run(&self) -> anyhow::Result<RunRecord> {
        let (milestone, run_state, failures) = self.conn.query_row(
            "SELECT milestone, run_state, consecutive_failures FROM run WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            },
        )?;
        Ok(RunRecord {
            milestone,
            run_state: parse_run_state(&run_state)?,
            consecutive_failures: failures,
        })
    }

    pub fn save_run(&mut self, run: &RunRecord) -> anyhow::Result<()> {
        save_run(&self.conn, run)
    }

    /// Sets the count of issues in a row that ended without a green PR.
    pub fn save_failures(&mut self, failures: u32) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE run SET consecutive_failures = ?1 WHERE id = 1",
            [failures],
        )?;
        Ok(())
    }

    // --- Steps ---

    /// The number of the next attempt at `step` of `issue`: one more than the highest so
    /// far, so an issue taken again counts on and its transcripts get new files.
    pub fn next_attempt(&self, issue: u64, step: Step) -> anyhow::Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(attempt), 0) + 1 FROM steps WHERE issue = ?1 AND step = ?2",
            params![to_sql_u64(issue)?, step_name(step)],
            |row| row.get(0),
        )?)
    }

    /// The newest step of every issue in the run log: where each one got to.
    pub fn last_steps(&self) -> anyhow::Result<HashMap<u64, StepRecord>> {
        let mut statement = self.conn.prepare(&format!(
            "{STEP_COLUMNS} WHERE id IN (SELECT MAX(id) FROM steps GROUP BY issue)"
        ))?;
        let rows = statement.query_map([], RawStep::from_row)?;
        rows.map(|raw| {
            let record = raw?.into_record()?;
            Ok((record.issue, record))
        })
        .collect()
    }

    /// Records a step as it starts and returns its id.
    pub fn start_step(&mut self, step: &NewStep) -> anyhow::Result<i64> {
        self.conn.execute(
            "INSERT INTO steps (issue, step, attempt, session_id, worktree, branch, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                to_sql_u64(step.issue)?,
                step_name(step.step),
                step.attempt,
                step.session_id,
                step.worktree.as_deref().map(path_text).transpose()?,
                step.branch,
                to_sql_u64(step.started_at)?,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Records the session id once the runner knows it.
    pub fn set_session_id(&mut self, step_id: i64, session_id: &str) -> anyhow::Result<()> {
        let changed = self.conn.execute(
            "UPDATE steps SET session_id = ?2 WHERE id = ?1",
            params![step_id, session_id],
        )?;
        expect_one(changed, step_id)
    }

    /// Records how and when a step ended.
    pub fn end_step(
        &mut self,
        step_id: i64,
        ended_at: u64,
        outcome: Outcome,
    ) -> anyhow::Result<()> {
        let changed = self.conn.execute(
            "UPDATE steps SET ended_at = ?2, outcome = ?3 WHERE id = ?1",
            params![step_id, to_sql_u64(ended_at)?, outcome_name(outcome)],
        )?;
        expect_one(changed, step_id)
    }

    /// Every step of an issue, oldest first.
    pub fn steps_for_issue(&self, issue: u64) -> anyhow::Result<Vec<StepRecord>> {
        let mut statement = self
            .conn
            .prepare(&format!("{STEP_COLUMNS} WHERE issue = ?1 ORDER BY id"))?;
        let rows = statement.query_map([to_sql_u64(issue)?], RawStep::from_row)?;
        rows.map(|raw| raw?.into_record()).collect()
    }

    /// The newest `limit` steps, of one issue or of all, newest first.
    pub fn recent_steps(&self, issue: Option<u64>, limit: u32) -> anyhow::Result<Vec<StepRecord>> {
        let issue = issue.map(to_sql_u64).transpose()?;
        let mut statement = self.conn.prepare(&format!(
            "{STEP_COLUMNS} WHERE ?1 IS NULL OR issue = ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = statement.query_map(params![issue, limit], RawStep::from_row)?;
        rows.map(|raw| raw?.into_record()).collect()
    }

    /// The newest step that has not ended: the one a restart would resume.
    pub fn unfinished_step(&self) -> anyhow::Result<Option<StepRecord>> {
        self.conn
            .query_row(
                &format!("{STEP_COLUMNS} WHERE ended_at IS NULL ORDER BY id DESC LIMIT 1"),
                [],
                RawStep::from_row,
            )
            .optional()?
            .map(RawStep::into_record)
            .transpose()
    }

    // --- Needs you ---

    /// Records an item and returns its id.
    pub fn add_needs_you(&mut self, item: &NeedsYouItem) -> anyhow::Result<i64> {
        add_needs_you(&self.conn, item)
    }

    /// Marks an item as handled; it no longer shows.
    pub fn resolve_needs_you(&mut self, id: i64) -> anyhow::Result<()> {
        let changed = self
            .conn
            .execute("UPDATE needs_you SET resolved = 1 WHERE id = ?1", [id])?;
        expect_one(changed, id)
    }

    /// The unresolved items with their ids, oldest first.
    pub fn open_needs_you(&self) -> anyhow::Result<Vec<(i64, NeedsYouItem)>> {
        open_needs_you(&self.conn)
    }

    // --- The dashboard state ---

    /// The part of the dashboard the store keeps: the milestone, the run state and the
    /// open "needs you" items. Everything else comes from GitHub.
    pub fn load_state(&self) -> anyhow::Result<DashboardState> {
        let run = self.load_run()?;
        Ok(DashboardState {
            milestone: run.milestone,
            run_state: run.run_state,
            needs_you: self
                .open_needs_you()?
                .into_iter()
                .map(|(_, item)| item)
                .collect(),
            ..DashboardState::default()
        })
    }

    /// Writes the part of `state` the store keeps, in one transaction. Open "needs you"
    /// items missing from `state` are marked resolved; new ones are added. The failure
    /// count is kept.
    pub fn save_state(&mut self, state: &DashboardState) -> anyhow::Result<()> {
        let tx = self.conn.transaction()?;
        let failures: u32 = tx.query_row(
            "SELECT consecutive_failures FROM run WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        save_run(
            &tx,
            &RunRecord {
                milestone: state.milestone.clone(),
                run_state: state.run_state,
                consecutive_failures: failures,
            },
        )?;
        sync_needs_you(&tx, &state.needs_you)?;
        tx.commit()?;
        Ok(())
    }
}

fn schema_version(conn: &Connection) -> anyhow::Result<u32> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// Brings the database up to [`SCHEMA_VERSION`], one transaction per version.
fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    let version = schema_version(conn)?;
    if version > SCHEMA_VERSION {
        bail!(
            "the run log has schema version {version}, newer than this afterhours knows \
             ({SCHEMA_VERSION}); use a newer afterhours"
        );
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        let next = index as u32 + 1;
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("migration to schema version {next} failed"))?;
        tx.pragma_update(None, "user_version", next)?;
        tx.commit()?;
    }
    Ok(())
}

fn save_run(conn: &Connection, run: &RunRecord) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE run SET milestone = ?1, run_state = ?2, consecutive_failures = ?3 WHERE id = 1",
        params![
            run.milestone,
            run_state_name(run.run_state),
            run.consecutive_failures
        ],
    )?;
    Ok(())
}

fn add_needs_you(conn: &Connection, item: &NeedsYouItem) -> anyhow::Result<i64> {
    conn.execute(
        "INSERT INTO needs_you (issue, title, url, reason, kind) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            to_sql_u64(item.issue.number)?,
            item.issue.title,
            item.issue.url,
            item.reason,
            kind_name(item.kind),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn open_needs_you(conn: &Connection) -> anyhow::Result<Vec<(i64, NeedsYouItem)>> {
    let mut statement = conn.prepare(
        "SELECT id, issue, title, url, reason, kind FROM needs_you WHERE resolved = 0 ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    rows.map(|row| {
        let (id, number, title, url, reason, kind) = row?;
        Ok((
            id,
            NeedsYouItem {
                issue: IssueRef::new(from_sql_u64(number)?, title, url),
                kind: parse_kind(&kind)?,
                reason,
            },
        ))
    })
    .collect()
}

/// Makes the open items match `items`: an open row that no item matches is resolved, an
/// item that no open row matches is added. Rows and items pair up in order, compared on
/// what a row keeps (an issue's PR link and note are not kept).
fn sync_needs_you(tx: &Transaction, items: &[NeedsYouItem]) -> anyhow::Result<()> {
    let mut unmatched: Vec<&NeedsYouItem> = items.iter().collect();
    for (id, open) in open_needs_you(tx)? {
        if let Some(position) = unmatched.iter().position(|item| same_row(item, &open)) {
            unmatched.remove(position);
        } else {
            tx.execute("UPDATE needs_you SET resolved = 1 WHERE id = ?1", [id])?;
        }
    }
    for item in unmatched {
        add_needs_you(tx, item)?;
    }
    Ok(())
}

fn same_row(a: &NeedsYouItem, b: &NeedsYouItem) -> bool {
    a.issue.number == b.issue.number
        && a.issue.title == b.issue.title
        && a.issue.url == b.issue.url
        && a.kind == b.kind
        && a.reason == b.reason
}

const STEP_COLUMNS: &str = "SELECT id, issue, step, attempt, session_id, worktree, branch, \
                            started_at, ended_at, outcome FROM steps";

/// A `steps` row before its text columns are parsed.
struct RawStep {
    id: i64,
    issue: i64,
    step: String,
    attempt: u32,
    session_id: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    started_at: i64,
    ended_at: Option<i64>,
    outcome: Option<String>,
}

impl RawStep {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            issue: row.get(1)?,
            step: row.get(2)?,
            attempt: row.get(3)?,
            session_id: row.get(4)?,
            worktree: row.get(5)?,
            branch: row.get(6)?,
            started_at: row.get(7)?,
            ended_at: row.get(8)?,
            outcome: row.get(9)?,
        })
    }

    fn into_record(self) -> anyhow::Result<StepRecord> {
        Ok(StepRecord {
            id: self.id,
            issue: from_sql_u64(self.issue)?,
            step: parse_step(&self.step)?,
            attempt: self.attempt,
            session_id: self.session_id,
            worktree: self.worktree.map(PathBuf::from),
            branch: self.branch,
            started_at: from_sql_u64(self.started_at)?,
            ended_at: self.ended_at.map(from_sql_u64).transpose()?,
            outcome: self.outcome.as_deref().map(parse_outcome).transpose()?,
        })
    }
}

fn expect_one(changed: usize, id: i64) -> anyhow::Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        bail!("no run log row with id {id}")
    }
}

fn to_sql_u64(value: u64) -> anyhow::Result<i64> {
    i64::try_from(value).with_context(|| format!("{value} is too large for the run log"))
}

fn from_sql_u64(value: i64) -> anyhow::Result<u64> {
    u64::try_from(value).with_context(|| format!("negative value {value} in the run log"))
}

fn path_text(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .with_context(|| format!("path {} is not valid Unicode", path.display()))
}

fn run_state_name(state: RunState) -> &'static str {
    match state {
        RunState::Idle => "idle",
        RunState::Running => "running",
        RunState::Pausing => "pausing",
        RunState::Paused => "paused",
        RunState::Stopped => "stopped",
    }
}

fn parse_run_state(text: &str) -> anyhow::Result<RunState> {
    Ok(match text {
        "idle" => RunState::Idle,
        "running" => RunState::Running,
        "pausing" => RunState::Pausing,
        "paused" => RunState::Paused,
        "stopped" => RunState::Stopped,
        other => bail!("unknown run state {other:?} in the run log"),
    })
}

fn kind_name(kind: NeedsYouKind) -> &'static str {
    match kind {
        NeedsYouKind::Question => "question",
        NeedsYouKind::Stopped => "stopped",
        NeedsYouKind::Failed => "failed",
        NeedsYouKind::Paused => "paused",
        NeedsYouKind::Comment => "comment",
        NeedsYouKind::MergeRefused => "merge_refused",
        NeedsYouKind::WorktreeKept => "worktree_kept",
    }
}

fn parse_kind(text: &str) -> anyhow::Result<NeedsYouKind> {
    Ok(match text {
        "question" => NeedsYouKind::Question,
        "stopped" => NeedsYouKind::Stopped,
        "failed" => NeedsYouKind::Failed,
        "paused" => NeedsYouKind::Paused,
        "comment" => NeedsYouKind::Comment,
        "merge_refused" => NeedsYouKind::MergeRefused,
        "worktree_kept" => NeedsYouKind::WorktreeKept,
        other => bail!("unknown needs-you kind {other:?} in the run log"),
    })
}

fn step_name(step: Step) -> &'static str {
    match step {
        Step::Implement => "implement",
        Step::Review => "review",
        Step::Ci => "ci",
    }
}

fn parse_step(text: &str) -> anyhow::Result<Step> {
    Ok(match text {
        "implement" => Step::Implement,
        "review" => Step::Review,
        "ci" => Step::Ci,
        other => bail!("unknown step {other:?} in the run log"),
    })
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Done => "done",
        Outcome::Stopped => "stopped",
        Outcome::Failed => "failed",
        Outcome::Killed => "killed",
    }
}

fn parse_outcome(text: &str) -> anyhow::Result<Outcome> {
    Ok(match text {
        "done" => Outcome::Done,
        "stopped" => Outcome::Stopped,
        "failed" => Outcome::Failed,
        "killed" => Outcome::Killed,
        other => bail!("unknown outcome {other:?} in the run log"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(number: u64) -> IssueRef {
        IssueRef::new(
            number,
            format!("Issue {number}"),
            format!("https://github.com/o/r/issues/{number}"),
        )
    }

    fn needs_you(number: u64, reason: &str) -> NeedsYouItem {
        NeedsYouItem {
            issue: issue(number),
            kind: NeedsYouKind::Failed,
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn version_1_items_get_their_kind_from_the_reason() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        for reason in [
            "stopped by the owner",
            "stopped with a question: answer it on the issue, then remove needs-design",
            "two failures in a row: the pipeline paused",
            "worktree kept after the merge: the worktree has uncommitted changes",
            "cannot merge PR #9: 405",
            "CI is still red after 3 fix-ci attempts",
        ] {
            conn.execute(
                "INSERT INTO needs_you (issue, title, url, reason) VALUES (1, 't', 'u', ?1)",
                [reason],
            )
            .unwrap();
        }
        let store = Store::from_connection(conn).unwrap();
        let kinds: Vec<NeedsYouKind> = store
            .open_needs_you()
            .unwrap()
            .into_iter()
            .map(|(_, item)| item.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                NeedsYouKind::Stopped,
                NeedsYouKind::Question,
                NeedsYouKind::Paused,
                NeedsYouKind::WorktreeKept,
                NeedsYouKind::MergeRefused,
                NeedsYouKind::Failed,
            ]
        );
    }

    #[test]
    fn attempts_count_on_per_issue_and_step_and_the_last_step_is_known() {
        let mut store = Store::open_in_memory().unwrap();
        assert_eq!(store.next_attempt(7, Step::Implement).unwrap(), 1);
        let mut last = 0;
        for (issue, step, attempt) in [
            (7, Step::Implement, 1),
            (7, Step::Ci, 1),
            (8, Step::Implement, 1),
            (7, Step::Ci, 2),
        ] {
            last = store
                .start_step(&NewStep {
                    issue,
                    step,
                    attempt,
                    session_id: None,
                    worktree: None,
                    branch: None,
                    started_at: 1,
                })
                .unwrap();
        }
        store.end_step(last, 2, Outcome::Killed).unwrap();
        assert_eq!(store.next_attempt(7, Step::Implement).unwrap(), 2);
        assert_eq!(store.next_attempt(7, Step::Ci).unwrap(), 3);
        assert_eq!(store.next_attempt(7, Step::Review).unwrap(), 1);

        let steps = store.last_steps().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(
            (steps[&7].step, steps[&7].attempt, steps[&7].outcome),
            (Step::Ci, 2, Some(Outcome::Killed))
        );
        assert_eq!(steps[&8].step, Step::Implement);
    }

    fn table_names(store: &Store) -> Vec<String> {
        let mut statement = store
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn migrates_an_empty_database_to_the_current_schema() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(table_names(&store), ["needs_you", "run", "steps"]);
        assert_eq!(store.load_run().unwrap(), RunRecord::default());
        assert_eq!(store.load_state().unwrap(), DashboardState::default());
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let mut store = Store::open_in_memory().unwrap();
        store.add_needs_you(&needs_you(1, "why")).unwrap();
        migrate(&mut store.conn).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.open_needs_you().unwrap().len(), 1);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(migrate(&mut conn).is_err());
    }

    #[test]
    fn the_run_round_trips() {
        let mut store = Store::open_in_memory().unwrap();
        let run = RunRecord {
            milestone: Some("v0.1".to_owned()),
            run_state: RunState::Pausing,
            consecutive_failures: 2,
        };
        store.save_run(&run).unwrap();
        assert_eq!(store.load_run().unwrap(), run);
    }

    #[test]
    fn every_run_state_round_trips() {
        let mut store = Store::open_in_memory().unwrap();
        for run_state in [
            RunState::Idle,
            RunState::Running,
            RunState::Pausing,
            RunState::Paused,
            RunState::Stopped,
        ] {
            let run = RunRecord {
                run_state,
                ..RunRecord::default()
            };
            store.save_run(&run).unwrap();
            assert_eq!(store.load_run().unwrap(), run);
        }
    }

    #[test]
    fn steps_round_trip() {
        let mut store = Store::open_in_memory().unwrap();
        let implement = NewStep {
            issue: 7,
            step: Step::Implement,
            attempt: 1,
            session_id: None,
            worktree: Some(PathBuf::from(r"C:\repos\my project.worktrees\issue-7")),
            branch: Some("issue/7-picker".to_owned()),
            started_at: 1_000,
        };
        let first = store.start_step(&implement).unwrap();
        store.set_session_id(first, "session-a").unwrap();
        store.end_step(first, 1_500, Outcome::Done).unwrap();
        let review = NewStep {
            step: Step::Review,
            session_id: Some("session-b".to_owned()),
            started_at: 1_600,
            ..implement.clone()
        };
        let second = store.start_step(&review).unwrap();
        store
            .start_step(&NewStep {
                issue: 8,
                ..implement.clone()
            })
            .unwrap();

        let newest: Vec<(u64, i64)> = store
            .recent_steps(None, 2)
            .unwrap()
            .iter()
            .map(|step| (step.issue, step.id))
            .collect();
        assert_eq!(newest, [(8, second + 1), (7, second)]);
        let of_seven = store.recent_steps(Some(7), 10).unwrap();
        assert_eq!(
            of_seven.iter().map(|step| step.id).collect::<Vec<_>>(),
            [second, first]
        );

        let steps = store.steps_for_issue(7).unwrap();
        assert_eq!(
            steps,
            [
                StepRecord {
                    id: first,
                    issue: 7,
                    step: Step::Implement,
                    attempt: 1,
                    session_id: Some("session-a".to_owned()),
                    worktree: implement.worktree.clone(),
                    branch: implement.branch.clone(),
                    started_at: 1_000,
                    ended_at: Some(1_500),
                    outcome: Some(Outcome::Done),
                },
                StepRecord {
                    id: second,
                    issue: 7,
                    step: Step::Review,
                    attempt: 1,
                    session_id: Some("session-b".to_owned()),
                    worktree: implement.worktree.clone(),
                    branch: implement.branch.clone(),
                    started_at: 1_600,
                    ended_at: None,
                    outcome: None,
                },
            ]
        );
    }

    #[test]
    fn the_unfinished_step_is_the_newest_open_one() {
        let mut store = Store::open_in_memory().unwrap();
        assert_eq!(store.unfinished_step().unwrap(), None);
        let step = NewStep {
            issue: 3,
            step: Step::Ci,
            attempt: 2,
            session_id: Some("s".to_owned()),
            worktree: None,
            branch: None,
            started_at: 10,
        };
        let id = store.start_step(&step).unwrap();
        assert_eq!(store.unfinished_step().unwrap().unwrap().id, id);
        store.end_step(id, 20, Outcome::Failed).unwrap();
        assert_eq!(store.unfinished_step().unwrap(), None);
    }

    #[test]
    fn every_outcome_round_trips() {
        let mut store = Store::open_in_memory().unwrap();
        for outcome in [
            Outcome::Done,
            Outcome::Stopped,
            Outcome::Failed,
            Outcome::Killed,
        ] {
            let id = store
                .start_step(&NewStep {
                    issue: 1,
                    step: Step::Implement,
                    attempt: 1,
                    session_id: None,
                    worktree: None,
                    branch: None,
                    started_at: 1,
                })
                .unwrap();
            store.end_step(id, 2, outcome).unwrap();
            let steps = store.steps_for_issue(1).unwrap();
            assert_eq!(steps.last().unwrap().outcome, Some(outcome));
        }
    }

    #[test]
    fn the_failure_count_is_saved() {
        let mut store = Store::open_in_memory().unwrap();
        store.save_failures(2).unwrap();
        assert_eq!(store.load_run().unwrap().consecutive_failures, 2);
    }

    #[test]
    fn ending_an_unknown_step_is_an_error() {
        let mut store = Store::open_in_memory().unwrap();
        assert!(store.end_step(42, 1, Outcome::Stopped).is_err());
    }

    #[test]
    fn needs_you_items_round_trip_until_resolved() {
        let mut store = Store::open_in_memory().unwrap();
        let first = store
            .add_needs_you(&needs_you(1, "stopped by the owner"))
            .unwrap();
        let second = store.add_needs_you(&needs_you(2, "CI still red")).unwrap();
        assert_eq!(
            store.open_needs_you().unwrap(),
            [
                (first, needs_you(1, "stopped by the owner")),
                (second, needs_you(2, "CI still red")),
            ]
        );
        store.resolve_needs_you(first).unwrap();
        assert_eq!(
            store.open_needs_you().unwrap(),
            [(second, needs_you(2, "CI still red"))]
        );
    }

    #[test]
    fn saving_the_state_adds_new_items_and_resolves_missing_ones() {
        let mut store = Store::open_in_memory().unwrap();
        let mut state = DashboardState {
            milestone: Some("v0.1".to_owned()),
            run_state: RunState::Stopped,
            needs_you: vec![needs_you(1, "a"), needs_you(2, "b")],
            ..DashboardState::default()
        };
        store.save_state(&state).unwrap();
        store.save_state(&state).unwrap();
        assert_eq!(store.open_needs_you().unwrap().len(), 2, "no duplicates");

        state.needs_you.remove(0);
        state.needs_you.push(needs_you(3, "c"));
        store.save_state(&state).unwrap();
        assert_eq!(store.load_state().unwrap(), state);
    }

    #[test]
    fn an_items_pr_link_and_note_do_not_duplicate_it() {
        let mut store = Store::open_in_memory().unwrap();
        let mut item = needs_you(4, "stopped by the owner");
        item.issue.note = Some("blocked by #3".to_owned());
        let state = DashboardState {
            needs_you: vec![item],
            ..DashboardState::default()
        };
        store.save_state(&state).unwrap();
        store.save_state(&state).unwrap();
        assert_eq!(
            store.open_needs_you().unwrap().len(),
            1,
            "the note is not kept, so it must not count as a new item"
        );
    }

    #[test]
    fn saving_the_state_keeps_the_failure_count() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .save_run(&RunRecord {
                consecutive_failures: 1,
                ..RunRecord::default()
            })
            .unwrap();
        store.save_state(&DashboardState::default()).unwrap();
        assert_eq!(store.load_run().unwrap().consecutive_failures, 1);
    }

    #[test]
    fn a_restart_restores_the_run_state_and_the_needs_you_items() {
        let name = "store-restart";
        let mut before = Store::open_shared_memory(name).unwrap();
        let state = DashboardState {
            milestone: Some("v0.1".to_owned()),
            run_state: RunState::Paused,
            needs_you: vec![needs_you(5, "stopped by the owner")],
            ..DashboardState::default()
        };
        before.save_state(&state).unwrap();

        let after = Store::open_shared_memory(name).unwrap();
        assert_eq!(after.load_state().unwrap(), state);
    }

    #[test]
    fn the_data_dir_gets_the_database_and_the_transcripts_folder() {
        let dir =
            std::env::temp_dir().join(format!("afterhours test data dir {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open_data_dir(&dir).unwrap();
            store
                .save_run(&RunRecord {
                    milestone: Some("M".to_owned()),
                    ..RunRecord::default()
                })
                .unwrap();
        }
        assert!(dir.join(DB_FILE).is_file());
        assert!(dir.join(TRANSCRIPTS_DIR).is_dir());
        let reopened = Store::open_data_dir(&dir).unwrap();
        assert_eq!(reopened.load_run().unwrap().milestone.as_deref(), Some("M"));
        drop(reopened);
        fs::remove_dir_all(&dir).unwrap();
    }
}
