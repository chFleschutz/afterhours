//! The run log in SQLite: what the owner switched on, the rounds, the issues that run, each
//! step's session id and worktree, what waits for the owner and the owner's messages no session
//! got yet. After a restart the driver knows from it where every issue stopped. Session
//! transcripts are files beside it.
//!
//! One [`Store`] holds one connection. The driver calls it through `spawn_blocking`, so a slow
//! disk never stalls the async runtime.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rusqlite::{Connection, Transaction, params};

use crate::changes::{ChangeKind, Commit, Commits, FileChange, Line};
use crate::model::Step;
use crate::state::{
    Approval, Entry, Item, ItemKind, Kept, NoChecks, Round, RunState, Said, Steps, Switch,
};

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
    // 3: several milestones, several issues at once and the owner's messages. `run.milestone`
    // is no longer read. Version 2 ran one issue, the newest in the log.
    "CREATE TABLE queue (
         position  INTEGER PRIMARY KEY,
         milestone TEXT    NOT NULL UNIQUE
     );
     INSERT INTO queue (position, milestone)
         SELECT 0, milestone FROM run WHERE milestone IS NOT NULL;
     CREATE TABLE running (
         issue     INTEGER PRIMARY KEY,
         milestone TEXT    NOT NULL
     );
     INSERT INTO running (issue, milestone)
         SELECT steps.issue, run.milestone FROM steps, run
         WHERE steps.id = (SELECT MAX(id) FROM steps) AND run.milestone IS NOT NULL
             AND (steps.outcome IS NULL
                 OR (run.run_state IN ('running', 'pausing') AND steps.outcome = 'done'));
     CREATE TABLE messages (
         id        INTEGER PRIMARY KEY,
         issue     INTEGER NOT NULL,
         text      TEXT    NOT NULL,
         posted    INTEGER NOT NULL DEFAULT 0,
         step      INTEGER REFERENCES steps(id)
     );
     ALTER TABLE run ADD COLUMN parallel INTEGER NOT NULL DEFAULT 1;
     ALTER TABLE needs_you ADD COLUMN milestone TEXT;
     ALTER TABLE needs_you ADD COLUMN question TEXT;",
    // 4: the owner talks to sessions directly. A message GitHub did not take was refused.
    "ALTER TABLE steps ADD COLUMN talked_to TEXT;
     DELETE FROM messages WHERE posted = 0;
     ALTER TABLE messages DROP COLUMN posted;
     ALTER TABLE messages ADD COLUMN told INTEGER NOT NULL DEFAULT 0;",
    // 5: milestones land in rounds. What was queued needs one first, so nothing is on. Kinds of
    // items that are gone: a comment no longer waits by itself, a refused merge is a failure.
    "CREATE TABLE rounds (
         id            INTEGER PRIMARY KEY,
         milestone     TEXT    NOT NULL,
         branch        TEXT    NOT NULL UNIQUE,
         pr            INTEGER,
         finished_head TEXT,
         changes_asked INTEGER NOT NULL DEFAULT 0,
         updated       INTEGER NOT NULL DEFAULT 0,
         created_at    INTEGER NOT NULL,
         merged_at     INTEGER,
         discarded_at  INTEGER,
         tidied        INTEGER NOT NULL DEFAULT 0
     );
     CREATE TABLE entries (
         entry    TEXT    PRIMARY KEY,
         position INTEGER NOT NULL,
         is_on    INTEGER NOT NULL
     );
     DROP TABLE queue;
     CREATE TABLE approvals (
         pr   INTEGER PRIMARY KEY,
         head TEXT    NOT NULL
     );
     CREATE TABLE milestones (
         number INTEGER PRIMARY KEY,
         title  TEXT    NOT NULL
     );
     ALTER TABLE run DROP COLUMN milestone;
     ALTER TABLE run DROP COLUMN parallel;
     ALTER TABLE run ADD COLUMN no_checks_round INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE run ADD COLUMN no_checks_default INTEGER NOT NULL DEFAULT 0;
     UPDATE run SET run_state = 'paused' WHERE run_state = 'stopped';
     ALTER TABLE running RENAME COLUMN milestone TO entry;
     ALTER TABLE needs_you DROP COLUMN url;
     ALTER TABLE needs_you DROP COLUMN milestone;
     ALTER TABLE needs_you ADD COLUMN since INTEGER NOT NULL DEFAULT 0;
     UPDATE needs_you SET since = COALESCE((SELECT MAX(COALESCE(ended_at, started_at)) FROM steps
         WHERE steps.issue = needs_you.issue), 0);
     UPDATE needs_you SET resolved = 1 WHERE kind = 'comment';
     UPDATE needs_you SET kind = 'failed' WHERE kind IN ('comment', 'merge_refused');",
    // 6: the owner's word for a PR covers what others had said by then. For an older one nobody
    // knows, so with anything open they are asked again.
    "ALTER TABLE approvals ADD COLUMN others INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE approvals ADD COLUMN threads INTEGER NOT NULL DEFAULT 0;",
    // 7: the owner takes a round as it is, though issues of its milestone are missing.
    "ALTER TABLE rounds ADD COLUMN accepted INTEGER NOT NULL DEFAULT 0;",
    // 8: the runs of the project's gate command, each in its step's row.
    "ALTER TABLE steps ADD COLUMN gate_command TEXT;
     ALTER TABLE steps ADD COLUMN gate_head TEXT;
     ALTER TABLE steps ADD COLUMN gate_seconds INTEGER;
     ALTER TABLE steps ADD COLUMN gate_exit_code INTEGER;",
    // 9: what each commit on a round's own line changed. One without changes is kept too: it is
    // read already.
    "CREATE TABLE commits (
         id     INTEGER PRIMARY KEY,
         branch TEXT    NOT NULL,
         sha    TEXT    NOT NULL,
         parent TEXT    NOT NULL,
         UNIQUE (branch, sha)
     );
     CREATE TABLE changes (
         id        INTEGER PRIMARY KEY,
         commit_id INTEGER NOT NULL REFERENCES commits(id),
         path      TEXT    NOT NULL,
         kind      TEXT    NOT NULL,
         added     INTEGER,
         removed   INTEGER
     );
     CREATE INDEX changes_commit ON changes (commit_id);",
    // 10: the owner let a round's own work go on and wrote nothing.
    "ALTER TABLE rounds ADD COLUMN without_words INTEGER NOT NULL DEFAULT 0;",
];

/// The schema version a fully migrated database has.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// How a step ended, as the driver learns it from GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It did what it was for.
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
    /// The session the owner talked to after this step, while no newer one ran.
    pub talked_to: Option<String>,
    /// Of a [`Step::Gate`], once its command began.
    pub gate: Option<GateRun>,
}

/// One run of the project's gate command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRun {
    /// The command as it was then: the owner may set another one.
    pub command: String,
    /// The commit it ran on.
    pub head: String,
    /// How long it ran, in seconds; `None` until it is over. The step's own times have the wait
    /// for a place and the session that follows in them.
    pub took: Option<u64>,
    /// `None` when it ran out of time, or is not over.
    pub exit_code: Option<i32>,
}

impl GateRun {
    pub fn passed(&self) -> bool {
        self.took.is_some() && self.exit_code == Some(0)
    }

    /// How it failed, in words that go after "failed".
    pub fn failure(&self) -> String {
        match self.exit_code {
            Some(code) => format!("exit code {code}"),
            None => "it ran out of time".to_owned(),
        }
    }
}

/// The newest result of the gate in `steps`, the oldest first, also while a session fixes it.
pub fn last_gate(steps: &[StepRecord]) -> Option<&GateRun> {
    let mut runs = steps.iter().rev().filter_map(|step| step.gate.as_ref());
    runs.find(|run| run.took.is_some())
}

/// Whether the gate passed on commit `head`, by its newest result there. `None` when it has none.
pub fn gate_passed(steps: &[StepRecord], head: &str) -> Option<bool> {
    let mut runs = steps.iter().rev().filter_map(|step| step.gate.as_ref());
    let run = runs.find(|run| run.took.is_some() && run.head == head)?;
    Some(run.passed())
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

    // --- What the driver keeps ---

    pub fn load(&self) -> anyhow::Result<Kept> {
        let (run_state, failures, no_checks) = self.conn.query_row(
            "SELECT run_state, consecutive_failures, no_checks_round, no_checks_default
             FROM run WHERE id = 1",
            [],
            |row| {
                let no_checks = NoChecks {
                    round: row.get(2)?,
                    default: row.get(3)?,
                };
                Ok((row.get::<_, String>(0)?, row.get(1)?, no_checks))
            },
        )?;
        let mut statement = self
            .conn
            .prepare("SELECT entry, is_on FROM entries ORDER BY position")?;
        let entries = statement.query_map([], |row| {
            Ok(Switch {
                entry: Entry::from(row.get::<_, String>(0)?.as_str()),
                on: row.get(1)?,
            })
        })?;
        let mut statement = self
            .conn
            .prepare("SELECT pr, head, others, threads FROM approvals")?;
        let approved = statement.query_map([], |row| {
            let said = Said {
                others: row.get(2)?,
                threads: row.get(3)?,
            };
            let head = row.get(1)?;
            Ok((row.get(0)?, Approval { head, said }))
        })?;
        let approved = approved.map(|row| {
            let (pr, word) = row?;
            anyhow::Ok((from_sql_u64(pr)?, word))
        });
        Ok(Kept {
            run_state: parse_run_state(&run_state)?,
            failures,
            entries: entries.collect::<Result<_, _>>()?,
            rounds: self.rounds()?,
            items: open_items(&self.conn)?
                .into_iter()
                .map(|(_, item)| item)
                .collect(),
            approved: approved.collect::<Result<_, _>>()?,
            no_checks,
            milestones: milestones(&self.conn)?,
        })
    }

    /// Every round, the oldest first.
    pub fn rounds(&self) -> anyhow::Result<Vec<Round>> {
        let mut statement = self.conn.prepare(
            "SELECT milestone, branch, pr, finished_head, changes_asked, updated, created_at,
                 merged_at, discarded_at, tidied, accepted, without_words FROM rounds ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            let times: [Option<i64>; 4] = [row.get(2)?, row.get(6)?, row.get(7)?, row.get(8)?];
            let round = Round {
                finished_head: row.get(3)?,
                changes_asked: row.get(4)?,
                updated: row.get(5)?,
                tidied: row.get(9)?,
                accepted: row.get(10)?,
                without_words: row.get(11)?,
                ..Round::new(&row.get::<_, String>(0)?, &row.get::<_, String>(1)?, 0)
            };
            Ok((round, times))
        })?;
        rows.map(|row| {
            let (round, [pr, created_at, merged_at, discarded_at]) = row?;
            let number = |value: Option<i64>| value.map(from_sql_u64).transpose();
            Ok(Round {
                pr: number(pr)?,
                created_at: number(created_at)?.unwrap_or_default(),
                merged_at: number(merged_at)?,
                discarded_at: number(discarded_at)?,
                ..round
            })
        })
        .collect()
    }

    /// Writes `kept` in one transaction, and with it that issue `started` runs for an entry, or
    /// that issue `ended` runs no more: a restart finds either all of it or nothing.
    pub fn save(
        &mut self,
        kept: &Kept,
        started: Option<(u64, &Entry)>,
        ended: Option<u64>,
    ) -> anyhow::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE run SET run_state = ?1, consecutive_failures = ?2, no_checks_round = ?3,
                 no_checks_default = ?4 WHERE id = 1",
            params![
                run_state_name(kept.run_state),
                kept.failures,
                kept.no_checks.round,
                kept.no_checks.default,
            ],
        )?;
        tx.execute("DELETE FROM entries", [])?;
        for (position, switch) in (0_i64..).zip(&kept.entries) {
            tx.execute(
                "INSERT INTO entries (entry, position, is_on) VALUES (?1, ?2, ?3)",
                params![switch.entry.to_string(), position, switch.on],
            )?;
        }
        for round in &kept.rounds {
            save_round(&tx, round)?;
        }
        tx.execute("DELETE FROM approvals", [])?;
        for (pr, Approval { head, said }) in &kept.approved {
            tx.execute(
                "INSERT INTO approvals (pr, head, others, threads) VALUES (?1, ?2, ?3, ?4)",
                params![to_sql_u64(*pr)?, head, said.others, said.threads],
            )?;
        }
        sync_milestones(&tx, &kept.milestones)?;
        sync_items(&tx, &kept.items)?;
        if let Some((issue, entry)) = started {
            tx.execute(
                "INSERT OR REPLACE INTO running (issue, entry) VALUES (?1, ?2)",
                params![to_sql_u64(issue)?, entry.to_string()],
            )?;
        }
        if let Some(issue) = ended {
            tx.execute("DELETE FROM running WHERE issue = ?1", [to_sql_u64(issue)?])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Pauses a project whose driver is closed: at its next start nothing goes on before the
    /// owner resumes it, not even what ran. One with nothing on stays as it is.
    pub fn pause(&mut self) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE run SET run_state = ?1 WHERE run_state <> ?2",
            [RunState::Paused, RunState::Idle].map(run_state_name),
        )?;
        Ok(())
    }

    // --- The issues that run ---

    /// Records that an issue runs no more; one that did not run is fine.
    pub fn set_ended(&mut self, issue: u64) -> anyhow::Result<()> {
        self.conn
            .execute("DELETE FROM running WHERE issue = ?1", [to_sql_u64(issue)?])?;
        Ok(())
    }

    /// The issues that run, or ran when afterhours ended, with what they were taken for.
    pub fn running(&self) -> anyhow::Result<Vec<(u64, Entry)>> {
        let mut statement = self
            .conn
            .prepare("SELECT issue, entry FROM running ORDER BY issue")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (issue, entry) = row?;
            Ok((from_sql_u64(issue)?, Entry::from(entry.as_str())))
        })
        .collect()
    }

    // --- The owner's messages ---

    /// Keeps a message for the issue's next session and returns its id. `None` when the same
    /// text waits already: the owner sent it again.
    pub fn add_message(&mut self, issue: u64, text: &str) -> anyhow::Result<Option<i64>> {
        let added = self.conn.execute(
            "INSERT INTO messages (issue, text) SELECT ?1, ?2 WHERE NOT EXISTS
                 (SELECT 1 FROM messages WHERE issue = ?1 AND text = ?2 AND step IS NULL)",
            params![to_sql_u64(issue)?, text],
        )?;
        Ok((added == 1).then(|| self.conn.last_insert_rowid()))
    }

    /// Forgets a message no session got.
    pub fn drop_message(&mut self, id: i64) -> anyhow::Result<()> {
        self.conn
            .execute("DELETE FROM messages WHERE id = ?1 AND step IS NULL", [id])?;
        Ok(())
    }

    /// Whether words of the owner wait for the issue's next session.
    pub fn has_message(&self, issue: u64) -> anyhow::Result<bool> {
        let waits = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE issue = ?1 AND step IS NULL)",
            [to_sql_u64(issue)?],
            |row| row.get(0),
        )?;
        Ok(waits)
    }

    /// The messages for an issue's session in step row `step`, oldest first: those no session
    /// got yet, and those this one got already, because a restart goes on with the same row.
    pub fn take_messages(&mut self, issue: u64, step: i64) -> anyhow::Result<Vec<String>> {
        let issue = to_sql_u64(issue)?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE messages SET step = ?2, told = 0
             WHERE issue = ?1 AND (step IS NULL OR step = ?2)",
            params![issue, step],
        )?;
        let texts = {
            let mut statement =
                tx.prepare("SELECT text FROM messages WHERE step = ?1 ORDER BY id")?;
            let rows = statement.query_map([step], |row| row.get(0))?;
            rows.collect::<Result<Vec<String>, _>>()?
        };
        tx.commit()?;
        Ok(texts)
    }

    /// The session of step row `step` never began, so the next one gets its messages.
    pub fn return_messages(&mut self, step: i64) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE messages SET step = NULL, told = 0 WHERE step = ?1",
            [step],
        )?;
        Ok(())
    }

    /// Keeps what the owner says to the session that runs in step row `step`, until it is sure
    /// that the session read it. Returns its id.
    pub fn add_told(&mut self, issue: u64, step: i64, text: &str) -> anyhow::Result<i64> {
        self.conn.execute(
            "INSERT INTO messages (issue, text, step, told) VALUES (?1, ?2, ?3, 1)",
            params![to_sql_u64(issue)?, text, step],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Forgets one the session did not take.
    pub fn drop_told(&mut self, id: i64) -> anyhow::Result<()> {
        self.conn
            .execute("DELETE FROM messages WHERE id = ?1 AND told = 1", [id])?;
        Ok(())
    }

    /// The session of step row `step` ended its turn, so it read what it was told.
    pub fn settle_told(&mut self, step: i64) -> anyhow::Result<()> {
        self.conn
            .execute("DELETE FROM messages WHERE step = ?1 AND told = 1", [step])?;
        Ok(())
    }

    /// What the session of step row `step` was told and may not have read, for the prompt it
    /// goes on with.
    pub fn take_told(&mut self, step: i64) -> anyhow::Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "UPDATE messages SET told = 0 WHERE step = ?1 AND told = 1 RETURNING id, text",
        )?;
        let rows = statement.query_map([step], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut told = rows.collect::<Result<Vec<(i64, String)>, _>>()?;
        told.sort_unstable();
        Ok(told.into_iter().map(|(_, text)| text).collect())
    }

    /// The session of step row `step` was cut off and may not have read what it was told: the
    /// issue's next one gets it.
    pub fn return_told(&mut self, step: i64) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE messages SET step = NULL, told = 0 WHERE step = ?1 AND told = 1",
            [step],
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

    /// Records a step as it starts and returns its id. It takes over that the owner talked to
    /// a session, until [`Store::clear_talked_to`].
    pub fn start_step(&mut self, step: &NewStep) -> anyhow::Result<i64> {
        self.conn.execute(
            "INSERT INTO steps
                 (issue, step, attempt, session_id, worktree, branch, started_at, talked_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7,
                 (SELECT talked_to FROM steps WHERE issue = ?1 ORDER BY id DESC LIMIT 1))",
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

    /// Notes where the worktree of each branch is now. They move with the project's folder.
    pub fn set_worktrees(&mut self, path: impl Fn(&str) -> PathBuf) -> anyhow::Result<()> {
        let known: Vec<(String, String)> = {
            let mut query = self.conn.prepare(
                "SELECT DISTINCT branch, worktree FROM steps
                 WHERE branch IS NOT NULL AND worktree IS NOT NULL",
            )?;
            let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        for (branch, before) in known {
            let now = path(&branch);
            let now = path_text(&now)?;
            if now != before {
                self.conn.execute(
                    "UPDATE steps SET worktree = ?3 WHERE branch = ?1 AND worktree = ?2",
                    params![branch, before, now],
                )?;
            }
        }
        Ok(())
    }

    /// Records that the owner talks to `session_id` after the issue's newest step: the issue
    /// goes on in that session.
    pub fn set_talked_to(&mut self, issue: u64, session_id: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE steps SET talked_to = ?2
             WHERE id = (SELECT MAX(id) FROM steps WHERE issue = ?1)",
            params![to_sql_u64(issue)?, session_id],
        )?;
        Ok(())
    }

    /// The session of this step ran, so the issue went on after the talk.
    pub fn clear_talked_to(&mut self, step_id: i64) -> anyhow::Result<()> {
        self.conn
            .execute("UPDATE steps SET talked_to = NULL WHERE id = ?1", [step_id])?;
        Ok(())
    }

    /// Records the session id once the runner knows it.
    pub fn set_session_id(&mut self, step_id: i64, session_id: &str) -> anyhow::Result<()> {
        let changed = self.conn.execute(
            "UPDATE steps SET session_id = ?2 WHERE id = ?1",
            params![step_id, session_id],
        )?;
        expect_one(changed, step_id)
    }

    /// Records what the gate command of this step ran on, and how it went once it is over.
    pub fn set_gate(&mut self, step_id: i64, run: &GateRun) -> anyhow::Result<()> {
        let changed = self.conn.execute(
            "UPDATE steps SET gate_command = ?2, gate_head = ?3, gate_seconds = ?4,
                 gate_exit_code = ?5
             WHERE id = ?1",
            params![
                step_id,
                run.command,
                run.head,
                run.took.map(to_sql_u64).transpose()?,
                run.exit_code,
            ],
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

    /// Takes a step out that turned out to have nothing to do. No session may have run in it.
    pub fn drop_step(&mut self, step_id: i64) -> anyhow::Result<()> {
        let changed = self.conn.execute(
            "DELETE FROM steps WHERE id = ?1 AND session_id IS NULL",
            [step_id],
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

    /// Every step in the run log, by issue, the oldest first.
    pub fn all_steps(&self) -> anyhow::Result<Steps> {
        let mut statement = self.conn.prepare(&format!("{STEP_COLUMNS} ORDER BY id"))?;
        let rows = statement.query_map([], RawStep::from_row)?;
        let mut steps = Steps::new();
        for raw in rows {
            let step = raw?.into_record()?;
            steps.entry(step.issue).or_default().push(step);
        }
        Ok(steps)
    }

    // --- What the commits of the rounds changed ---

    /// The commits on these branches that are known, the oldest first.
    pub fn commits(&self, branches: &BTreeSet<String>) -> anyhow::Result<Commits> {
        let mut statement = self
            .conn
            .prepare("SELECT id, sha, parent FROM commits WHERE branch = ?1 ORDER BY id")?;
        let mut changes = self.conn.prepare(
            "SELECT path, kind, added, removed FROM changes WHERE commit_id = ?1 ORDER BY id",
        )?;
        let mut commits = Commits::new();
        for branch in branches {
            let rows = statement.query_map([branch], |row| {
                Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?))
            })?;
            let mut known = Vec::new();
            for row in rows {
                let (id, sha, parent) = row?;
                let files = changes.query_map([id], |row| {
                    let lines = row.get::<_, Option<u32>>(2)?.zip(row.get(3)?);
                    Ok((row.get(0)?, row.get::<_, String>(1)?, lines))
                })?;
                let files = files.map(|row| {
                    let (path, kind, lines) = row?;
                    let kind = parse_change(&kind)?;
                    anyhow::Ok(FileChange { path, kind, lines })
                });
                let files = files.collect::<Result<_, _>>()?;
                known.push(Commit { sha, parent, files });
            }
            if !known.is_empty() {
                commits.insert(branch.clone(), known);
            }
        }
        Ok(commits)
    }

    /// Keeps the `new` ones of the commits that are on `branch` now, and forgets those that no
    /// longer are: somebody wrote its history anew. A branch with nothing of its own merged, and
    /// what it had stays.
    pub fn keep_commits(&mut self, branch: &str, line: &Line) -> anyhow::Result<()> {
        if line.commits.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let known: Vec<(i64, String)> = {
            let mut statement = tx.prepare("SELECT id, sha FROM commits WHERE branch = ?1")?;
            let rows = statement.query_map([branch], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        let now: BTreeSet<&String> = line.commits.iter().collect();
        for (id, _) in known.iter().filter(|(_, sha)| !now.contains(sha)) {
            tx.execute("DELETE FROM changes WHERE commit_id = ?1", [id])?;
            tx.execute("DELETE FROM commits WHERE id = ?1", [id])?;
        }
        for commit in &line.new {
            // Two that write the same PR may both have read it.
            let added = tx.execute(
                "INSERT OR IGNORE INTO commits (branch, sha, parent) VALUES (?1, ?2, ?3)",
                params![branch, commit.sha, commit.parent],
            )?;
            if added == 0 {
                continue;
            }
            let id = tx.last_insert_rowid();
            for file in &commit.files {
                let (added, removed) = file.lines.unzip();
                tx.execute(
                    "INSERT INTO changes (commit_id, path, kind, added, removed)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, file.path, change_name(file.kind), added, removed],
                )?;
            }
        }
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

fn save_round(tx: &Transaction, round: &Round) -> anyhow::Result<()> {
    let number = |value: Option<u64>| value.map(to_sql_u64).transpose();
    tx.execute(
        "INSERT INTO rounds (milestone, branch, pr, finished_head, changes_asked, updated,
             created_at, merged_at, discarded_at, tidied, accepted, without_words)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (branch) DO UPDATE SET milestone = ?1, pr = ?3, finished_head = ?4,
             changes_asked = ?5, updated = ?6, merged_at = ?8, discarded_at = ?9, tidied = ?10,
             accepted = ?11, without_words = ?12",
        params![
            round.milestone,
            round.branch,
            number(round.pr)?,
            round.finished_head,
            round.changes_asked,
            round.updated,
            to_sql_u64(round.created_at)?,
            number(round.merged_at)?,
            number(round.discarded_at)?,
            round.tidied,
            round.accepted,
            round.without_words,
        ],
    )?;
    Ok(())
}

/// The milestones' titles as the driver saw them last, by number.
fn milestones(conn: &Connection) -> anyhow::Result<BTreeMap<u64, String>> {
    let mut statement = conn.prepare("SELECT number, title FROM milestones")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.map(|row| {
        let (number, title) = row?;
        Ok((from_sql_u64(number)?, title))
    })
    .collect()
}

/// Writes the titles. What runs for a milestone with a new one runs for that from now on.
fn sync_milestones(tx: &Transaction, titles: &BTreeMap<u64, String>) -> anyhow::Result<()> {
    let known = milestones(tx)?;
    if known == *titles {
        return Ok(());
    }
    let mut running = Vec::new();
    for (number, old) in &known {
        let Some(new) = titles.get(number).filter(|new| *new != old) else {
            continue;
        };
        let mut statement = tx.prepare("SELECT issue FROM running WHERE entry = ?1")?;
        let issues = statement.query_map([old], |row| row.get::<_, i64>(0))?;
        for issue in issues {
            running.push((issue?, new));
        }
    }
    // After all of them are read: two may have swapped their titles.
    for (issue, title) in running {
        tx.execute(
            "UPDATE running SET entry = ?2 WHERE issue = ?1",
            params![issue, title],
        )?;
    }
    tx.execute("DELETE FROM milestones", [])?;
    for (number, title) in titles {
        tx.execute(
            "INSERT INTO milestones (number, title) VALUES (?1, ?2)",
            params![to_sql_u64(*number)?, title],
        )?;
    }
    Ok(())
}

/// The items nobody dealt with yet, with their ids, the oldest first.
fn open_items(conn: &Connection) -> anyhow::Result<Vec<(i64, Item)>> {
    let mut statement = conn.prepare(
        "SELECT id, issue, title, reason, kind, question, since FROM needs_you
         WHERE resolved = 0 ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    rows.map(|row| {
        let (id, issue, title, reason, kind, question, since) = row?;
        let item = Item {
            issue: from_sql_u64(issue)?,
            title,
            kind: parse_kind(&kind)?,
            reason,
            question,
            since: from_sql_u64(since)?,
        };
        Ok((id, item))
    })
    .collect()
}

/// Makes the open items match `items`: an open row that no item matches is resolved, an item
/// that no open row matches is added. The resolved ones stay in the log.
fn sync_items(tx: &Transaction, items: &[Item]) -> anyhow::Result<()> {
    let mut unmatched: Vec<&Item> = items.iter().collect();
    for (id, open) in open_items(tx)? {
        if let Some(position) = unmatched.iter().position(|item| **item == open) {
            unmatched.remove(position);
        } else {
            tx.execute("UPDATE needs_you SET resolved = 1 WHERE id = ?1", [id])?;
        }
    }
    for item in unmatched {
        tx.execute(
            "INSERT INTO needs_you (issue, title, reason, kind, question, since)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                to_sql_u64(item.issue)?,
                item.title,
                item.reason,
                kind_name(item.kind),
                item.question,
                to_sql_u64(item.since)?,
            ],
        )?;
    }
    Ok(())
}

const STEP_COLUMNS: &str = "SELECT id, issue, step, attempt, session_id, worktree, branch, \
                            started_at, ended_at, outcome, talked_to, gate_command, gate_head, \
                            gate_seconds, gate_exit_code FROM steps";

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
    talked_to: Option<String>,
    gate_command: Option<String>,
    gate_head: Option<String>,
    gate_seconds: Option<i64>,
    gate_exit_code: Option<i32>,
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
            talked_to: row.get(10)?,
            gate_command: row.get(11)?,
            gate_head: row.get(12)?,
            gate_seconds: row.get(13)?,
            gate_exit_code: row.get(14)?,
        })
    }

    fn into_record(self) -> anyhow::Result<StepRecord> {
        let gate = match self.gate_command.zip(self.gate_head) {
            Some((command, head)) => Some(GateRun {
                command,
                head,
                took: self.gate_seconds.map(from_sql_u64).transpose()?,
                exit_code: self.gate_exit_code,
            }),
            None => None,
        };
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
            talked_to: self.talked_to,
            gate,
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

fn change_name(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Changed => "changed",
        ChangeKind::Deleted => "deleted",
    }
}

fn parse_change(text: &str) -> anyhow::Result<ChangeKind> {
    Ok(match text {
        "added" => ChangeKind::Added,
        "changed" => ChangeKind::Changed,
        "deleted" => ChangeKind::Deleted,
        other => bail!("unknown kind of change {other:?} in the run log"),
    })
}

fn run_state_name(state: RunState) -> &'static str {
    match state {
        RunState::Idle => "idle",
        RunState::Running => "running",
        RunState::Pausing => "pausing",
        RunState::Paused => "paused",
    }
}

fn parse_run_state(text: &str) -> anyhow::Result<RunState> {
    Ok(match text {
        "idle" => RunState::Idle,
        "running" => RunState::Running,
        "pausing" => RunState::Pausing,
        "paused" => RunState::Paused,
        other => bail!("unknown run state {other:?} in the run log"),
    })
}

fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Question => "question",
        ItemKind::Failed => "failed",
        ItemKind::Look => "look",
        ItemKind::Stopped => "stopped",
        ItemKind::Paused => "paused",
        ItemKind::WorktreeKept => "worktree_kept",
        ItemKind::WorktreeSeen => "worktree_seen",
        ItemKind::Astray => "astray",
    }
}

fn parse_kind(text: &str) -> anyhow::Result<ItemKind> {
    Ok(match text {
        "question" => ItemKind::Question,
        "failed" => ItemKind::Failed,
        "look" => ItemKind::Look,
        "stopped" => ItemKind::Stopped,
        "paused" => ItemKind::Paused,
        "worktree_kept" => ItemKind::WorktreeKept,
        "worktree_seen" => ItemKind::WorktreeSeen,
        "astray" => ItemKind::Astray,
        other => bail!("unknown kind of item {other:?} in the run log"),
    })
}

fn step_name(step: Step) -> &'static str {
    match step {
        Step::Implement => "implement",
        Step::Review => "review",
        Step::Ci => "ci",
        Step::Finish => "finish",
        Step::Gate => "gate",
    }
}

fn parse_step(text: &str) -> anyhow::Result<Step> {
    Ok(match text {
        "implement" => Step::Implement,
        "review" => Step::Review,
        "ci" => Step::Ci,
        "finish" => Step::Finish,
        "gate" => Step::Gate,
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

    fn item(issue: u64, reason: &str) -> Item {
        Item {
            issue,
            title: format!("Issue {issue}"),
            kind: ItemKind::Failed,
            reason: reason.to_owned(),
            question: None,
            since: 7,
        }
    }

    fn milestone(title: &str) -> Entry {
        Entry::Milestone(title.to_owned())
    }

    /// The run log that version `version` of the schema left, after `sql`.
    fn old_log(version: usize, sql: &str) -> Store {
        let mut conn = Connection::open_in_memory().unwrap();
        for migration in &MIGRATIONS[..version] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", version as u32)
            .unwrap();
        conn.execute_batch(sql).unwrap();
        migrate(&mut conn).unwrap();
        Store { conn }
    }

    #[test]
    fn version_1_items_get_their_kind_from_the_reason() {
        let kinds = [
            ("stopped by the owner", ItemKind::Stopped),
            (
                "stopped with a question: answer it on the issue",
                ItemKind::Question,
            ),
            (
                "two failures in a row: the pipeline paused",
                ItemKind::Paused,
            ),
            (
                "worktree kept after the merge: it has uncommitted changes",
                ItemKind::WorktreeKept,
            ),
            ("cannot merge PR #9: 405", ItemKind::Failed),
            ("CI is still red", ItemKind::Failed),
        ];
        let insert = |(reason, _): &(&str, ItemKind)| {
            format!(
                "INSERT INTO needs_you (issue, title, url, reason) VALUES (1, 't', 'u', '{reason}');"
            )
        };
        let sql: String = kinds.iter().map(insert).collect();
        let items = old_log(1, &sql).load().unwrap().items;
        let found: Vec<ItemKind> = items.iter().map(|item| item.kind).collect();
        assert_eq!(found, kinds.map(|(_, kind)| kind));
    }

    #[test]
    fn a_version_4_log_goes_on_without_its_queue() {
        let store = old_log(
            4,
            "UPDATE run SET run_state = 'stopped', consecutive_failures = 1 WHERE id = 1;
             INSERT INTO queue (position, milestone) VALUES (0, 'v0.1');
             INSERT INTO running (issue, milestone) VALUES (4, 'v0.1');
             INSERT INTO steps (issue, step, attempt, started_at, ended_at)
                 VALUES (3, 'ci', 1, 10, 20);
             INSERT INTO needs_you (issue, title, url, reason, kind, milestone)
                 VALUES (3, 'Three', 'u', 'why', 'failed', 'v0.1'),
                        (5, 'Five', 'u', 'x commented', 'comment', 'v0.1');",
        );
        let kept = store.load().unwrap();
        assert_eq!(
            kept.run_state,
            RunState::Paused,
            "there is no Stop any more"
        );
        assert_eq!(kept.failures, 1);
        assert_eq!(kept.entries, [], "a milestone needs its branch first");
        assert_eq!(kept.items.len(), 1, "a comment no longer waits by itself");
        assert_eq!((kept.items[0].issue, kept.items[0].since), (3, 20));
        assert_eq!(store.running().unwrap(), [(4, milestone("v0.1"))]);
    }

    #[test]
    fn what_a_commit_changed_is_kept_by_branch_while_the_commit_is_on_it() {
        let mut store = Store::open_in_memory().unwrap();
        let commit = |sha: &str, files: Vec<FileChange>| Commit {
            sha: sha.to_owned(),
            parent: format!("{sha}^"),
            files,
        };
        let file = |path: &str, kind, lines| FileChange {
            path: path.to_owned(),
            kind,
            lines,
        };
        let first = commit(
            "a",
            vec![
                file("z.png", ChangeKind::Changed, None),
                file("b.rs", ChangeKind::Deleted, Some((0, 9))),
                file("a.rs", ChangeKind::Added, Some((3, 0))),
            ],
        );
        let (merge, last) = (commit("b", Vec::new()), commit("c", Vec::new()));
        let line = |commits: &[&str], new: &[&Commit]| Line {
            commits: commits.iter().map(|sha| (*sha).to_owned()).collect(),
            new: new.iter().map(|&commit| commit.clone()).collect(),
        };
        let both = BTreeSet::from(["m/1".to_owned(), "m/2".to_owned()]);
        assert_eq!(store.commits(&both).unwrap(), Commits::new());

        store
            .keep_commits("m/1", &line(&["a", "b"], &[&first, &merge]))
            .unwrap();
        store.keep_commits("m/2", &line(&["a"], &[&first])).unwrap();
        // What is known is not read again, and what is said twice is kept once.
        store
            .keep_commits("m/1", &line(&["a", "b", "c"], &[&merge, &last]))
            .unwrap();
        let known = store.commits(&both).unwrap();
        assert_eq!(known["m/1"], [first.clone(), merge, last.clone()]);
        assert_eq!(known["m/2"], [first]);
        let one = BTreeSet::from(["m/2".to_owned()]);
        assert_eq!(store.commits(&one).unwrap().len(), 1);

        store.keep_commits("m/1", &line(&["c"], &[])).unwrap();
        store.keep_commits("m/2", &line(&[], &[])).unwrap();
        let known = store.commits(&both).unwrap();
        assert_eq!(known["m/1"], [last], "its history was written anew");
        assert_eq!(known["m/2"].len(), 1, "it merged");
    }

    #[test]
    fn a_step_without_a_session_can_be_taken_out_again() {
        let mut store = Store::open_in_memory().unwrap();
        let ci = NewStep {
            issue: 1,
            step: Step::Ci,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: None,
            started_at: 1,
        };
        let empty = store.start_step(&ci).unwrap();
        store.drop_step(empty).unwrap();
        assert_eq!(store.steps_for_issue(1).unwrap(), []);
        let worked = store.start_step(&ci).unwrap();
        store.set_session_id(worked, "s").unwrap();
        assert!(store.drop_step(worked).is_err(), "what a session did stays");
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

    #[test]
    fn the_worktrees_of_a_project_that_moved_are_where_it_is_now() {
        let mut store = Store::open_in_memory().unwrap();
        for (issue, branch) in [(1, Some("feat/x")), (2, Some("feat/y")), (3, None)] {
            let old = |branch: &str| PathBuf::from("C:/old.worktrees").join(branch);
            store
                .start_step(&NewStep {
                    issue,
                    step: Step::Implement,
                    attempt: 1,
                    session_id: None,
                    worktree: branch.map(old),
                    branch: branch.map(str::to_owned),
                    started_at: 1,
                })
                .unwrap();
        }
        let new = |branch: &str| PathBuf::from("C:/new.worktrees").join(branch);
        store.set_worktrees(new).unwrap();
        let steps = store.last_steps().unwrap();
        assert_eq!(steps[&1].worktree, Some(new("feat/x")));
        assert_eq!(steps[&2].worktree, Some(new("feat/y")));
        assert_eq!(steps[&3].worktree, None);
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
    fn a_word_of_version_5_covers_nothing_that_is_open() {
        let sql = "INSERT INTO approvals (pr, head) VALUES (9, 'abc');";
        let word = Approval {
            head: "abc".to_owned(),
            said: Said::default(),
        };
        let approved = old_log(5, sql).load().unwrap().approved;
        assert_eq!(approved, BTreeMap::from([(9, word)]));
    }

    #[test]
    fn migrates_an_empty_database_to_the_current_schema() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let tables = [
            "approvals",
            "changes",
            "commits",
            "entries",
            "messages",
            "milestones",
            "needs_you",
            "rounds",
            "run",
            "running",
            "steps",
        ];
        assert_eq!(table_names(&store), tables);
        assert_eq!(store.load().unwrap(), Kept::default());
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let mut store = Store::open_in_memory().unwrap();
        let kept = Kept {
            items: vec![item(1, "why")],
            ..Kept::default()
        };
        store.save(&kept, None, None).unwrap();
        migrate(&mut store.conn).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.load().unwrap(), kept);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(migrate(&mut conn).is_err());
    }

    /// Something in every field.
    fn full() -> Kept {
        let first = Round {
            pr: Some(9),
            finished_head: Some("f".to_owned()),
            merged_at: Some(30),
            tidied: true,
            ..Round::new("M1", "milestone/m1", 10)
        };
        let second = Round {
            pr: Some(12),
            changes_asked: true,
            without_words: true,
            updated: true,
            accepted: true,
            ..Round::new("M1", "milestone/m1-2", 40)
        };
        let thrown_away = Round {
            discarded_at: Some(50),
            ..Round::new("M2", "milestone/m2", 45)
        };
        Kept {
            run_state: RunState::Pausing,
            failures: 1,
            entries: vec![
                Switch {
                    entry: milestone("M2"),
                    on: false,
                },
                Switch {
                    entry: Entry::Issue(7),
                    on: true,
                },
                Switch {
                    entry: milestone("M1"),
                    on: true,
                },
            ],
            rounds: vec![first, second, thrown_away],
            items: vec![
                item(3, "Its checks are red"),
                Item {
                    kind: ItemKind::Question,
                    question: Some("Which one?\n- a".to_owned()),
                    ..item(4, "Its session has a question")
                },
            ],
            approved: BTreeMap::from([(
                12,
                Approval {
                    head: "abc".to_owned(),
                    said: Said {
                        others: 2,
                        threads: 1,
                    },
                },
            )]),
            no_checks: NoChecks {
                round: true,
                default: false,
            },
            milestones: [(3, "M1"), (4, "M2")]
                .map(|(number, title)| (number, title.to_owned()))
                .into(),
        }
    }

    #[test]
    fn everything_the_driver_keeps_round_trips() {
        let mut store = Store::open_in_memory().unwrap();
        let mut kept = full();
        store.save(&kept, None, None).unwrap();
        assert_eq!(store.load().unwrap(), kept);
        store.save(&kept, None, None).unwrap();
        assert_eq!(store.load().unwrap(), kept, "nothing doubles");

        kept.entries.remove(0);
        kept.items.remove(0);
        kept.items.push(item(5, "later"));
        kept.approved.clear();
        kept.no_checks = NoChecks {
            round: false,
            default: true,
        };
        kept.rounds[1].pr = None;
        kept.rounds[1].changes_asked = false;
        store.save(&kept, None, None).unwrap();
        assert_eq!(store.load().unwrap(), kept);
    }

    #[test]
    fn every_run_state_and_kind_of_item_round_trips() {
        let mut store = Store::open_in_memory().unwrap();
        for run_state in [
            RunState::Idle,
            RunState::Running,
            RunState::Pausing,
            RunState::Paused,
        ] {
            let kept = Kept {
                run_state,
                ..Kept::default()
            };
            store.save(&kept, None, None).unwrap();
            assert_eq!(store.load().unwrap(), kept);
        }
        for kind in [
            ItemKind::Question,
            ItemKind::Failed,
            ItemKind::Look,
            ItemKind::Stopped,
            ItemKind::Paused,
            ItemKind::WorktreeKept,
            ItemKind::WorktreeSeen,
            ItemKind::Astray,
        ] {
            let kept = Kept {
                items: vec![Item {
                    kind,
                    ..item(1, "why")
                }],
                ..Kept::default()
            };
            store.save(&kept, None, None).unwrap();
            assert_eq!(store.load().unwrap(), kept);
        }
    }

    #[test]
    fn a_milestones_new_title_reaches_its_round_and_what_runs_for_it() {
        let mut store = Store::open_in_memory().unwrap();
        let mut kept = full();
        let on = [milestone("M1"), milestone("M2"), Entry::Issue(9)];
        for (issue, entry) in (1..).zip(&on) {
            store.save(&kept, Some((issue, entry)), None).unwrap();
        }
        // The owner swaps two titles.
        kept.milestones = [(3, "M2"), (4, "M1")]
            .map(|(number, title)| (number, title.to_owned()))
            .into();
        for round in &mut kept.rounds {
            let other = if round.milestone == "M1" { "M2" } else { "M1" };
            round.milestone = other.to_owned();
        }
        store.save(&kept, None, None).unwrap();
        assert_eq!(store.load().unwrap(), kept);
        let now = [milestone("M2"), milestone("M1"), Entry::Issue(9)];
        let now: Vec<_> = (1..).zip(now).collect();
        assert_eq!(store.running().unwrap(), now);
    }

    #[test]
    fn a_start_and_an_end_are_written_with_the_state() {
        let mut store = Store::open_in_memory().unwrap();
        let kept = Kept::default();
        let one = milestone("M1");
        store
            .save(&kept, Some((9, &Entry::Issue(9))), None)
            .unwrap();
        store.save(&kept, Some((4, &one)), None).unwrap();
        store.save(&kept, Some((4, &one)), None).unwrap();
        let both = [(4, one), (9, Entry::Issue(9))];
        assert_eq!(store.running().unwrap(), both);
        store.save(&kept, None, Some(4)).unwrap();
        store.save(&kept, None, Some(4)).unwrap();
        assert_eq!(store.running().unwrap(), both[1..]);
        store.set_ended(9).unwrap();
        assert_eq!(store.running().unwrap(), []);
    }

    #[test]
    fn a_closed_project_can_be_paused_unless_nothing_is_on() {
        for (before, after) in [
            (RunState::Running, RunState::Paused),
            (RunState::Pausing, RunState::Paused),
            (RunState::Paused, RunState::Paused),
            (RunState::Idle, RunState::Idle),
        ] {
            let mut store = Store::open_in_memory().unwrap();
            let kept = Kept {
                run_state: before,
                ..Kept::default()
            };
            store.save(&kept, None, None).unwrap();
            store.pause().unwrap();
            assert_eq!(store.load().unwrap().run_state, after);
        }
    }

    #[test]
    fn a_restart_finds_what_was_saved() {
        let name = "store-restart";
        let mut before = Store::open_shared_memory(name).unwrap();
        before.save(&full(), None, None).unwrap();
        let after = Store::open_shared_memory(name).unwrap();
        assert_eq!(after.load().unwrap(), full());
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

        let all = store.all_steps().unwrap();
        let ids = |issue| -> Vec<i64> { all[&issue].iter().map(|step| step.id).collect() };
        assert_eq!((ids(7), ids(8)), (vec![first, second], vec![second + 1]));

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
                    talked_to: None,
                    gate: None,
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
                    talked_to: None,
                    gate: None,
                },
            ]
        );
    }

    #[test]
    fn a_run_of_the_gate_round_trips_before_and_after_its_end() {
        let mut store = Store::open_in_memory().unwrap();
        let step = NewStep {
            step: Step::Gate,
            ..step_of(50)
        };
        let id = store.start_step(&step).unwrap();
        let read = |store: &Store| store.steps_for_issue(50).unwrap().remove(0);
        assert_eq!((read(&store).step, read(&store).gate), (Step::Gate, None));
        let mut run = GateRun {
            command: "ctest".to_owned(),
            head: "r1".to_owned(),
            took: None,
            exit_code: None,
        };
        store.set_gate(id, &run).unwrap();
        assert_eq!(read(&store).gate, Some(run.clone()));
        run.took = Some(90);
        run.exit_code = Some(-1);
        store.set_gate(id, &run).unwrap();
        assert_eq!(read(&store).gate, Some(run));
    }

    #[test]
    fn the_newest_result_of_the_gate_on_a_commit_counts() {
        let mut store = Store::open_in_memory().unwrap();
        let mut ran = |head: &str, took, exit_code| {
            let id = store.start_step(&step_of(50)).unwrap();
            let run = GateRun {
                command: "ctest".to_owned(),
                head: head.to_owned(),
                took,
                exit_code,
            };
            store.set_gate(id, &run).unwrap();
            store.steps_for_issue(50).unwrap()
        };
        let steps = ran("r1", Some(1), Some(0));
        assert_eq!(gate_passed(&steps, "r1"), Some(true));
        assert_eq!(gate_passed(&steps, "r2"), None);
        let steps = ran("r2", None, None);
        assert_eq!(gate_passed(&steps, "r2"), None, "it still runs");
        assert_eq!(last_gate(&steps).unwrap().head, "r1");
        let steps = ran("r1", Some(9), None);
        assert_eq!(gate_passed(&steps, "r1"), Some(false), "out of time");
        assert_eq!(last_gate(&steps).unwrap().took, Some(9));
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
    fn ending_an_unknown_step_is_an_error() {
        let mut store = Store::open_in_memory().unwrap();
        assert!(store.end_step(42, 1, Outcome::Stopped).is_err());
    }

    fn step_of(issue: u64) -> NewStep {
        NewStep {
            issue,
            step: Step::Implement,
            attempt: 1,
            session_id: None,
            worktree: None,
            branch: None,
            started_at: 1,
        }
    }

    #[test]
    fn a_message_goes_to_one_session() {
        let mut store = Store::open_in_memory().unwrap();
        let one = store.start_step(&step_of(4)).unwrap();
        let two = store.start_step(&step_of(4)).unwrap();
        assert!(!store.has_message(4).unwrap());
        assert!(store.add_message(4, "use A").unwrap().is_some());
        assert_eq!(store.add_message(4, "use A").unwrap(), None, "sent again");
        assert!(store.has_message(4).unwrap() && !store.has_message(5).unwrap());
        store.add_message(4, "and B").unwrap();
        let refused = store.add_message(4, "or C").unwrap().unwrap();
        store.drop_message(refused).unwrap();

        assert!(store.take_messages(5, one).unwrap().is_empty());
        let both = ["use A", "and B"];
        assert_eq!(store.take_messages(4, one).unwrap(), both);
        assert_eq!(store.take_messages(4, one).unwrap(), both, "the same step");
        assert!(store.take_messages(4, two).unwrap().is_empty(), "once");
        assert!(!store.has_message(4).unwrap());
        store.return_messages(one).unwrap();
        assert!(store.has_message(4).unwrap(), "no session read them");
        assert_eq!(store.take_messages(4, two).unwrap(), both);
        assert!(
            store.add_message(4, "use A").unwrap().is_some(),
            "a new one"
        );
    }

    #[test]
    fn a_talk_belongs_to_the_issues_newest_step() {
        let mut store = Store::open_in_memory().unwrap();
        store.start_step(&step_of(4)).unwrap();
        store.start_step(&step_of(4)).unwrap();
        store.start_step(&step_of(5)).unwrap();
        store.set_talked_to(4, "s").unwrap();
        let talked = |store: &Store, issue| store.last_steps().unwrap()[&issue].talked_to.clone();
        assert_eq!(talked(&store, 4).as_deref(), Some("s"));
        assert_eq!(talked(&store, 5), None);
        let next = store.start_step(&step_of(4)).unwrap();
        assert_eq!(talked(&store, 4).as_deref(), Some("s"), "it may end early");
        store.clear_talked_to(next).unwrap();
        assert_eq!(talked(&store, 4), None);
        store.start_step(&step_of(4)).unwrap();
        assert_eq!(talked(&store, 4), None);
    }

    #[test]
    fn what_a_session_was_told_is_kept_until_it_read_it() {
        let mut store = Store::open_in_memory().unwrap();
        let one = store.start_step(&step_of(4)).unwrap();
        let two = store.start_step(&step_of(4)).unwrap();
        let tell = |store: &mut Store, text| store.add_told(4, one, text).unwrap();
        tell(&mut store, "read");
        store.settle_told(one).unwrap();
        let refused = tell(&mut store, "refused");
        store.drop_told(refused).unwrap();
        assert!(store.take_messages(4, one).unwrap().is_empty());

        tell(&mut store, "a");
        tell(&mut store, "b");
        assert_eq!(
            store.take_told(one).unwrap(),
            ["a", "b"],
            "the same session"
        );
        assert!(store.take_told(one).unwrap().is_empty(), "once");
        tell(&mut store, "c");
        store.return_told(one).unwrap();
        assert_eq!(store.take_messages(4, two).unwrap(), ["c"], "the next one");
        store.add_told(4, two, "d").unwrap();
        let again = store.take_messages(4, two).unwrap();
        assert_eq!(again, ["c", "d"], "after a restart");
    }

    #[test]
    fn the_data_dir_gets_the_database_and_the_transcripts_folder() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a project");
        {
            let mut store = Store::open_data_dir(&dir).unwrap();
            store.save(&full(), None, None).unwrap();
        }
        assert!(dir.join(DB_FILE).is_file());
        assert!(dir.join(TRANSCRIPTS_DIR).is_dir());
        let reopened = Store::open_data_dir(&dir).unwrap();
        assert_eq!(reopened.load().unwrap(), full());
    }
}
