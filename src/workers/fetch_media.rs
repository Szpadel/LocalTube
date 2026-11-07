use std::time::Duration;

use loco_rs::prelude::*;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::job_tracking::{manager::register_download_task, task::ActiveTask};
use crate::services::retry::RetryScheduler;
use crate::workers::download_queue::DownloadQueue;

const RETRY_DELAY: Duration = Duration::from_mins(5);

pub struct FetchMediaWorker {
    pub ctx: AppContext,
}

#[derive(Clone, Deserialize, Debug, Serialize)]
pub struct FetchMediaWorkerArgs {
    pub media_id: i32,
}

#[async_trait]
impl BackgroundWorker<FetchMediaWorkerArgs> for FetchMediaWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }
    async fn perform(&self, args: FetchMediaWorkerArgs) -> Result<()> {
        let Some(_admitted) = DownloadQueue::global().admit(args.media_id) else {
            info!(
                media_id = args.media_id,
                "Merged download request into the admitted download of the media"
            );
            return Ok(());
        };

        // Store ActiveTask (not queued)
        let mut task: Option<ActiveTask> = None;

        // Try to execute the download operation
        let result = async {
            let media = crate::models::medias::Medias::find_by_id(args.media_id)
                .one(&self.ctx.db)
                .await
                .map_err(Box::from)?;
            if media.is_none() {
                return Ok(());
            }
            let media = media.unwrap();
            if media.media_path.is_some() {
                return Ok(());
            }

            let metadata = media.get_metadata();
            if metadata.is_none() {
                return Ok(());
            }
            let metadata = metadata.unwrap();

            let source = media
                .find_related(crate::models::_entities::sources::Entity)
                .one(&self.ctx.db)
                .await?;
            if source.is_none() {
                // TODO: delete media
                return Ok(());
            }
            let source = source.unwrap();

            let source_metadata = source.get_metadata();
            if source_metadata.is_none() {
                return Ok(());
            }
            let source_metadata = source_metadata.unwrap();

            // Register task as Queued
            let queued = register_download_task(metadata.title.clone());

            // Take a task slot and transition to Active
            // This is where the task actually waits if all slots are taken!
            let active = queued.start(crate::ytdlp::ytdlp_concurrency()).await;
            active.update_status("Downloading...".to_string());

            task = Some(active);

            info!(
                "{}: Downloading {}",
                &source_metadata.source_provider, &metadata.title,
            );

            // This is where errors are most likely to happen
            let url = crate::ytdlp::WebUrl::parse(&metadata.original_url)?;
            let file_path = crate::ytdlp::download_media(&url, &source).await?;

            info!(
                "{} Downloaded {} to {}",
                &source_metadata.source_provider, &metadata.title, file_path
            );

            let media_update = crate::models::_entities::medias::ActiveModel {
                id: Set(media.id),
                media_path: Set(Some(file_path)),
                ..Default::default()
            };
            crate::models::medias::Medias::update(media_update)
                .exec(&self.ctx.db)
                .await?;

            Ok(())
        }
        .await;

        // Handle errors if any - only mark failed if we still have the task
        if let Err(e) = &result {
            error!("Download failed: {}", e);

            // Report the error if we have a task
            if let Some(t) = task.take() {
                let error_msg = match e {
                    Error::Message(msg) => format!("Download failed: {msg}"),
                    _ => format!(
                        "Download failed: {}",
                        e.to_string().split('\n').next().unwrap_or("Unknown error")
                    ),
                };
                t.mark_failed(error_msg);
            }

            schedule_media_retry(self.ctx.clone(), args.media_id);
        } else {
            // On success, mark the task as complete for metrics
            if let Some(t) = task.take() {
                t.complete();
            }
        }

        // Return the original result to propagate errors properly
        result
    }
}

fn schedule_media_retry(ctx: AppContext, media_id: i32) {
    let Some(retry) = DownloadQueue::global().reserve_retry(media_id) else {
        info!(media_id, "A retry of the media download is pending already");
        return;
    };
    info!(media_id, "Rescheduling media download in 5 minutes");

    let check_ctx = ctx.clone();
    let action_ctx = ctx;

    RetryScheduler::spawn_detached(
        RETRY_DELAY,
        move || {
            let ctx = check_ctx.clone();
            async move {
                let media = crate::models::medias::Medias::find_by_id(media_id)
                    .one(&ctx.db)
                    .await
                    .map_err(Box::from)?;
                Ok(media.is_some_and(|m| m.media_path.is_none()))
            }
        },
        move || async move {
            // The job can fail, and then it must be able to schedule the
            // next retry.
            drop(retry);
            FetchMediaWorker::perform_later(&action_ctx, FetchMediaWorkerArgs { media_id })
                .await
                .map(|_| ())
        },
    );
}

#[cfg(test)]
mod tests {
    use super::{FetchMediaWorker, FetchMediaWorkerArgs};
    use crate::{
        app::App,
        models::{_entities, medias::MediaMetadata, sources::SourceMetadata},
        workers::download_queue::DownloadQueue,
    };
    use loco_rs::{bgworker::BackgroundWorker, testing::prelude::*};
    use sea_orm::{ActiveModelTrait, Set};
    use serial_test::serial;

    #[tokio::test]
    #[serial]
    async fn download_request_merges_into_admitted_download_of_same_media() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source_metadata = SourceMetadata {
            uploader: "Uploader".to_string(),
            items: 0,
            source_provider: "Youtube".to_string(),
            list_kind: None,
            list_count: None,
            list_order: None,
            list_tab: None,
            list_tabs: None,
        };
        let source = _entities::sources::ActiveModel {
            url: Set("https://example.com/channel".to_string()),
            fetch_last_days: Set(7),
            refresh_frequency: Set(24),
            sponsorblock: Set(String::new()),
            metadata: Set(Some(serde_json::to_value(source_metadata).unwrap())),
            ..Default::default()
        }
        .insert(&boot.app_context.db)
        .await
        .expect("source should be inserted");
        // A download of this URL fails at once, before yt-dlp starts.
        let media_metadata = MediaMetadata {
            title: "Video".to_string(),
            description: None,
            duration: 60,
            extractor_key: "Youtube".to_string(),
            original_url: "not a web url".to_string(),
            timestamp: 0,
        };
        let media = _entities::medias::ActiveModel {
            url: Set(media_metadata.original_url.clone()),
            source_id: Set(source.id),
            metadata: Set(Some(serde_json::to_value(media_metadata).unwrap())),
            ..Default::default()
        }
        .insert(&boot.app_context.db)
        .await
        .expect("media should be inserted");
        let _admitted = DownloadQueue::global()
            .admit(media.id)
            .expect("no download of the new media is admitted");

        let result = FetchMediaWorker::build(&boot.app_context)
            .perform(FetchMediaWorkerArgs { media_id: media.id })
            .await;

        assert!(result.is_ok(), "the request must merge: {result:?}");
    }
}
