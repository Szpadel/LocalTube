//! Coalesces download jobs per media.
//!
//! A media has at most one admitted download job and at most one pending
//! retry. A request for a media with an admitted job adds no job: that job
//! reads the media when it runs. A failed job schedules a retry only when no
//! retry of the media is pending. Thus repeated requests and failures cannot
//! start parallel retry chains for one media.

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

static GLOBAL: LazyLock<DownloadQueue> = LazyLock::new(DownloadQueue::default);

/// Admits download jobs and retries per media.
#[derive(Debug, Default)]
pub struct DownloadQueue {
    /// Media with an admitted job.
    jobs: Mutex<HashSet<i32>>,
    /// Media with a pending retry.
    retries: Mutex<HashSet<i32>>,
}

impl DownloadQueue {
    /// Returns the queue that the download worker uses.
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    /// Admits a download job for `media_id`.
    ///
    /// Returns `None` while a job of the media is admitted. That job reads
    /// the media when it runs, so the new job has no work.
    ///
    /// # Panics
    ///
    /// Panics if the job set mutex is poisoned.
    #[must_use]
    pub fn admit(&self, media_id: i32) -> Option<Reservation<'_>> {
        Reservation::take(&self.jobs, media_id)
    }

    /// Reserves the pending retry of `media_id`.
    ///
    /// Returns `None` while a retry of the media is pending. Drop the
    /// reservation before the retry requests its job. Otherwise a failure of
    /// that job cannot schedule the next retry.
    ///
    /// # Panics
    ///
    /// Panics if the retry set mutex is poisoned.
    #[must_use]
    pub fn reserve_retry(&self, media_id: i32) -> Option<Reservation<'_>> {
        Reservation::take(&self.retries, media_id)
    }
}

/// An admitted job or a pending retry of one media. Dropping it ends the
/// reservation.
#[derive(Debug)]
#[must_use]
pub struct Reservation<'a> {
    reserved: &'a Mutex<HashSet<i32>>,
    media_id: i32,
}

impl<'a> Reservation<'a> {
    fn take(reserved: &'a Mutex<HashSet<i32>>, media_id: i32) -> Option<Self> {
        if !reserved.lock().unwrap().insert(media_id) {
            return None;
        }
        Some(Self { reserved, media_id })
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.reserved.lock().unwrap().remove(&self.media_id);
    }
}

#[cfg(test)]
mod tests {
    use super::DownloadQueue;

    const MEDIA: i32 = 11;

    #[test]
    fn admits_one_job_per_media() {
        let queue = DownloadQueue::default();

        let admitted = queue.admit(MEDIA);

        assert!(admitted.is_some());
        assert!(queue.admit(MEDIA).is_none());
        assert!(queue.admit(MEDIA + 1).is_some());
    }

    #[test]
    fn ended_job_admits_a_new_job() {
        let queue = DownloadQueue::default();

        drop(queue.admit(MEDIA));

        assert!(queue.admit(MEDIA).is_some());
    }

    #[test]
    fn reserves_one_retry_per_media_beside_its_job() {
        let queue = DownloadQueue::default();
        let _admitted = queue.admit(MEDIA);

        let retry = queue.reserve_retry(MEDIA);

        assert!(retry.is_some());
        assert!(queue.reserve_retry(MEDIA).is_none());
        drop(retry);
        assert!(queue.reserve_retry(MEDIA).is_some());
    }
}
