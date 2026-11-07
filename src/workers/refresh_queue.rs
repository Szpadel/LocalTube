//! Coalesces source refresh jobs per source.
//!
//! Each source has at most one running and one waiting refresh job. A
//! waiting job reads the source only when it starts. Thus it also serves
//! every request that arrives while it waits, and such a request adds no
//! job. A request can also let the running job serve it, see [`ServedBy`].
//!
//! A job moves through these stages:
//!
//! ```text
//! admit ─► WaitingRefresh ─wait_for_turn─► RefreshTurn ─start─► RunningRefresh
//! ```
//!
//! 1. `admit` returns `None` while a job of the source can serve the request.
//! 2. `wait_for_turn` waits until no other job of the source runs.
//! 3. The job takes a task slot, then calls `start` and reads the source.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use tokio::sync::OwnedMutexGuard;

static GLOBAL: LazyLock<RefreshQueue> = LazyLock::new(RefreshQueue::default);

/// Admits refresh jobs per source.
#[derive(Debug, Default)]
pub struct RefreshQueue {
    sources: Mutex<HashMap<i32, SourceJobs>>,
}

#[derive(Debug, Default)]
struct SourceJobs {
    /// Admitted jobs that did not end.
    admitted: usize,
    /// An admitted job did not start.
    has_waiting: bool,
    /// The job that holds this lock is the only job that refreshes the source.
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl RefreshQueue {
    /// Returns the queue that the refresh worker uses.
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    /// Admits a refresh job for `source_id`.
    ///
    /// Returns `None` when an admitted job of the source serves the request,
    /// as `served_by` sets. Then the new job has no work.
    ///
    /// # Panics
    ///
    /// Panics if the source map mutex is poisoned.
    #[must_use]
    pub fn admit(&self, source_id: i32, served_by: ServedBy) -> Option<WaitingRefresh<'_>> {
        let mut sources = self.sources.lock().unwrap();
        let jobs = sources.entry(source_id).or_default();
        let served = match served_by {
            ServedBy::AnyJob => jobs.admitted > 0,
            ServedBy::WaitingJob => jobs.has_waiting,
        };
        if served {
            return None;
        }
        jobs.has_waiting = true;
        jobs.admitted += 1;
        Some(WaitingRefresh {
            admission: Admission {
                queue: self,
                source_id,
                stage: Stage::Waiting,
            },
            turn: Arc::clone(&jobs.turn),
        })
    }

    fn mark_started(&self, source_id: i32) {
        let mut sources = self.sources.lock().unwrap();
        let jobs = sources
            .get_mut(&source_id)
            .expect("an admitted job keeps its source entry");
        jobs.has_waiting = false;
    }

    fn release(&self, source_id: i32, stage: Stage) {
        let mut sources = self.sources.lock().unwrap();
        let jobs = sources
            .get_mut(&source_id)
            .expect("an admitted job keeps its source entry");
        if stage == Stage::Waiting {
            jobs.has_waiting = false;
        }
        jobs.admitted -= 1;
        if jobs.admitted == 0 {
            sources.remove(&source_id);
        }
    }
}

/// The admitted jobs of a source that serve a new refresh request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServedBy {
    /// A waiting or a running job. Use it when the data that a running job
    /// reads is fresh enough for the request.
    AnyJob,
    /// Only a waiting job. Use it when the request can need data that a
    /// running job did not read, for example after a change of the source
    /// settings.
    WaitingJob,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Waiting,
    Running,
}

/// Ends the admission of a job when dropped.
#[derive(Debug)]
struct Admission<'a> {
    queue: &'a RefreshQueue,
    source_id: i32,
    stage: Stage,
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.queue.release(self.source_id, self.stage);
    }
}

/// An admitted refresh job that waits for its turn.
#[derive(Debug)]
#[must_use]
pub struct WaitingRefresh<'a> {
    admission: Admission<'a>,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl<'a> WaitingRefresh<'a> {
    /// Waits until no other job refreshes the source.
    ///
    /// The job still counts as waiting after this call, so requests for the
    /// source stay coalesced into it.
    pub async fn wait_for_turn(self) -> RefreshTurn<'a> {
        let turn = self.turn.lock_owned().await;
        RefreshTurn {
            turn,
            admission: self.admission,
        }
    }
}

/// A waiting refresh job that no other job of the source can run beside.
#[derive(Debug)]
#[must_use]
pub struct RefreshTurn<'a> {
    // Fields drop in declaration order: the turn passes on before the
    // admission ends.
    turn: OwnedMutexGuard<()>,
    admission: Admission<'a>,
}

impl<'a> RefreshTurn<'a> {
    /// Ends the waiting. A later request for the source admits a new job.
    ///
    /// Call this after the job has a task slot, immediately before the job
    /// reads the source. A request that arrives after this call can need
    /// data that the job did not read.
    ///
    /// # Panics
    ///
    /// Panics if the source map mutex is poisoned.
    pub fn start(mut self) -> RunningRefresh<'a> {
        self.admission.queue.mark_started(self.admission.source_id);
        self.admission.stage = Stage::Running;
        RunningRefresh {
            _turn: self.turn,
            _admission: self.admission,
        }
    }
}

/// A running refresh job. Dropping it ends the job.
#[derive(Debug)]
#[must_use]
pub struct RunningRefresh<'a> {
    // Fields drop in declaration order: the turn passes on before the
    // admission ends.
    _turn: OwnedMutexGuard<()>,
    _admission: Admission<'a>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{RefreshQueue, ServedBy};

    const SOURCE: i32 = 7;

    #[test]
    fn coalesces_requests_while_a_job_waits() {
        let queue = RefreshQueue::default();

        let waiting = queue.admit(SOURCE, ServedBy::WaitingJob);

        assert!(waiting.is_some());
        assert!(queue.admit(SOURCE, ServedBy::WaitingJob).is_none());
        assert!(queue.admit(SOURCE, ServedBy::AnyJob).is_none());
        assert!(queue.admit(SOURCE + 1, ServedBy::WaitingJob).is_some());
    }

    #[tokio::test]
    async fn coalesces_requests_until_the_job_starts() {
        let queue = RefreshQueue::default();
        let turn = queue
            .admit(SOURCE, ServedBy::WaitingJob)
            .unwrap()
            .wait_for_turn()
            .await;

        assert!(queue.admit(SOURCE, ServedBy::WaitingJob).is_none());

        let _running = turn.start();
        assert!(queue.admit(SOURCE, ServedBy::WaitingJob).is_some());
    }

    #[tokio::test]
    async fn running_job_serves_requests_that_any_job_serves() {
        let queue = RefreshQueue::default();
        let _running = queue
            .admit(SOURCE, ServedBy::AnyJob)
            .unwrap()
            .wait_for_turn()
            .await
            .start();

        assert!(queue.admit(SOURCE, ServedBy::AnyJob).is_none());
        assert!(queue.admit(SOURCE, ServedBy::WaitingJob).is_some());
    }

    #[tokio::test]
    async fn next_job_waits_until_the_running_job_ends() {
        let queue = RefreshQueue::default();
        let running = queue
            .admit(SOURCE, ServedBy::WaitingJob)
            .unwrap()
            .wait_for_turn()
            .await
            .start();
        let next = queue.admit(SOURCE, ServedBy::WaitingJob).unwrap();

        let mut next_turn = std::pin::pin!(next.wait_for_turn());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut next_turn)
                .await
                .is_err(),
            "the next job must not run beside the running job"
        );

        drop(running);
        let _turn = next_turn.await;
    }

    #[test]
    fn ended_job_admits_a_new_job() {
        let queue = RefreshQueue::default();

        drop(queue.admit(SOURCE, ServedBy::WaitingJob));

        assert!(queue.admit(SOURCE, ServedBy::WaitingJob).is_some());
    }

    #[tokio::test]
    async fn ended_jobs_leave_no_entry() {
        let queue = RefreshQueue::default();
        let running = queue
            .admit(SOURCE, ServedBy::WaitingJob)
            .unwrap()
            .wait_for_turn()
            .await
            .start();
        let waiting = queue.admit(SOURCE, ServedBy::WaitingJob).unwrap();

        drop(running);
        drop(waiting);

        assert!(queue.sources.lock().unwrap().is_empty());
    }
}
