//! Shares reads of the repository. The poller, the worker and every running issue ask for the
//! same snapshot, often at the same time, and a read takes seconds.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use tokio::sync::OnceCell;

use super::{Failure, Github, Snapshot};

/// Reads the repository for everyone who asks. Who asks while a read runs gets the next one,
/// together with all others who asked meanwhile: a snapshot always began after it was asked
/// for, so it shows what the asker did to GitHub before.
pub struct Reader<G> {
    github: Arc<G>,
    /// The read that has not begun yet.
    next: Mutex<Option<Arc<Batch>>>,
    /// Held while a read runs.
    turn: tokio::sync::Mutex<()>,
}

/// One read and those who wait for it.
#[derive(Default)]
struct Batch {
    /// The branches any of them asks for.
    branches: Mutex<BTreeSet<String>>,
    read: OnceCell<Result<Arc<Snapshot>, Failure>>,
}

impl<G: Github> Reader<G> {
    pub fn new(github: Arc<G>) -> Self {
        Self {
            github,
            next: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
        }
    }

    /// The repository as it is from now on, with at least these branches.
    pub async fn read(&self, branches: &[String]) -> anyhow::Result<Arc<Snapshot>> {
        let batch = {
            let mut next = self.next.lock().expect("lock poisoned");
            let batch = Arc::clone(next.get_or_insert_default());
            let mut asked = batch.branches.lock().expect("lock poisoned");
            asked.extend(branches.iter().cloned());
            drop(asked);
            batch
        };
        // The first to get here reads. When its task ends before the read does, another one
        // that waits takes over.
        let read = batch.read.get_or_init(|| self.run(&batch)).await;
        read.clone().map_err(anyhow::Error::new)
    }

    async fn run(&self, batch: &Arc<Batch>) -> Result<Arc<Snapshot>, Failure> {
        let _turn = self.turn.lock().await;
        let branches: Vec<String> = {
            let mut next = self.next.lock().expect("lock poisoned");
            // Who asks from here on gets the next read.
            next.take_if(|next| Arc::ptr_eq(next, batch));
            let asked = batch.branches.lock().expect("lock poisoned");
            asked.iter().cloned().collect()
        };
        match self.github.snapshot(&branches).await {
            Ok(snapshot) => Ok(Arc::new(snapshot)),
            Err(error) => Err(Failure::shared(&error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::github::fake::{FakeGithub, issue};
    use crate::github::is_offline;

    const READ: Duration = Duration::from_millis(100);

    fn slow() -> (Arc<FakeGithub>, Arc<Reader<FakeGithub>>) {
        let github = Arc::new(FakeGithub::with("M1", vec![issue(1, "owner")]));
        github.slow_reads(READ);
        let reader = Arc::new(Reader::new(Arc::clone(&github)));
        (github, reader)
    }

    #[tokio::test(start_paused = true)]
    async fn all_who_ask_while_a_read_runs_share_the_next_one() {
        let (github, reader) = slow();
        let ask = |branch: &str| {
            let reader = Arc::clone(&reader);
            let branches = vec![branch.to_owned()];
            tokio::spawn(async move { reader.read(&branches).await.unwrap() })
        };
        github.add_branch("a", "a1");
        github.add_branch("b", "b1");
        github.add_branch("c", "c1");
        let first = ask("a");
        tokio::time::sleep(READ / 2).await;
        // The change comes while the first read runs, which may not have seen it.
        github.set("M1", vec![issue(1, "owner"), issue(2, "owner")]);
        let second = ask("b");
        let third = ask("c");
        let (first, second, third) = (
            first.await.unwrap(),
            second.await.unwrap(),
            third.await.unwrap(),
        );
        assert_eq!(github.reads(), 2);
        assert!(first.branches.contains_key("a"));
        assert!(Arc::ptr_eq(&second, &third));
        assert_eq!(second.issues.len(), 2);
        assert!(second.branches.contains_key("b") && second.branches.contains_key("c"));

        reader.read(&[]).await.unwrap();
        assert_eq!(github.reads(), 3, "a finished read is not served again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_that_goes_away_does_not_take_the_read_with_it() {
        let (github, reader) = slow();
        let ask = || {
            let reader = Arc::clone(&reader);
            tokio::spawn(async move { reader.read(&[]).await.unwrap().issues.len() })
        };
        let leader = ask();
        tokio::task::yield_now().await;
        let other = ask();
        tokio::task::yield_now().await;
        leader.abort();
        assert_eq!(other.await.unwrap(), 1);
        assert!(github.reads() <= 2);

        // Nobody is left to begin this one; the next who asks does.
        let gone = ask();
        tokio::task::yield_now().await;
        gone.abort();
        let _ = gone.await;
        assert_eq!(ask().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_failed_read_tells_everyone_whether_github_was_away() {
        let github = Arc::new(FakeGithub::with("M1", Vec::new()));
        let reader = Reader::new(Arc::clone(&github));
        github.go_offline(true);
        let error = reader.read(&[]).await.unwrap_err();
        assert!(is_offline(&error), "{error:#}");
        github.go_offline(false);
        assert!(reader.read(&[]).await.is_ok());
    }
}
