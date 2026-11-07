//! Concurrency limit for tracked tasks. Downloads get free slots first.

use std::{
    pin::pin,
    sync::{Arc, Mutex as SyncMutex},
};

use tokio::sync::{Mutex, Notify};

use crate::job_tracking::task::TaskType;

/// Limits how many tracked tasks run at the same time.
///
/// Tasks of one type get slots in request order. A waiting download gets a
/// free slot before every waiting refresh. Thus a long queue of source
/// refreshes cannot hold back the downloads that the refreshes found.
///
/// ```text
/// waiting:     R1 R2 R3 (refreshes), D1 D2 (downloads)
/// start order: D1 D2 R1 R2 R3
/// ```
#[derive(Debug)]
pub struct TaskSlots {
    shared: Arc<Shared>,
    // Only the first waiting task of each type tries to take a slot.
    refresh_line: Mutex<()>,
    download_line: Mutex<()>,
}

#[derive(Debug)]
struct Shared {
    counts: SyncMutex<Counts>,
    /// Wakes the first waiting task of each type when a slot becomes free or
    /// when the last waiting download stops to wait.
    changed: Notify,
}

#[derive(Debug)]
struct Counts {
    free: usize,
    waiting_downloads: usize,
}

impl TaskSlots {
    /// Creates `limit` slots.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                counts: SyncMutex::new(Counts {
                    free: limit,
                    waiting_downloads: 0,
                }),
                changed: Notify::new(),
            }),
            refresh_line: Mutex::new(()),
            download_line: Mutex::new(()),
        }
    }

    /// Waits until a slot is free for a task of `task_type`.
    ///
    /// The slot stays taken until the returned slot is dropped. When the
    /// future is dropped before it completes, it takes no slot and does not
    /// delay other tasks.
    ///
    /// # Panics
    ///
    /// Panics if the slot counts mutex is poisoned.
    pub async fn acquire(&self, task_type: &TaskType) -> TaskSlot {
        let _waiting_download = match task_type {
            TaskType::DownloadVideo => Some(WaitingDownload::register(&self.shared)),
            TaskType::RefreshIndex => None,
        };
        let _first_in_line = self.line(task_type).lock().await;
        loop {
            // Register for the wake-up before the check, so that a slot
            // that becomes free after the check cannot go unnoticed.
            let mut changed = pin!(self.shared.changed.notified());
            changed.as_mut().enable();
            if self.shared.try_take(task_type) {
                return TaskSlot {
                    shared: Arc::clone(&self.shared),
                };
            }
            changed.await;
        }
    }

    /// Returns the number of free slots.
    ///
    /// # Panics
    ///
    /// Panics if the slot counts mutex is poisoned.
    #[must_use]
    pub fn available(&self) -> usize {
        self.shared.counts.lock().unwrap().free
    }

    fn line(&self, task_type: &TaskType) -> &Mutex<()> {
        match task_type {
            TaskType::RefreshIndex => &self.refresh_line,
            TaskType::DownloadVideo => &self.download_line,
        }
    }
}

impl Shared {
    /// Takes a free slot for a task of `task_type`. A refresh takes no slot
    /// while a download waits.
    fn try_take(&self, task_type: &TaskType) -> bool {
        let mut counts = self.counts.lock().unwrap();
        let yields_to_downloads = match task_type {
            TaskType::RefreshIndex => counts.waiting_downloads > 0,
            TaskType::DownloadVideo => false,
        };
        if counts.free == 0 || yields_to_downloads {
            return false;
        }
        counts.free -= 1;
        true
    }
}

/// A taken slot. Dropping it frees the slot.
#[derive(Debug)]
#[must_use]
pub struct TaskSlot {
    shared: Arc<Shared>,
}

impl Drop for TaskSlot {
    fn drop(&mut self) {
        self.shared.counts.lock().unwrap().free += 1;
        self.shared.changed.notify_waiters();
    }
}

/// Counts a download as waiting from its request until it has a slot or
/// stops to wait.
struct WaitingDownload<'a> {
    shared: &'a Shared,
}

impl<'a> WaitingDownload<'a> {
    fn register(shared: &'a Shared) -> Self {
        shared.counts.lock().unwrap().waiting_downloads += 1;
        Self { shared }
    }
}

impl Drop for WaitingDownload<'_> {
    fn drop(&mut self) {
        let mut counts = self.shared.counts.lock().unwrap();
        counts.waiting_downloads -= 1;
        let last_download = counts.waiting_downloads == 0;
        drop(counts);
        if last_download {
            self.shared.changed.notify_waiters();
        }
    }
}
