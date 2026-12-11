use std::time::Duration;

use loco_rs::prelude::*;
use sea_orm::{Condition, Set};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::{
    job_tracking::{manager::register_refresh_task, task::ActiveTask},
    services::retry::RetryScheduler,
    workers::{
        fetch_media::{FetchMediaWorker, FetchMediaWorkerArgs},
        refresh_queue::{RefreshQueue, ServedBy},
    },
    ytdlp::{
        self, ListEntry, ListProbeMode, MediaListOrder, SourceListKind, SourceListOrder, WebUrl,
    },
};
use crate::{
    models::{
        _entities::{
            medias::ActiveModel as MediaActiveModel, sources::ActiveModel as SourceActiveModel,
        },
        medias::MediaMetadata,
        sources::SourceMetadata,
    },
    ytdlp::{probe_list_metadata, probe_list_tabs, stream_list_entries, SourceListTabOption},
};

const SMALL_LIST_THRESHOLD: u64 = 25;
const MAX_CONSECUTIVE_UNREAD: usize = 5;

// A retry reads the videos that a refresh could not read. Three retries five
// minutes apart cover a short failure, for example a rate limit. A longer
// failure waits for the next scheduled refresh. These values are a first
// choice and are not measured.
const VIDEO_RETRY_DELAY: Duration = Duration::from_mins(5);
const MAX_VIDEO_RETRIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshItemAgeDecision {
    Sync,
    DeleteStaleUndownloaded,
    Skip,
}

fn refresh_item_age_decision(
    media: Option<&crate::models::_entities::medias::Model>,
    item_timestamp: i64,
    fetch_before_timestamp: i64,
) -> RefreshItemAgeDecision {
    if item_timestamp >= fetch_before_timestamp {
        RefreshItemAgeDecision::Sync
    } else if media.is_some_and(|existing| existing.media_path.is_none()) {
        RefreshItemAgeDecision::DeleteStaleUndownloaded
    } else {
        RefreshItemAgeDecision::Skip
    }
}

fn probe_mode_for(metadata: Option<&SourceMetadata>) -> ListProbeMode {
    match metadata {
        None => ListProbeMode::OrderAware,
        Some(meta) => match meta.list_kind.as_ref() {
            Some(SourceListKind::Video) => ListProbeMode::Minimal,
            Some(SourceListKind::List) => {
                if meta.list_order.is_some() {
                    // Order is already known; keep it stable and just refresh counts.
                    ListProbeMode::Minimal
                } else {
                    // We do not know ordering yet; probe two items to infer it once.
                    ListProbeMode::OrderAware
                }
            }
            None => ListProbeMode::OrderAware,
        },
    }
}

/// Small lists are safe to scan fully; large lists need early stop.
fn is_small_list(list_kind: Option<&SourceListKind>, list_count: Option<u64>) -> bool {
    matches!(list_kind, Some(SourceListKind::List))
        && matches!(list_count, Some(count) if count <= SMALL_LIST_THRESHOLD)
}

fn stream_order_for(
    list_kind: Option<&SourceListKind>,
    list_order: Option<&SourceListOrder>,
) -> MediaListOrder {
    match list_kind {
        Some(SourceListKind::List) => match list_order {
            Some(SourceListOrder::OldestFirst) => MediaListOrder::Reverse,
            _ => MediaListOrder::Original,
        },
        _ => MediaListOrder::Original,
    }
}

fn normalize_tab_value(value: &str) -> String {
    let trimmed = value.trim();
    let path = strip_query_fragment(trimmed).trim_end_matches('/');
    if matches_known_tab_suffix(path) {
        path.to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

fn strip_query_fragment(value: &str) -> &str {
    value.split(['?', '#']).next().unwrap_or(value)
}

fn matches_known_tab_suffix(value: &str) -> bool {
    value.ends_with("/videos")
        || value.ends_with("/streams")
        || value.ends_with("/shorts")
        || value.ends_with("/playlists")
}

fn strip_known_tab_suffix(path: &str) -> &str {
    for suffix in ["/videos", "/streams", "/shorts", "/playlists"] {
        if let Some(stripped) = path.strip_suffix(suffix) {
            return stripped;
        }
    }
    path
}

fn tab_matches_source(tab_url: &str, source_url: &str) -> bool {
    let tab_path = strip_query_fragment(tab_url).trim_end_matches('/');
    let source_path = strip_query_fragment(source_url).trim_end_matches('/');
    if matches_known_tab_suffix(tab_path) || matches_known_tab_suffix(source_path) {
        strip_known_tab_suffix(tab_path) == strip_known_tab_suffix(source_path)
    } else {
        normalize_tab_value(tab_url) == normalize_tab_value(source_url)
    }
}

fn resolve_selected_tab(
    existing: Option<&SourceMetadata>,
    tabs: &[SourceListTabOption],
) -> Option<String> {
    let selected = existing.and_then(|m| m.list_tab.as_ref())?;
    let selected_norm = normalize_tab_value(selected);
    tabs.iter()
        .find(|tab| normalize_tab_value(&tab.url) == selected_norm)
        .map(|tab| tab.url.clone())
}

async fn find_existing_media(
    db: &DatabaseConnection,
    source_id: i32,
    original_url: &str,
) -> Result<Option<crate::models::_entities::medias::Model>> {
    Ok(crate::models::medias::Medias::find()
        .filter(
            Condition::all()
                .add(crate::models::_entities::medias::Column::SourceId.eq(source_id))
                .add(crate::models::_entities::medias::Column::Url.contains(original_url)),
        )
        .one(db)
        .await
        .map_err(Box::from)?)
}

async fn sync_media_item(
    db: &DatabaseConnection,
    source_id: i32,
    source_uploader: &str,
    metadata: crate::models::medias::MediaMetadata,
    fetch_before_timestamp: i64,
) -> Result<Option<i32>> {
    let existing_media = find_existing_media(db, source_id, &metadata.original_url).await?;
    match refresh_item_age_decision(
        existing_media.as_ref(),
        metadata.timestamp,
        fetch_before_timestamp,
    ) {
        RefreshItemAgeDecision::Skip => Ok(None),
        RefreshItemAgeDecision::DeleteStaleUndownloaded => {
            if let Some(media) = existing_media {
                info!(
                    "{}: Removing stale undownloaded media {}",
                    source_uploader, metadata.title
                );
                media.delete(db).await?;
            }
            Ok(None)
        }
        RefreshItemAgeDecision::Sync => {
            if let Some(media) = existing_media {
                let media_update = MediaActiveModel {
                    id: Set(media.id),
                    metadata: Set(Some(
                        serde_json::to_value(metadata.clone()).map_err(Error::msg)?,
                    )),
                    ..Default::default()
                };
                crate::models::medias::Medias::update(media_update)
                    .exec(db)
                    .await?;
                media_needing_download(db, &media, source_uploader, &metadata.title).await
            } else {
                let media_insert = MediaActiveModel {
                    source_id: Set(source_id),
                    url: Set(metadata.original_url.clone()),
                    metadata: Set(Some(serde_json::to_value(metadata).map_err(Error::msg)?)),
                    ..Default::default()
                };
                let media = crate::models::medias::Medias::insert(media_insert)
                    .exec(db)
                    .await?;
                Ok(Some(media.last_insert_id))
            }
        }
    }
}

/// Syncs a listed video that the database has, with its stored `metadata`.
/// Returns the media id when the video needs a download.
async fn sync_known_media(
    db: &DatabaseConnection,
    source_uploader: &str,
    media: crate::models::_entities::medias::Model,
    metadata: &MediaMetadata,
    fetch_before_timestamp: i64,
) -> Result<Option<i32>> {
    match refresh_item_age_decision(Some(&media), metadata.timestamp, fetch_before_timestamp) {
        RefreshItemAgeDecision::Skip => Ok(None),
        RefreshItemAgeDecision::DeleteStaleUndownloaded => {
            info!(
                "{}: Removing stale undownloaded media {}",
                source_uploader, metadata.title
            );
            media.delete(db).await?;
            Ok(None)
        }
        RefreshItemAgeDecision::Sync => {
            media_needing_download(db, &media, source_uploader, &metadata.title).await
        }
    }
}

/// Returns the id of `media` when it needs a download: it has no file, or
/// its file is missing. Clears the stored path of a missing file.
async fn media_needing_download(
    db: &DatabaseConnection,
    media: &crate::models::_entities::medias::Model,
    source_uploader: &str,
    title: &str,
) -> Result<Option<i32>> {
    let Some(media_path) = &media.media_path else {
        return Ok(Some(media.id));
    };
    if ytdlp::media_directory().join(media_path).exists() {
        return Ok(None);
    }

    warn!(
        "{}: Media file not found for {} expected file in {}",
        source_uploader, title, media_path
    );
    let media_update = MediaActiveModel {
        id: Set(media.id),
        media_path: Set(None),
        ..Default::default()
    };
    crate::models::medias::Medias::update(media_update)
        .exec(db)
        .await?;
    Ok(Some(media.id))
}

/// A listed video with the metadata that the scan uses.
enum ListedVideo {
    /// The database has the video. The scan uses the stored metadata and
    /// does not read it again.
    Known {
        media: crate::models::_entities::medias::Model,
        metadata: MediaMetadata,
    },
    /// The listing gave the metadata, or yt-dlp read it.
    Read(MediaMetadata),
}

impl ListedVideo {
    fn metadata(&self) -> &MediaMetadata {
        match self {
            Self::Known { metadata, .. } | Self::Read(metadata) => metadata,
        }
    }

    async fn sync(
        self,
        db: &DatabaseConnection,
        source_id: i32,
        uploader: &str,
        fetch_before_timestamp: i64,
    ) -> Result<Option<i32>> {
        match self {
            Self::Known { media, metadata } => {
                sync_known_media(db, uploader, media, &metadata, fetch_before_timestamp).await
            }
            Self::Read(metadata) => {
                sync_media_item(db, source_id, uploader, metadata, fetch_before_timestamp).await
            }
        }
    }
}

/// A listed video whose metadata yt-dlp could not read.
struct UnreadVideo {
    url: WebUrl,
    error: Error,
}

/// Gets the metadata of the listed `entry`. Reads it with yt-dlp only when
/// the listing has no metadata and the database does not have the video.
///
/// Returns `Ok(Err(_))` when yt-dlp cannot read the video. That failure
/// affects only this video.
///
/// # Errors
///
/// Returns an error if the database query fails.
async fn read_listed_video(
    db: &DatabaseConnection,
    source_id: i32,
    entry: ListEntry,
) -> Result<std::result::Result<ListedVideo, UnreadVideo>> {
    let url = match entry {
        ListEntry::Resolved(metadata) => return Ok(Ok(ListedVideo::Read(metadata.into()))),
        ListEntry::Unresolved { url, .. } => url,
    };

    // The database stores the `original_url` of a video. For a listed
    // video, that is the listed URL, see `ListEntry::Unresolved`.
    let known = find_existing_media(db, source_id, url.as_str())
        .await?
        .and_then(|media| Some((media.get_metadata()?, media)));
    if let Some((metadata, media)) = known {
        return Ok(Ok(ListedVideo::Known { media, metadata }));
    }

    info!(%url, "Reading metadata of a listed video");
    Ok(match ytdlp::fetch_video_metadata(&url).await {
        Ok(metadata) => Ok(ListedVideo::Read(metadata.into())),
        Err(error) => Err(UnreadVideo { url, error }),
    })
}

async fn cleanup_out_of_window_media(
    db: &DatabaseConnection,
    source_id: i32,
    fetch_before_timestamp: i64,
    source_uploader: &str,
) -> Result<()> {
    let medias = crate::models::medias::Medias::find()
        .filter(crate::models::_entities::medias::Column::SourceId.eq(source_id))
        .all(db)
        .await?;

    for media in medias {
        let Some(metadata) = media.get_metadata() else {
            continue;
        };
        if metadata.timestamp >= fetch_before_timestamp {
            continue;
        }

        if media.media_path.is_some() {
            info!(
                "{}: Removing old media {}",
                source_uploader, &metadata.title
            );
            media.remove_media_files()?;
        } else {
            info!(
                "{}: Removing stale undownloaded media {}",
                source_uploader, &metadata.title
            );
        }
        media.delete(db).await?;
    }
    Ok(())
}

/// A source after its metadata refresh.
struct ProbedSource {
    metadata: SourceMetadata,
    /// The list that the refresh scans: the source URL or its selected tab.
    list_url: WebUrl,
}

/// Probes the list behind `source`, saves the new source metadata, and
/// returns it.
#[allow(clippy::too_many_lines)]
async fn update_source_metadata(
    db: &DatabaseConnection,
    source: &crate::models::_entities::sources::Model,
) -> Result<ProbedSource> {
    let existing_metadata = source.get_metadata();
    let source_url = WebUrl::parse(&source.url)?;
    let list_tabs = match probe_list_tabs(&source_url).await {
        Ok(tabs) => tabs,
        Err(err) => {
            // Tab probing is best-effort; preserve prior tabs on transient failures.
            warn!(error = %err, "failed to probe list tabs");
            existing_metadata
                .as_ref()
                .and_then(|m| m.list_tabs.clone())
                .unwrap_or_default()
        }
    };
    let has_tabs = !list_tabs.is_empty();
    let url_tab_option = list_tabs
        .iter()
        .find(|tab| normalize_tab_value(&tab.url) == normalize_tab_value(&source.url))
        .map(|tab| tab.url.clone());
    let source_url_matches_tab = url_tab_option.is_some();
    let url_tab = url_tab_option;
    // Only reuse a stored tab when it still matches the current source URL.
    let stored_tab = existing_metadata
        .as_ref()
        .and_then(|m| m.list_tab.clone())
        .filter(|tab| tab_matches_source(tab, &source.url));
    let selected_tab = if has_tabs {
        let resolved_tab = resolve_selected_tab(existing_metadata.as_ref(), &list_tabs);
        let default_tab = list_tabs.first().map(|tab| tab.url.clone());
        match (resolved_tab, url_tab.clone(), default_tab) {
            (Some(stored), _, _) => Some(stored),
            (None, Some(url), _) => Some(url),
            (None, None, Some(first)) => Some(first),
            (None, None, None) => None,
        }
    } else {
        stored_tab.clone()
    };
    // Avoid reusing cached counts/order when the effective tab changed.
    let tab_changed = selected_tab.as_ref().map(|tab| normalize_tab_value(tab))
        != stored_tab.as_ref().map(|tab| normalize_tab_value(tab));
    let list_tabs = if has_tabs { Some(list_tabs) } else { None };
    let list_tab = if has_tabs {
        selected_tab.clone()
    } else {
        stored_tab
    };
    let effective_url = match selected_tab.as_ref() {
        Some(selected)
            if source_url_matches_tab
                && normalize_tab_value(selected) == normalize_tab_value(&source.url) =>
        {
            // Preserve query/fragment for tabbed URLs while storing canonical tab.
            source.url.clone()
        }
        Some(selected) => selected.clone(),
        None => source.url.clone(),
    };
    // A tab URL comes from the remote site.
    let effective_url = WebUrl::parse(&effective_url)?;
    let probe_mode = probe_mode_for(existing_metadata.as_ref());
    // Delegate list detection to yt-dlp so all providers stay supported.
    let probe = probe_list_metadata(&effective_url, probe_mode)
        .await
        .map_err(|e| Error::string(&format!("Failed to probe source metadata: {e}")))?;
    let list_kind = Some(probe.list_kind);
    let mut list_count = probe.list_count.or_else(|| {
        if tab_changed {
            None
        } else {
            existing_metadata.as_ref().and_then(|m| m.list_count)
        }
    });
    if has_tabs && selected_tab.is_none() {
        // Tab containers report the number of tabs, not the number of videos.
        list_count = None;
    }
    // Once order is known, keep it stable across refreshes.
    let list_order = probe.list_order.or_else(|| {
        if tab_changed {
            None
        } else {
            existing_metadata
                .as_ref()
                .and_then(|m| m.list_order.clone())
        }
    });
    let uploader = probe
        .uploader
        .or_else(|| existing_metadata.as_ref().map(|m| m.uploader.clone()))
        .unwrap_or_else(|| source.url.clone());
    let source_provider = probe
        .source_provider
        .or_else(|| {
            existing_metadata
                .as_ref()
                .map(|m| m.source_provider.clone())
        })
        .unwrap_or_else(|| "unknown".to_string());
    // For single videos, enforce a count of 1 to keep UI consistent.
    let items = match list_kind {
        Some(SourceListKind::Video) => 1,
        Some(SourceListKind::List) => list_count
            .or_else(|| {
                if tab_changed || (has_tabs && selected_tab.is_none()) {
                    Some(0)
                } else {
                    existing_metadata.as_ref().map(|m| m.items)
                }
            })
            .unwrap_or(0),
        None => existing_metadata.as_ref().map_or(0, |m| m.items),
    };

    let source_metadata = SourceMetadata {
        uploader,
        items,
        source_provider,
        list_kind,
        list_count,
        list_order,
        list_tab,
        list_tabs,
    };

    let source_update = SourceActiveModel {
        id: Set(source.id),
        metadata: Set(Some(
            serde_json::to_value(source_metadata.clone())
                .map_err(|_| Error::string("Failed to serialize source metadata"))?,
        )),
        ..Default::default()
    };
    crate::models::sources::Sources::update(source_update)
        .exec(db)
        .await?;

    Ok(ProbedSource {
        metadata: source_metadata,
        list_url: effective_url,
    })
}

/// Decides where the scan of a source list stops.
///
/// Unreadable videos have no timestamp for the age check.
///
/// The scan reads a small list to its end. In other lists, it stops at the
/// first item before the fetch window, but only when the stream yields the
/// newest items first. The scan knows that from one of these:
///
/// - the list order in the source metadata,
/// - an earlier item in the fetch window,
/// - the timestamps of the first two items, when the list order is unknown.
///
/// The stored count of a small list can be wrong. Thus the scan reads at
/// most [`SMALL_LIST_THRESHOLD`] items of a small list before it can stop.
struct ScanCutoff {
    fetch_before_timestamp: i64,
    consecutive_unread: usize,
    small_list: bool,
    saw_item_in_window: bool,
    order: OrderEvidence,
}

/// What a scan knows about the order of its list.
enum OrderEvidence {
    /// The source metadata has the order. Then the stream yields the
    /// newest items first, see `stream_order_for`.
    Stored,
    /// The scan has no item yet.
    NoItem,
    /// The scan has one item, with this timestamp.
    FirstItem(i64),
    /// The scan has two items. `None` when their timestamps are equal.
    Inferred(Option<SourceListOrder>),
}

impl ScanCutoff {
    fn new(metadata: &SourceMetadata, fetch_before_timestamp: i64) -> Self {
        Self {
            fetch_before_timestamp,
            consecutive_unread: 0,
            small_list: is_small_list(metadata.list_kind.as_ref(), metadata.list_count),
            saw_item_in_window: false,
            order: if metadata.list_order.is_some() {
                OrderEvidence::Stored
            } else {
                OrderEvidence::NoItem
            },
        }
    }

    fn record_unread_and_check_limit(&mut self) -> bool {
        self.consecutive_unread += 1;
        self.consecutive_unread >= MAX_CONSECUTIVE_UNREAD
    }

    /// Records the item at 1-based `position` in the stream. Returns
    /// whether the scan stops before this item.
    ///
    /// Call it only for items with a known timestamp. A skipped position
    /// does not change the order inference.
    fn stops_at(&mut self, position: u64, timestamp: i64) -> bool {
        self.consecutive_unread = 0;
        self.infer_order(timestamp);
        if timestamp >= self.fetch_before_timestamp {
            self.saw_item_in_window = true;
            return false;
        }

        let reads_to_end = self.small_list && position <= SMALL_LIST_THRESHOLD;
        let newest_first = self.saw_item_in_window
            || matches!(
                self.order,
                OrderEvidence::Stored | OrderEvidence::Inferred(Some(SourceListOrder::NewestFirst))
            );
        !reads_to_end && newest_first
    }

    /// Infers the list order from the first two items when the source
    /// metadata has no order.
    fn infer_order(&mut self, timestamp: i64) {
        match self.order {
            OrderEvidence::NoItem => self.order = OrderEvidence::FirstItem(timestamp),
            OrderEvidence::FirstItem(first) => {
                self.order = OrderEvidence::Inferred(SourceListOrder::from_first_timestamps(
                    first, timestamp,
                ));
            }
            OrderEvidence::Stored | OrderEvidence::Inferred(_) => {}
        }
    }
}

async fn find_source(
    db: &DatabaseConnection,
    source_id: i32,
) -> Result<Option<crate::models::_entities::sources::Model>> {
    Ok(crate::models::sources::Sources::find_by_id(source_id)
        .one(db)
        .await
        .map_err(Box::from)?)
}

fn refresh_task_title(source: &crate::models::_entities::sources::Model) -> String {
    format!(
        "Refreshing {}",
        source
            .get_metadata()
            .map_or_else(|| source.url.clone(), |m| m.uploader.clone())
    )
}

fn refresh_failure_message(error: &Error) -> String {
    match error {
        Error::Message(msg) => msg.clone(),
        _ => format!(
            "Source refresh failed: {}",
            error
                .to_string()
                .split('\n')
                .next()
                .unwrap_or("Unknown error")
        ),
    }
}

pub struct FetchSourceInfoWorker {
    pub ctx: AppContext,
}

#[derive(Deserialize, Debug, Serialize)]
pub struct FetchSourceInfoWorkerArgs {
    pub source_id: i32,
    pub cause: RefreshCause,
}

/// Why a source needs a refresh.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum RefreshCause {
    /// The refresh interval of the source passed.
    Due,
    /// A user saved the source settings.
    SourceSaved,
    /// A refresh could not read the metadata of some videos. `attempt`
    /// counts the retries since the last refresh of another cause.
    VideoRetry { attempt: u32 },
}

impl RefreshCause {
    fn served_by(self) -> ServedBy {
        match self {
            // A running refresh reads each listed video that the database
            // does not have, also each video that failed before.
            Self::Due | Self::VideoRetry { .. } => ServedBy::AnyJob,
            // A running refresh can have read the old settings.
            Self::SourceSaved => ServedBy::WaitingJob,
        }
    }

    /// Returns the cause of the retry after a refresh of this cause could
    /// not read some videos. Returns `None` after [`MAX_VIDEO_RETRIES`].
    fn next_video_retry(self) -> Option<Self> {
        let attempt = match self {
            Self::VideoRetry { attempt } => attempt + 1,
            Self::Due | Self::SourceSaved => 1,
        };
        (attempt <= MAX_VIDEO_RETRIES).then_some(Self::VideoRetry { attempt })
    }
}

impl FetchSourceInfoWorker {
    /// Schedules a source refresh job while updating the `last_scheduled_refresh` timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if updating the source record or enqueueing the job fails.
    pub async fn schedule_refresh(ctx: &AppContext, source_id: i32) -> Result<()> {
        // Update the last_scheduled_refresh timestamp before scheduling the job
        let source_update = SourceActiveModel {
            id: Set(source_id),
            last_scheduled_refresh: Set(Some(chrono::Utc::now())),
            ..Default::default()
        };
        crate::models::sources::Sources::update(source_update)
            .exec(&ctx.db)
            .await?;

        // Now schedule the actual job
        Self::perform_later(
            ctx,
            FetchSourceInfoWorkerArgs {
                source_id,
                cause: RefreshCause::Due,
            },
        )
        .await?;
        Ok(())
    }

    /// Refreshes the source metadata and syncs the media of the source.
    ///
    /// Returns the number of listed videos whose metadata yt-dlp could not
    /// read.
    async fn refresh(&self, args: &FetchSourceInfoWorkerArgs, task: &ActiveTask) -> Result<usize> {
        // Requests merged into this job can have changed the source while it waited.
        let Some(source) = find_source(&self.ctx.db, args.source_id).await? else {
            return Ok(0);
        };
        info!("Fetching source info for {}", source.url);

        task.update_status("Fetching channel metadata...".to_string());
        let probed = update_source_metadata(&self.ctx.db, &source).await?;

        task.update_status("Fetching video list...".to_string());
        let fetch_before_timestamp = chrono::Utc::now()
            .checked_sub_signed(chrono::Duration::days(i64::from(source.fetch_last_days)))
            .unwrap()
            .timestamp();
        let unread_videos = self
            .sync_media_list(args, &probed, fetch_before_timestamp, task)
            .await?;

        task.update_status("Cleaning up old videos...".to_string());
        self.finish_refresh(
            source.id,
            &probed.metadata.uploader,
            fetch_before_timestamp,
            unread_videos,
        )
        .await
    }

    async fn finish_refresh(
        &self,
        source_id: i32,
        uploader: &str,
        fetch_before_timestamp: i64,
        unread_videos: usize,
    ) -> Result<usize> {
        cleanup_out_of_window_media(&self.ctx.db, source_id, fetch_before_timestamp, uploader)
            .await?;

        let source_update = SourceActiveModel {
            id: Set(source_id),
            last_refreshed_at: Set(Some(chrono::Utc::now())),
            ..Default::default()
        };
        crate::models::sources::Sources::update(source_update)
            .exec(&self.ctx.db)
            .await?;

        info!(unread_videos, "{uploader}: Finished source reindex");
        Ok(unread_videos)
    }

    /// Scans the media list of the source. Syncs each scanned item in the
    /// fetch window and queues the downloads that the items need.
    ///
    /// Returns the number of listed videos whose metadata yt-dlp could not
    /// read.
    async fn sync_media_list(
        &self,
        args: &FetchSourceInfoWorkerArgs,
        probed: &ProbedSource,
        fetch_before_timestamp: i64,
        task: &ActiveTask,
    ) -> Result<usize> {
        let metadata = &probed.metadata;
        let mut cutoff = ScanCutoff::new(metadata, fetch_before_timestamp);
        let stream_order =
            stream_order_for(metadata.list_kind.as_ref(), metadata.list_order.as_ref());
        let mut entries = stream_list_entries(&probed.list_url, stream_order).await;
        let mut position = 0;
        let mut unread_videos = 0;

        while let Some(entry) = entries.recv().await {
            let entry = entry?;
            position += 1;
            task.update_status(format!(
                "Processing video {position} ({})",
                entry.title().unwrap_or("untitled")
            ));
            let video = match read_listed_video(&self.ctx.db, args.source_id, entry).await? {
                Ok(video) => video,
                Err(unread) => {
                    self.handle_unread_video(args, &metadata.uploader, &mut cutoff, &unread)?;
                    unread_videos += 1;
                    continue;
                }
            };
            if cutoff.stops_at(position, video.metadata().timestamp) {
                break;
            }

            let download_media_id = video
                .sync(
                    &self.ctx.db,
                    args.source_id,
                    &metadata.uploader,
                    fetch_before_timestamp,
                )
                .await?;
            if let Some(media_id) = download_media_id {
                FetchMediaWorker::perform_later(&self.ctx, FetchMediaWorkerArgs { media_id })
                    .await?;
            }
        }
        Ok(unread_videos)
    }

    fn handle_unread_video(
        &self,
        args: &FetchSourceInfoWorkerArgs,
        uploader: &str,
        cutoff: &mut ScanCutoff,
        unread: &UnreadVideo,
    ) -> Result<()> {
        warn!(
            "{uploader}: Failed to read video {}: {}",
            unread.url, unread.error
        );
        if cutoff.record_unread_and_check_limit() {
            self.schedule_video_retry(args.source_id, args.cause);
            return Err(Error::Message(format!(
                "{uploader}: Failed to read {MAX_CONSECUTIVE_UNREAD} consecutive videos: {}",
                unread.error
            )));
        }
        Ok(())
    }

    /// Requests a refresh of the source after [`VIDEO_RETRY_DELAY`], so that
    /// it reads the videos that a refresh of `cause` could not read.
    fn schedule_video_retry(&self, source_id: i32, cause: RefreshCause) {
        let Some(retry) = cause.next_video_retry() else {
            warn!(
                source_id,
                "Unread videos wait for the next scheduled refresh of the source"
            );
            return;
        };
        info!(
            source_id,
            ?retry,
            delay_seconds = VIDEO_RETRY_DELAY.as_secs(),
            "Scheduled a retry of unread videos"
        );

        let check_ctx = self.ctx.clone();
        let action_ctx = self.ctx.clone();
        RetryScheduler::spawn_detached(
            VIDEO_RETRY_DELAY,
            move || async move { Ok(find_source(&check_ctx.db, source_id).await?.is_some()) },
            move || async move {
                Self::perform_later(
                    &action_ctx,
                    FetchSourceInfoWorkerArgs {
                        source_id,
                        cause: retry,
                    },
                )
                .await
                .map(|_| ())
            },
        );
    }
}

#[async_trait]
impl BackgroundWorker<FetchSourceInfoWorkerArgs> for FetchSourceInfoWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }

    async fn perform(&self, args: FetchSourceInfoWorkerArgs) -> Result<()> {
        let Some(waiting) = RefreshQueue::global().admit(args.source_id, args.cause.served_by())
        else {
            info!(
                source_id = args.source_id,
                cause = ?args.cause,
                "Merged refresh request into an admitted refresh of the source"
            );
            return Ok(());
        };
        let Some(source) = find_source(&self.ctx.db, args.source_id).await? else {
            return Ok(());
        };

        // A refresh waits first until no other refresh of its source runs.
        // It waits for a task slot only after that, so it does not keep a
        // slot that it cannot use.
        let queued = register_refresh_task(refresh_task_title(&source));
        let turn = waiting.wait_for_turn().await;
        let task = queued.start(ytdlp::ytdlp_concurrency()).await;
        let _running = turn.start();

        match self.refresh(&args, &task).await {
            Ok(unread_videos) => {
                // The listing worked, so the refresh succeeded. Only the
                // unread videos need another attempt.
                task.complete();
                if unread_videos > 0 {
                    self.schedule_video_retry(args.source_id, args.cause);
                }
                Ok(())
            }
            Err(error) => {
                error!("Source refresh failed: {}", error);
                task.mark_failed(refresh_failure_message(&error));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        cleanup_out_of_window_media, read_listed_video, sync_known_media, sync_media_item,
        FetchSourceInfoWorker, FetchSourceInfoWorkerArgs, ListedVideo, RefreshCause, ScanCutoff,
    };
    use crate::{
        app::App,
        models::{_entities, sources::SourceMetadata},
        workers::refresh_queue::{RefreshQueue, ServedBy},
        ytdlp::{ListEntry, SourceListKind, SourceListOrder, WebUrl},
    };
    use loco_rs::testing::prelude::*;
    use loco_rs::{app::AppContext, bgworker::BackgroundWorker};
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    use serial_test::serial;

    use crate::models::medias::MediaMetadata;

    /// Items with a timestamp before this value are outside the fetch window.
    const FETCH_BEFORE: i64 = 1_000;

    fn list_metadata(
        list_count: Option<u64>,
        list_order: Option<SourceListOrder>,
    ) -> SourceMetadata {
        SourceMetadata {
            uploader: "Uploader".to_string(),
            items: 0,
            source_provider: "Youtube".to_string(),
            list_kind: Some(SourceListKind::List),
            list_count,
            list_order,
            list_tab: None,
            list_tabs: None,
        }
    }

    /// Returns the 1-based position of the item before which the scan stops.
    fn stop_position(
        metadata: &SourceMetadata,
        timestamps: impl IntoIterator<Item = i64>,
    ) -> Option<u64> {
        let mut cutoff = ScanCutoff::new(metadata, FETCH_BEFORE);
        (1..)
            .zip(timestamps)
            .find(|&(position, timestamp)| cutoff.stops_at(position, timestamp))
            .map(|(position, _)| position)
    }

    #[test]
    fn scan_stops_at_first_old_item_when_order_is_known() {
        let metadata = list_metadata(None, Some(SourceListOrder::NewestFirst));

        assert_eq!(stop_position(&metadata, [1_200, 1_100, 900, 800]), Some(3));
    }

    #[test]
    fn scan_stops_at_second_old_item_when_unknown_order_descends() {
        let metadata = list_metadata(None, None);

        assert_eq!(stop_position(&metadata, [900, 800, 700, 600]), Some(2));
    }

    #[test]
    fn scan_infers_order_from_first_two_items_with_timestamps() {
        let metadata = list_metadata(None, None);
        let mut cutoff = ScanCutoff::new(&metadata, FETCH_BEFORE);

        // Position 1 is a video that the scan could not read.
        assert!(!cutoff.record_unread_and_check_limit());
        assert!(!cutoff.stops_at(2, 900));
        assert!(cutoff.stops_at(3, 800));
    }

    #[test]
    fn scan_fails_only_after_five_consecutive_unreadable_videos() {
        let metadata = list_metadata(Some(11), Some(SourceListOrder::NewestFirst));
        let mut cutoff = ScanCutoff::new(&metadata, FETCH_BEFORE);

        for _ in 0..4 {
            assert!(!cutoff.record_unread_and_check_limit());
        }
        assert!(!cutoff.stops_at(5, 1_200));
        for _ in 0..4 {
            assert!(!cutoff.record_unread_and_check_limit());
        }
        assert!(cutoff.record_unread_and_check_limit());
    }

    #[test]
    fn scan_continues_when_unknown_order_ascends() {
        let metadata = list_metadata(None, None);

        assert_eq!(stop_position(&metadata, [600, 700, 800, 900]), None);
    }

    #[test]
    fn scan_reads_small_list_to_its_end() {
        let metadata = list_metadata(Some(25), Some(SourceListOrder::NewestFirst));

        assert_eq!(stop_position(&metadata, (0..25).map(|age| 900 - age)), None);
    }

    #[test]
    fn scan_stops_when_small_list_has_more_items_than_its_count() {
        let metadata = list_metadata(Some(2), Some(SourceListOrder::NewestFirst));

        assert_eq!(
            stop_position(&metadata, (0..500).map(|age| 900 - age)),
            Some(26)
        );
    }

    async fn insert_source(ctx: &AppContext) -> _entities::sources::Model {
        _entities::sources::ActiveModel {
            url: Set("https://example.com/channel".to_string()),
            fetch_last_days: Set(7),
            refresh_frequency: Set(24),
            sponsorblock: Set(String::new()),
            metadata: Set(None),
            last_refreshed_at: Set(None),
            last_scheduled_refresh: Set(None),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .expect("source should be inserted")
    }

    fn media_metadata(original_url: &str, title: &str, timestamp: i64) -> MediaMetadata {
        MediaMetadata {
            title: title.to_string(),
            description: None,
            duration: 60,
            extractor_key: "youtube".to_string(),
            original_url: original_url.to_string(),
            timestamp,
        }
    }

    async fn insert_media(
        ctx: &AppContext,
        source_id: i32,
        metadata: &MediaMetadata,
        media_path: Option<&str>,
    ) -> _entities::medias::Model {
        _entities::medias::ActiveModel {
            url: Set(metadata.original_url.clone()),
            source_id: Set(source_id),
            metadata: Set(Some(
                serde_json::to_value(metadata).expect("metadata should serialize"),
            )),
            media_path: Set(media_path.map(str::to_string)),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .expect("media should be inserted")
    }

    /// Runs a refresh request for `source_id` while a refresh of the source
    /// runs. Returns whether the request merged into an admitted refresh.
    /// A request that is not merged waits until the running refresh ends.
    async fn request_merges(ctx: &AppContext, source_id: i32, cause: RefreshCause) -> bool {
        let worker = FetchSourceInfoWorker::build(ctx);
        let request = worker.perform(FetchSourceInfoWorkerArgs { source_id, cause });
        tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .is_ok_and(|result| result.is_ok())
    }

    #[tokio::test]
    #[serial]
    async fn scheduled_refresh_request_merges_into_running_refresh() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let _running = RefreshQueue::global()
            .admit(source.id, ServedBy::AnyJob)
            .expect("no refresh of the new source is admitted")
            .wait_for_turn()
            .await
            .start();

        assert!(request_merges(&boot.app_context, source.id, RefreshCause::Due).await);
        assert!(
            request_merges(
                &boot.app_context,
                source.id,
                RefreshCause::VideoRetry { attempt: 1 }
            )
            .await
        );
    }

    #[tokio::test]
    #[serial]
    async fn saved_source_request_merges_only_into_waiting_refresh() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let queue = RefreshQueue::global();
        let _running = queue
            .admit(source.id, ServedBy::AnyJob)
            .expect("no refresh of the new source is admitted")
            .wait_for_turn()
            .await
            .start();

        assert!(
            !request_merges(&boot.app_context, source.id, RefreshCause::SourceSaved).await,
            "a running refresh can have read the old settings"
        );

        let _waiting = queue
            .admit(source.id, ServedBy::WaitingJob)
            .expect("no refresh of the source waits");
        assert!(request_merges(&boot.app_context, source.id, RefreshCause::SourceSaved).await);
    }

    #[test]
    fn video_retries_end_after_the_maximum() {
        let mut cause = RefreshCause::Due;
        let mut attempts = Vec::new();
        while let Some(retry) = cause.next_video_retry() {
            attempts.push(retry);
            cause = retry;
        }

        assert_eq!(
            attempts,
            [
                RefreshCause::VideoRetry { attempt: 1 },
                RefreshCause::VideoRetry { attempt: 2 },
                RefreshCause::VideoRetry { attempt: 3 },
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn listed_video_in_database_is_not_read_again() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let url = "https://www.youtube.com/watch?v=known";
        insert_media(
            &boot.app_context,
            source.id,
            &media_metadata(url, "Known", 1_500),
            Some("Uploader/known.mkv"),
        )
        .await;

        // The test environment has no yt-dlp, so a read would fail.
        let video = read_listed_video(
            &boot.app_context.db,
            source.id,
            ListEntry::Unresolved {
                url: WebUrl::parse(url).expect("the test URL is valid"),
                title: Some("Known".to_string()),
            },
        )
        .await
        .expect("the database query must succeed");

        let Ok(ListedVideo::Known { metadata, .. }) = video else {
            panic!("the video must be known");
        };
        assert_eq!(metadata.timestamp, 1_500);
    }

    #[tokio::test]
    #[serial]
    async fn known_media_without_file_requests_download() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let metadata = media_metadata("https://www.youtube.com/watch?v=lost", "Lost", 1_500);
        let media = insert_media(
            &boot.app_context,
            source.id,
            &metadata,
            Some("Uploader/missing-file.mkv"),
        )
        .await;
        let media_id = media.id;

        let download = sync_known_media(
            &boot.app_context.db,
            "Uploader",
            media,
            &metadata,
            FETCH_BEFORE,
        )
        .await
        .expect("sync must succeed");

        assert_eq!(download, Some(media_id));
        let stored = _entities::medias::Entity::find_by_id(media_id)
            .one(&boot.app_context.db)
            .await
            .expect("query must succeed")
            .expect("media must stay");
        assert_eq!(stored.media_path, None);
    }

    #[tokio::test]
    #[serial]
    async fn sync_media_item_skips_out_of_window_new_media() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let cutoff = chrono::Utc::now().timestamp();
        let metadata = media_metadata("https://example.com/video-old", "Old Video", cutoff - 1);

        let queued = sync_media_item(
            &boot.app_context.db,
            source.id,
            "Uploader",
            metadata.clone(),
            cutoff,
        )
        .await
        .expect("sync should succeed");

        assert_eq!(queued, None);
        assert!(_entities::medias::Entity::find()
            .filter(_entities::medias::Column::SourceId.eq(source.id))
            .all(&boot.app_context.db)
            .await
            .expect("media query should succeed")
            .is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn sync_media_item_deletes_out_of_window_stale_row() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let cutoff = chrono::Utc::now().timestamp();
        let metadata = media_metadata("https://example.com/video-stale", "Stale Video", cutoff - 1);
        let stale = insert_media(&boot.app_context, source.id, &metadata, None).await;

        let queued = sync_media_item(
            &boot.app_context.db,
            source.id,
            "Uploader",
            metadata,
            cutoff,
        )
        .await
        .expect("sync should succeed");

        assert_eq!(queued, None);
        assert!(_entities::medias::Entity::find_by_id(stale.id)
            .one(&boot.app_context.db)
            .await
            .expect("media lookup should succeed")
            .is_none());
    }

    #[tokio::test]
    #[serial]
    async fn sync_media_item_inserts_in_window_media_and_requests_download() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let cutoff = chrono::Utc::now().timestamp();
        let metadata = media_metadata(
            "https://example.com/video-fresh",
            "Fresh Video",
            cutoff + 60,
        );

        let queued = sync_media_item(
            &boot.app_context.db,
            source.id,
            "Uploader",
            metadata.clone(),
            cutoff,
        )
        .await
        .expect("sync should succeed");

        let inserted_id = queued.expect("fresh media should request download");
        let inserted = _entities::medias::Entity::find_by_id(inserted_id)
            .one(&boot.app_context.db)
            .await
            .expect("media lookup should succeed")
            .expect("media row should exist");
        assert_eq!(inserted.url, metadata.original_url);
        assert!(inserted.media_path.is_none());
    }

    #[tokio::test]
    #[serial]
    async fn sync_media_item_skips_old_downloaded_row_without_requeue() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let cutoff = chrono::Utc::now().timestamp();
        let metadata = media_metadata(
            "https://example.com/video-downloaded",
            "Downloaded Video",
            cutoff - 1,
        );
        let existing = insert_media(
            &boot.app_context,
            source.id,
            &metadata,
            Some("existing/video-downloaded.mkv"),
        )
        .await;

        let queued = sync_media_item(
            &boot.app_context.db,
            source.id,
            "Uploader",
            metadata,
            cutoff,
        )
        .await
        .expect("sync should succeed");

        assert_eq!(queued, None);
        let preserved = _entities::medias::Entity::find_by_id(existing.id)
            .one(&boot.app_context.db)
            .await
            .expect("media lookup should succeed")
            .expect("downloaded row should remain until cleanup");
        assert_eq!(
            preserved.media_path.as_deref(),
            Some("existing/video-downloaded.mkv")
        );
    }

    #[tokio::test]
    #[serial]
    async fn cleanup_out_of_window_media_deletes_stale_and_downloaded_rows() {
        let boot = boot_test_with_create_db::<App>().await.unwrap();
        let source = insert_source(&boot.app_context).await;
        let cutoff = chrono::Utc::now().timestamp();
        let stale_metadata = media_metadata("https://example.com/video-stale", "Stale", cutoff - 1);
        let downloaded_metadata = media_metadata(
            "https://example.com/video-old",
            "Old Downloaded",
            cutoff - 1,
        );
        let fresh_metadata =
            media_metadata("https://example.com/video-fresh", "Fresh", cutoff + 60);
        let stale = insert_media(&boot.app_context, source.id, &stale_metadata, None).await;
        let downloaded = insert_media(
            &boot.app_context,
            source.id,
            &downloaded_metadata,
            Some("missing/video-old.mkv"),
        )
        .await;
        let fresh = insert_media(
            &boot.app_context,
            source.id,
            &fresh_metadata,
            Some("missing/video-fresh.mkv"),
        )
        .await;

        cleanup_out_of_window_media(&boot.app_context.db, source.id, cutoff, "Uploader")
            .await
            .expect("cleanup should succeed");

        assert!(_entities::medias::Entity::find_by_id(stale.id)
            .one(&boot.app_context.db)
            .await
            .expect("stale lookup should succeed")
            .is_none());
        assert!(_entities::medias::Entity::find_by_id(downloaded.id)
            .one(&boot.app_context.db)
            .await
            .expect("downloaded lookup should succeed")
            .is_none());
        assert!(_entities::medias::Entity::find_by_id(fresh.id)
            .one(&boot.app_context.db)
            .await
            .expect("fresh lookup should succeed")
            .is_some());
    }
}
