use crate::{job_tracking::slots::TaskSlots, ytdlp_debug};
use loco_rs::{Error, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::OnceLock;
use tokio::{io::AsyncBufReadExt, process::Command};
use tokio_process_terminate::TerminateExt;
use tracing::{info, warn};
use yt_dlp::client::deps::LibraryInstaller;

const LIBS_DIR: &str = "libs";
/// yt-dlp starts each error report on stderr with this prefix.
const ERROR_LINE_PREFIX: &str = "ERROR:";
/// The `ie_key` and `extractor_key` of the yt-dlp extractor for `YouTube`
/// channel tabs and playlists.
const YOUTUBE_TAB_EXTRACTOR: &str = "YoutubeTab";
static CONCURRENCY_SLOTS: OnceLock<TaskSlots> = OnceLock::new();

/// Returns the slots that limit how many yt-dlp tasks run at the same time.
///
/// `LOCALTUBE_YTDLP_CONCURRENCY` sets the limit: 1 to 8, default 4.
pub fn ytdlp_concurrency() -> &'static TaskSlots {
    const ENV_CONCURRENCY: &str = "LOCALTUBE_YTDLP_CONCURRENCY";
    CONCURRENCY_SLOTS.get_or_init(|| {
        let concurrency = std::env::var(ENV_CONCURRENCY)
            .ok()
            .and_then(|v| {
                v.parse::<usize>()
                    .map_err(|e| {
                        warn!(
                            "Warning: {} value '{}' is invalid: {}",
                            ENV_CONCURRENCY, v, e
                        );
                    })
                    .ok()
            })
            .unwrap_or(4);

        let limited_concurrency = concurrency.clamp(1, 8);
        if limited_concurrency != concurrency {
            warn!(
                "Warning: {} value {} is outside allowed range (1-8), using {}",
                ENV_CONCURRENCY, concurrency, limited_concurrency
            );
        }

        info!("yt-dlp concurrency: {}", limited_concurrency);

        TaskSlots::new(limited_concurrency)
    })
}

/// An absolute `http` or `https` URL. The yt-dlp functions accept no
/// other URL.
///
/// yt-dlp also reads other schemes, and it reads an argument that starts
/// with `-` as an option. A source URL comes from a user, and a listed URL
/// comes from the remote site, so the app checks each URL before yt-dlp
/// gets it. A URL with a scheme cannot start with `-`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebUrl(String);

impl WebUrl {
    /// Checks `url` and keeps it unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error unless `url` is an absolute `http` or `https` URL.
    pub fn parse(url: &str) -> Result<Self> {
        let parsed = url::Url::parse(url)
            .map_err(|error| Error::string(&format!("Invalid URL {url}: {error}")))?;
        match parsed.scheme() {
            "http" | "https" => Ok(Self(url.to_string())),
            scheme => Err(Error::string(&format!(
                "Unsupported URL scheme {scheme} in {url}: only http and https are allowed"
            ))),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for WebUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<std::ffi::OsStr> for WebUrl {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_ref()
    }
}

static MEDIA_DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

/// Returns the configured media directory path
#[must_use]
pub fn media_directory() -> &'static PathBuf {
    MEDIA_DIRECTORY.get_or_init(|| {
        std::env::var("LOCALTUBE_MEDIA_DIR").map_or_else(
            |_| {
                warn!("Warning: LOCALTUBE_MEDIA_DIR not set, using default: media");
                PathBuf::from("media")
            },
            PathBuf::from,
        )
    })
}

/// Returns the path to the yt-dlp executable
#[must_use]
pub fn yt_dlp_path() -> PathBuf {
    PathBuf::from(LIBS_DIR).join("yt-dlp")
}

/// Installs the latest yt-dlp release when `libs/yt-dlp` is missing.
///
/// The app installs no ffmpeg. It passes no `--ffmpeg-location`, so yt-dlp
/// runs the `ffmpeg` and `ffprobe` from `PATH`.
///
/// # Errors
///
/// Returns an error if the download or the installation fails.
pub async fn install_yt_dlp() -> Result<(), yt_dlp::error::Error> {
    if yt_dlp_path().exists() {
        return Ok(());
    }
    LibraryInstaller::new(PathBuf::from(LIBS_DIR))
        .install_youtube(None)
        .await?;
    Ok(())
}

/// Updates the yt-dlp binary to the latest stable release.
///
/// `yt-dlp --update` replaces its own file in steps: it renames the old file
/// away, renames the new file into place, and then makes it executable. A
/// yt-dlp start between these steps fails. Thus this function updates a copy
/// and renames the copy over `libs/yt-dlp` in one atomic step. yt-dlp
/// processes that run at that time keep the old file open and continue to
/// operate.
///
/// A failed attempt can leave the copy at `libs/yt-dlp.staged`. The next
/// attempt replaces it.
///
/// Returns the last line that yt-dlp wrote, for example
/// `Updated yt-dlp to stable@2026.08.19 from yt-dlp/yt-dlp`.
///
/// # Errors
///
/// Returns an error if the copy, the update, or the rename fails. In each
/// case, `libs/yt-dlp` stays unchanged.
pub async fn update_yt_dlp() -> Result<String> {
    update_binary_atomically(&yt_dlp_path()).await
}

/// Runs `--update` on a staged copy of the yt-dlp binary at `installed` and
/// renames the copy over `installed`. See [`update_yt_dlp`].
async fn update_binary_atomically(installed: &Path) -> Result<String> {
    replace_with_updated_copy(installed, |staged| async move {
        // When shutdown cancels this future, the update must stop too.
        // Otherwise it continues to change the staged copy after the app
        // stops.
        let output = Command::new(&staged)
            .arg("--update")
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                Error::string(&format!("Failed to start {}: {error}", staged.display()))
            })?;
        update_outcome(&output)
    })
    .await
}

/// Copies `installed` to a staged file and lets `update` change the staged
/// file. Renames the staged file over `installed` only when `update`
/// succeeds, and returns the result of `update`.
async fn replace_with_updated_copy<Update, UpdateFuture>(
    installed: &Path,
    update: Update,
) -> Result<String>
where
    Update: FnOnce(PathBuf) -> UpdateFuture,
    UpdateFuture: Future<Output = Result<String>>,
{
    let staged = installed.with_extension("staged");
    tokio::fs::copy(installed, &staged).await.map_err(|error| {
        Error::string(&format!(
            "Failed to copy {} to {}: {error}",
            installed.display(),
            staged.display()
        ))
    })?;

    let summary = update(staged.clone()).await?;

    tokio::fs::rename(&staged, installed)
        .await
        .map_err(|error| {
            Error::string(&format!(
                "Failed to rename {} to {}: {error}",
                staged.display(),
                installed.display()
            ))
        })?;
    Ok(summary)
}

/// Returns the last stdout line of a successful `yt-dlp --update` run.
///
/// # Errors
///
/// Returns an error with [`describe_run`] when the run failed.
fn update_outcome(output: &Output) -> Result<String> {
    if !output.status.success() {
        return Err(Error::string(&format!(
            "yt-dlp update failed {}",
            describe_run(output)
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.lines().last().unwrap_or_default().to_string())
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VideoMetadata {
    pub title: String,
    pub description: Option<String>,
    pub duration: u64,
    pub uploader: String,
    pub n_entries: Option<u64>,
    pub extractor_key: String,
    pub original_url: String,
    pub timestamp: i64,
    pub filename: String,
}

#[derive(Debug, PartialEq, Eq, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceListKind {
    Video,
    List,
}

#[derive(Debug, PartialEq, Eq, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceListOrder {
    NewestFirst,
    OldestFirst,
}

impl SourceListOrder {
    /// Infers the order of a list from the timestamps of its first two entries.
    ///
    /// Returns `None` when the timestamps are equal.
    #[must_use]
    pub fn from_first_timestamps(first: i64, second: i64) -> Option<Self> {
        match first.cmp(&second) {
            std::cmp::Ordering::Less => Some(Self::OldestFirst),
            std::cmp::Ordering::Greater => Some(Self::NewestFirst),
            std::cmp::Ordering::Equal => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Deserialize, Serialize)]
pub struct SourceListTabOption {
    pub url: String,
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaListOrder {
    Original,
    Reverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListProbeMode {
    Minimal,
    OrderAware,
}

#[derive(Debug, Clone)]
pub struct ListProbe {
    pub list_kind: SourceListKind,
    pub list_count: Option<u64>,
    pub list_order: Option<SourceListOrder>,
    pub uploader: Option<String>,
    pub source_provider: Option<String>,
}

#[derive(Deserialize)]
struct ProbeOutput {
    #[serde(rename = "_type")]
    kind: Option<String>,
    playlist_count: Option<u64>,
    uploader: Option<String>,
    extractor_key: Option<String>,
    entries: Option<Vec<Option<ProbeEntry>>>,
}

#[derive(Deserialize)]
struct ProbeEntry {
    #[serde(rename = "_type")]
    kind: Option<String>,
    timestamp: Option<i64>,
    upload_date: Option<String>,
    uploader: Option<String>,
    extractor_key: Option<String>,
    /// The extractor for the URL of an unresolved entry in a flat listing.
    ie_key: Option<String>,
    playlist_count: Option<u64>,
    webpage_url: Option<String>,
    url: Option<String>,
    title: Option<String>,
}

fn flatten_probe_entries(entries: Option<Vec<Option<ProbeEntry>>>) -> Vec<ProbeEntry> {
    entries.unwrap_or_default().into_iter().flatten().collect()
}

/// Describes how a finished yt-dlp run ended: its exit status and the `ERROR:` lines from stderr.
///
/// Example: `(exit status: 1) ERROR: [youtube] abc: Video unavailable`.
fn describe_run(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    describe_end(
        &output.status,
        stderr
            .lines()
            .filter(|line| line.starts_with(ERROR_LINE_PREFIX)),
    )
}

/// Formats `outcome` in parentheses, followed by `error_lines`, as [`describe_run`] does.
fn describe_end<'a>(
    outcome: &dyn Display,
    error_lines: impl IntoIterator<Item = &'a str>,
) -> String {
    let mut description = format!("({outcome})");
    for error_line in error_lines {
        description.push(' ');
        description.push_str(error_line);
    }
    description
}

/// Parses the JSON document that yt-dlp wrote to stdout.
///
/// # Errors
///
/// Returns an error with [`describe_run`] when stdout is empty or is not valid JSON for `T`.
/// When extraction fails, yt-dlp writes nothing to stdout, and only its `ERROR:` lines give the cause.
fn parse_stdout_json<T: DeserializeOwned>(output: &Output) -> Result<T> {
    if output.stdout.trim_ascii().is_empty() {
        return Err(Error::string(&format!(
            "yt-dlp wrote no JSON {}",
            describe_run(output)
        )));
    }
    serde_json::from_slice(&output.stdout).map_err(|parse_error| {
        Error::string(&format!(
            "yt-dlp wrote invalid JSON: {parse_error} {}",
            describe_run(output)
        ))
    })
}

/// Reads the metadata of the video at `url`. Downloads no media.
///
/// `--flat-playlist` keeps the run short when `url` is a list: yt-dlp then
/// prints the list entries without their metadata, and the result is an
/// error.
///
/// # Errors
///
/// Returns an error if yt-dlp cannot start, or if it prints no metadata of
/// one video. The error states the `ERROR:` lines of yt-dlp.
///
/// # Note
///
/// This function does not acquire a task slot. The caller must ensure
/// proper concurrency control (typically via `ActiveTask`).
pub async fn fetch_video_metadata(url: &WebUrl) -> Result<VideoMetadata> {
    // `--dump-json` gives the file name that `VideoMetadata` needs.
    // `--dump-single-json` gives no file name.
    let output = Command::new(yt_dlp_path())
        .arg("--dump-json")
        .arg("--flat-playlist")
        .arg("-t")
        .arg("sleep")
        .arg("--simulate")
        .arg(url)
        .kill_on_drop(true)
        .output()
        .await?;

    ytdlp_debug::log_ytdlp_json(
        "fetch_video_metadata",
        &output.stdout,
        Some(url.as_str()),
        None,
    )
    .await;
    parse_stdout_json(&output)
}

/// Probes list metadata for the given URL.
///
/// # Errors
///
/// Returns error if yt-dlp fails or the response parsing fails.
pub async fn probe_list_metadata(url: &WebUrl, mode: ListProbeMode) -> Result<ListProbe> {
    let item_spec = match mode {
        ListProbeMode::Minimal => "1:1",
        ListProbeMode::OrderAware => "1:2",
    };
    let output = Command::new(yt_dlp_path())
        .arg("--dump-single-json")
        .arg("-I")
        .arg(item_spec)
        .arg("--simulate")
        .arg(url)
        .output()
        .await?;

    // Use a tiny probe to avoid loading entire large lists just to detect order/count.
    ytdlp_debug::log_ytdlp_json(
        "probe_list_metadata",
        &output.stdout,
        Some(url.as_str()),
        None,
    )
    .await;
    let probe: ProbeOutput = parse_stdout_json(&output)?;
    let ProbeOutput {
        kind,
        playlist_count,
        uploader: probe_uploader,
        extractor_key: probe_extractor_key,
        entries,
    } = probe;
    let entries = flatten_probe_entries(entries);
    let list_kind = match kind.as_deref() {
        Some("video") => SourceListKind::Video,
        Some("playlist") => SourceListKind::List,
        _ => {
            if entries.is_empty() {
                SourceListKind::Video
            } else {
                SourceListKind::List
            }
        }
    };

    let list_count = playlist_count.or_else(|| entries.first().and_then(|e| e.playlist_count));

    let uploader = entries
        .first()
        .and_then(|e| e.uploader.clone())
        .or(probe_uploader);
    let source_provider = entries
        .first()
        .and_then(|e| e.extractor_key.clone())
        .or(probe_extractor_key);

    let list_order = match mode {
        ListProbeMode::OrderAware => detect_list_order(&entries),
        ListProbeMode::Minimal => None,
    };

    Ok(ListProbe {
        list_kind,
        list_count,
        list_order,
        uploader,
        source_provider,
    })
}

/// Probes list tabs for the given URL using a flat, tiny request.
///
/// A flat listing reads only the list pages and does not extract the
/// videos, so it takes seconds also for a large channel. A full listing
/// shows no additional tabs, because it only resolves the same entries.
/// Some extractors show tab URLs only in a flat listing.
///
/// # Errors
///
/// Returns error if yt-dlp fails or the response parsing fails.
pub async fn probe_list_tabs(url: &WebUrl) -> Result<Vec<SourceListTabOption>> {
    const TAB_PROBE_MAX: usize = 10;
    let output = Command::new(yt_dlp_path())
        .arg("--dump-single-json")
        .arg("--flat-playlist")
        .arg("-I")
        // Use a small cap to avoid scanning huge lists while still capturing all tabs.
        .arg(format!("1:{TAB_PROBE_MAX}"))
        .arg("--simulate")
        .arg(url)
        .output()
        .await?;
    ytdlp_debug::log_ytdlp_json(
        "probe_list_tabs",
        &output.stdout,
        Some(url.as_str()),
        Some("flat"),
    )
    .await;
    let probe: ProbeOutput = parse_stdout_json(&output)?;
    let entries = flatten_probe_entries(probe.entries);
    Ok(extract_list_tabs(&entries))
}

fn extract_list_tabs(entries: &[ProbeEntry]) -> Vec<SourceListTabOption> {
    let mut tabs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        let url = entry
            .webpage_url
            .as_ref()
            .or(entry.url.as_ref())
            .map(|u| normalize_tab_url(u));
        let Some(url) = url else {
            continue;
        };
        if !entry_is_tab_candidate(entry, &url) {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        let label = known_tab_label(&url)
            .map(str::to_string)
            .or_else(|| entry.title.clone())
            .unwrap_or_else(|| url.clone());
        tabs.push(SourceListTabOption { url, label });
    }
    tabs
}

/// Accepts entries with a known tab URL, and `YouTube` tabs and playlists.
///
/// A flat listing shows a channel tab as a resolved playlist and an entry
/// of a `/playlists` tab as an unresolved URL.
fn entry_is_tab_candidate(entry: &ProbeEntry, url: &str) -> bool {
    if known_tab_label(url).is_some() {
        return true;
    }
    let extractor = match entry.kind.as_deref() {
        Some("playlist") => entry.extractor_key.as_deref(),
        Some("url") => entry.ie_key.as_deref(),
        _ => None,
    };
    extractor == Some(YOUTUBE_TAB_EXTRACTOR)
}

fn normalize_tab_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

fn known_tab_label(url: &str) -> Option<&'static str> {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let url = url.trim_end_matches('/');
    if url.ends_with("/videos") {
        Some("Videos")
    } else if url.ends_with("/streams") {
        Some("Streams")
    } else if url.ends_with("/shorts") {
        Some("Shorts")
    } else if url.ends_with("/playlists") {
        Some("Playlists")
    } else {
        None
    }
}

fn detect_list_order(entries: &[ProbeEntry]) -> Option<SourceListOrder> {
    if entries.len() < 2 {
        return None;
    }

    let first = entry_timestamp(&entries[0])?;
    let second = entry_timestamp(&entries[1])?;
    SourceListOrder::from_first_timestamps(first, second)
}

fn entry_timestamp(entry: &ProbeEntry) -> Option<i64> {
    entry
        .timestamp
        .or_else(|| entry.upload_date.as_deref().and_then(parse_upload_date))
}

fn parse_upload_date(value: &str) -> Option<i64> {
    if value.len() != 8 || !value.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse::<i64>().ok()
}

/// An entry of a flat media listing.
#[derive(Debug)]
pub enum ListEntry {
    /// The listing names the video only. [`fetch_video_metadata`] reads its
    /// metadata. `url` is also the `original_url` of that metadata.
    Unresolved { url: WebUrl, title: Option<String> },
    /// The extractor gave the metadata of the video in the listing.
    Resolved(VideoMetadata),
}

impl ListEntry {
    /// Returns the title of the video, when the listing gives one.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        match self {
            Self::Unresolved { title, .. } => title.as_deref(),
            Self::Resolved(metadata) => Some(&metadata.title),
        }
    }
}

/// The fields of a flat listing entry that tell how to read the entry.
#[derive(Deserialize)]
struct ListEntryHeader {
    #[serde(rename = "_type")]
    kind: Option<String>,
    url: Option<String>,
    title: Option<String>,
}

/// Parses one JSON line of a flat listing.
///
/// # Errors
///
/// Returns an error if the line is no entry, or if an unresolved entry has
/// no [`WebUrl`].
fn parse_list_entry(line: &str) -> Result<ListEntry> {
    let header: ListEntryHeader = serde_json::from_str(line)?;
    match (header.kind.as_deref(), header.url) {
        (Some("url" | "url_transparent"), Some(url)) => Ok(ListEntry::Unresolved {
            url: WebUrl::parse(&url)?,
            title: header.title,
        }),
        _ => Ok(ListEntry::Resolved(serde_json::from_str(line)?)),
    }
}

/// Streams the entries of the media list at `url`.
///
/// The listing is flat: yt-dlp reads the list pages, but it does not read
/// the metadata of each video. Thus a large list takes seconds, and a
/// failure of one video does not stop the listing.
///
/// # Note
///
/// If yt-dlp cannot start, exits non-zero, or lists zero entries, a single
/// `Err` is sent before closing the channel. The error states the exit
/// status and the last `ERROR:` lines of yt-dlp. When the receiver is
/// dropped, yt-dlp is stopped.
///
/// This function does not acquire a task slot. The caller must ensure
/// proper concurrency control (typically via `ActiveTask`).
pub async fn stream_list_entries(
    url: &WebUrl,
    order: MediaListOrder,
) -> tokio::sync::mpsc::Receiver<Result<ListEntry>> {
    let binary = yt_dlp_path();
    let spawned = Command::new(&binary)
        .process_group(0)
        .arg("--dump-json")
        .arg("--flat-playlist")
        .arg("--simulate")
        .arg("-t")
        .arg("sleep")
        .args(match order {
            MediaListOrder::Original => &[][..],
            MediaListOrder::Reverse => &["-I", "::-1"][..],
        })
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Error::string(&format!("Failed to start {}: {error}", binary.display())));
    stream_entries_of(spawned, url.to_string())
}

/// Sends the entries that the `spawned` listing of `url` prints. See
/// [`stream_list_entries`].
fn stream_entries_of(
    spawned: Result<tokio::process::Child>,
    url: String,
) -> tokio::sync::mpsc::Receiver<Result<ListEntry>> {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        let mut cmd = match spawned {
            Ok(child) => child,
            Err(error) => {
                // The receiver treats a closed channel as the end of the list,
                // so a start failure must arrive as an `Err` item. A send fails
                // only when the receiver is gone, and then nobody needs it.
                let _ = tx.send(Err(error)).await;
                return;
            }
        };

        let stdout = cmd.stdout.take().expect("Failed to get yt-dlp stdout");
        let stderr = cmd.stderr.take().expect("Failed to get yt-dlp stderr");
        let mut stdout_lines = tokio::io::BufReader::new(stdout).lines();
        let mut stderr_lines = tokio::io::BufReader::new(stderr).lines();
        let mut stdout_done = false;
        let mut stderr_done = false;
        let mut items_emitted = 0usize;
        let mut error_lines = RecentErrorLines::default();

        while !stdout_done || !stderr_done {
            tokio::select! {
                line = stdout_lines.next_line(), if !stdout_done => {
                    match line {
                        Ok(Some(line)) => {
                            if line.is_empty() {
                                continue;
                            }
                            ytdlp_debug::log_ytdlp_line("stream_list_entries", &line, Some(&url), None).await;
                            let entry = match parse_list_entry(&line) {
                                Ok(entry) => entry,
                                Err(err) => {
                                    warn!(error = %err, "failed to parse yt-dlp JSON line");
                                    continue;
                                }
                            };
                            if tx.send(Ok(entry)).await.is_err() || tx.is_closed() {
                                // Receiver was dropped, terminate the command
                                if let Err(err) = cmd.terminate_wait().await {
                                    warn!(error = %err, "failed to terminate yt-dlp");
                                }
                                return;
                            }
                            items_emitted += 1;
                        }
                        Ok(None) => {
                            stdout_done = true;
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to read yt-dlp stdout line");
                            stdout_done = true;
                        }
                    }
                }
                line = stderr_lines.next_line(), if !stderr_done => {
                    match line {
                        Ok(Some(line)) => {
                            if line.is_empty() {
                                continue;
                            }
                            ytdlp_debug::log_ytdlp_line("stream_list_entries_stderr", &line, Some(&url), None).await;
                            error_lines.record(line);
                        }
                        Ok(None) => {
                            stderr_done = true;
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to read yt-dlp stderr line");
                            stderr_done = true;
                        }
                    }
                }
            }
        }

        let exit = cmd.wait().await;
        let exit_success = exit.as_ref().is_ok_and(std::process::ExitStatus::success);
        if stream_should_fail(exit_success, items_emitted) {
            let outcome = match &exit {
                Ok(status) => status.to_string(),
                Err(error) => format!("wait failed: {error}"),
            };
            let message = error_lines.stream_failure_message(items_emitted, &outcome);
            let _ = tx.send(Err(Error::string(&message))).await;
        }
    });
    rx
}

fn stream_should_fail(exit_success: bool, items_emitted: usize) -> bool {
    !exit_success || items_emitted == 0
}

/// The last `ERROR:` lines that a streaming yt-dlp run wrote to stderr.
#[derive(Debug, Default)]
struct RecentErrorLines(VecDeque<String>);

impl RecentErrorLines {
    /// An extractor that resolves the entries in a flat listing can report
    /// one error for each unavailable entry, so only the last lines are
    /// kept. They include the error that ended the run.
    const KEPT: usize = 5;

    /// Keeps `stderr_line` when it is an `ERROR:` line.
    fn record(&mut self, stderr_line: String) {
        if !stderr_line.starts_with(ERROR_LINE_PREFIX) {
            return;
        }
        if self.0.len() == Self::KEPT {
            self.0.pop_front();
        }
        self.0.push_back(stderr_line);
    }

    /// Describes a failed stream that emitted `items_emitted` items and ended with `outcome`.
    ///
    /// Example: `yt-dlp stream failed after 3 items (exit status: 1) ERROR: [youtube] abc: Video unavailable`.
    fn stream_failure_message(&self, items_emitted: usize, outcome: &dyn Display) -> String {
        format!(
            "yt-dlp stream failed after {items_emitted} items {}",
            describe_end(outcome, self.0.iter().map(String::as_str))
        )
    }
}

/// Downloads media from given URL
///
/// # Errors
///
/// Returns error if download fails, source metadata is missing or invalid paths are encountered
///
/// # Note
///
/// This function does not acquire the concurrency semaphore. The caller
/// must ensure proper concurrency control (typically via `ActiveTask`).
pub async fn download_media(
    url: &WebUrl,
    source: &crate::models::_entities::sources::Model,
) -> Result<String> {
    let media_dir = media_directory();
    let source_name = source
        .get_metadata()
        .map(|m| {
            m.uploader
                .chars()
                .filter(|c| {
                    c.is_alphanumeric()
                        || matches!(c, '-' | '_' | ' ' | '.' | '(' | ')' | '[' | ']')
                })
                .collect::<String>()
        })
        .ok_or_else(|| Error::string("Missing source metadata"))?;
    let source_dir = media_dir.join(source_name);
    tokio::fs::create_dir_all(&source_dir).await?;
    // we reserialize to ensure we have only valid input
    let sponsorblock = source.get_sponsorblock_categories().serialize();
    let output = Command::new(yt_dlp_path())
        .arg("--dump-json")
        .arg("-t")
        .arg("sleep")
        .arg("--restrict-filenames")
        .arg("--write-info-json")
        .arg(format!(
            "--sponsorblock-remove={}",
            if sponsorblock.is_empty() {
                "-all"
            } else {
                &sponsorblock
            }
        ))
        .arg(format!("--paths={}", source_dir.display()))
        .arg("--max-downloads=1")
        .arg("--no-simulate")
        .arg("--remux-video=mkv")
        .arg("--embed-metadata")
        .arg("--embed-subs")
        .arg("--embed-thumbnail")
        .arg(url)
        .output()
        .await?;

    ytdlp_debug::log_ytdlp_json(
        "download_media",
        &output.stdout,
        Some(url.as_str()),
        Some(&format!("source_id={}", source.id)),
    )
    .await;
    let video_metadata: VideoMetadata = parse_stdout_json(&output)?;

    // yt-dlp do not report remuxed file path, we need to check if it exists
    // check if video_metadata.filename with .mkv extension exists if not check if video_metadata.filename exists
    // use existing file if it exists, error out if none exists
    let video_path = PathBuf::from(&video_metadata.filename);
    let video_path = if video_path.with_extension("mkv").exists() {
        video_path.with_extension("mkv")
    } else if video_path.exists() {
        video_path
    } else {
        return Err(Error::string(&format!(
            "yt-dlp created no media file {}",
            describe_run(&output)
        )));
    };

    Ok(PathBuf::from(&video_path)
        .strip_prefix(media_dir)
        .map_err(|_| Error::string("Invalid media path"))?
        .to_string_lossy()
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        detect_list_order, extract_list_tabs, flatten_probe_entries, parse_list_entry,
        parse_stdout_json, replace_with_updated_copy, stream_entries_of, stream_should_fail,
        update_outcome, ListEntry, ProbeEntry, ProbeOutput, RecentErrorLines, SourceListOrder,
        SourceListTabOption, WebUrl,
    };
    use loco_rs::Error;
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::{ExitStatus, Output};

    /// Temporary directory that is removed when the value is dropped.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("localtube-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).expect("scratch directory should be created");
            Self(path)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            // A leftover directory in the system temp directory does not affect other tests.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn list_stream_reports_start_failure_as_error() {
        let start_failure = Err(Error::string("Failed to start libs/yt-dlp: not found"));

        let mut stream = stream_entries_of(start_failure, "https://example.com/list".to_string());
        let item = stream
            .recv()
            .await
            .expect("a start failure must arrive as an item");

        let error = item.expect_err("the item must be an error").to_string();
        assert_eq!(error, "Failed to start libs/yt-dlp: not found");
        assert!(
            stream.recv().await.is_none(),
            "the stream must end after the error"
        );
    }

    #[tokio::test]
    async fn failed_update_keeps_installed_binary() {
        let scratch = ScratchDir::new();
        let installed = scratch.0.join("yt-dlp");
        std::fs::write(&installed, "old release").expect("binary should be written");

        let error = replace_with_updated_copy(&installed, |staged| async move {
            std::fs::write(staged, "partial release").expect("staged copy should be written");
            Err(Error::string("yt-dlp update failed (exit status: 100)"))
        })
        .await
        .expect_err("update must fail")
        .to_string();

        assert_eq!(error, "yt-dlp update failed (exit status: 100)");
        assert_eq!(
            std::fs::read_to_string(&installed).expect("binary should be readable"),
            "old release"
        );
    }

    #[tokio::test]
    async fn successful_update_replaces_installed_binary() {
        let scratch = ScratchDir::new();
        let installed = scratch.0.join("yt-dlp");
        std::fs::write(&installed, "old release").expect("binary should be written");

        let summary = replace_with_updated_copy(&installed, |staged| async move {
            let copy = std::fs::read_to_string(&staged).expect("staged copy should be readable");
            assert_eq!(copy, "old release", "the update must start from a copy");
            std::fs::write(staged, "new release").expect("staged copy should be written");
            Ok("Updated yt-dlp to stable@2026.08.19 from yt-dlp/yt-dlp".to_string())
        })
        .await
        .expect("update must succeed");

        assert_eq!(
            summary,
            "Updated yt-dlp to stable@2026.08.19 from yt-dlp/yt-dlp"
        );
        assert_eq!(
            std::fs::read_to_string(&installed).expect("binary should be readable"),
            "new release"
        );
        assert!(!installed.with_extension("staged").exists());
    }

    #[test]
    fn update_outcome_reports_error_lines_of_failed_update() {
        let run = finished_run(100, "", "ERROR: Unable to obtain version info\n");

        let error = update_outcome(&run)
            .expect_err("a failed update must be an error")
            .to_string();

        assert_eq!(
            error,
            "yt-dlp update failed (exit status: 100) ERROR: Unable to obtain version info"
        );
    }

    #[test]
    fn update_outcome_returns_last_line_of_successful_update() {
        let run = finished_run(
            0,
            "Updating to stable@2026.08.19 from yt-dlp/yt-dlp ...\n\
             Updated yt-dlp to stable@2026.08.19 from yt-dlp/yt-dlp\n",
            "",
        );

        assert_eq!(
            update_outcome(&run).expect("a successful update must succeed"),
            "Updated yt-dlp to stable@2026.08.19 from yt-dlp/yt-dlp"
        );
    }

    #[test]
    fn parse_list_entry_reads_unresolved_youtube_entry() {
        let line = r#"{"_type": "url", "ie_key": "Youtube", "id": "jfjyx1GvrJk",
            "url": "https://www.youtube.com/watch?v=jfjyx1GvrJk",
            "title": "Forget Thermal Paste!", "timestamp": null, "duration": null}"#;

        let entry = parse_list_entry(line).expect("the entry must parse");

        let ListEntry::Unresolved { url, title } = entry else {
            panic!("a url entry must be unresolved: {entry:?}");
        };
        assert_eq!(url.as_str(), "https://www.youtube.com/watch?v=jfjyx1GvrJk");
        assert_eq!(title.as_deref(), Some("Forget Thermal Paste!"));
    }

    #[test]
    fn parse_list_entry_rejects_unresolved_entry_without_web_url() {
        let line = r#"{"_type": "url", "url": "file:///etc/passwd", "title": "Local"}"#;

        assert!(parse_list_entry(line).is_err());
    }

    #[test]
    fn web_url_accepts_http_and_https() {
        for url in [
            "https://www.youtube.com/@greatscottlab",
            "HTTP://example.com/list",
        ] {
            assert_eq!(WebUrl::parse(url).expect(url).as_str(), url);
        }
    }

    #[test]
    fn web_url_rejects_other_schemes_and_options() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/video",
            "--exec=echo injected",
            "-https://example.com",
            "www.youtube.com/watch?v=abc",
        ] {
            assert!(WebUrl::parse(url).is_err(), "{url} must be rejected");
        }
    }

    #[test]
    fn parse_list_entry_reads_resolved_video() {
        let line = r#"{"_type": "video", "title": "Clip", "description": null,
            "duration": 705, "uploader": "GreatScott!", "extractor_key": "Youtube",
            "original_url": "https://www.youtube.com/watch?v=jfjyx1GvrJk",
            "timestamp": 1791730249, "filename": "Clip [jfjyx1GvrJk].webm"}"#;

        let entry = parse_list_entry(line).expect("the entry must parse");

        let ListEntry::Resolved(metadata) = entry else {
            panic!("a video entry must be resolved: {entry:?}");
        };
        assert_eq!(metadata.timestamp, 1_791_730_249);
    }

    #[test]
    fn parse_list_entry_rejects_incomplete_video() {
        let line = r#"{"_type": "video", "title": "Clip"}"#;

        assert!(parse_list_entry(line).is_err());
    }

    fn finished_run(exit_code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            // A wait status stores the exit code in its second byte.
            status: ExitStatus::from_raw(exit_code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn parse_stdout_json_reports_yt_dlp_error_when_stdout_is_empty() {
        let run = finished_run(
            1,
            "",
            "WARNING: [youtube] SsYKLXIU7no: Some web client https formats have been skipped\n\
             ERROR: [youtube] SsYKLXIU7no: The page needs to be reloaded.\n",
        );

        let error = parse_stdout_json::<serde_json::Value>(&run)
            .expect_err("empty stdout must fail")
            .to_string();

        assert_eq!(
            error,
            "yt-dlp wrote no JSON (exit status: 1) \
             ERROR: [youtube] SsYKLXIU7no: The page needs to be reloaded."
        );
    }

    #[test]
    fn parse_stdout_json_reports_parse_error_for_invalid_json() {
        let run = finished_run(0, "{\"title\":", "");

        let error = parse_stdout_json::<serde_json::Value>(&run)
            .expect_err("truncated JSON must fail")
            .to_string();

        assert!(
            error.starts_with("yt-dlp wrote invalid JSON: EOF while parsing"),
            "{error}"
        );
        assert!(error.ends_with(" (exit status: 0)"), "{error}");
    }

    #[test]
    fn parse_stdout_json_accepts_json_from_run_with_max_downloads_reached() {
        // yt-dlp exits with status 101 after it reaches `--max-downloads`.
        let run = finished_run(101, "{\"title\":\"Video\"}\n", "");

        let value = parse_stdout_json::<serde_json::Value>(&run).expect("valid JSON must parse");

        assert_eq!(value["title"], "Video");
    }

    fn entry(timestamp: Option<i64>, upload_date: Option<&str>) -> ProbeEntry {
        ProbeEntry {
            kind: None,
            timestamp,
            upload_date: upload_date.map(str::to_string),
            uploader: None,
            extractor_key: None,
            ie_key: None,
            playlist_count: None,
            webpage_url: None,
            url: None,
            title: None,
        }
    }

    #[test]
    fn stream_failure_message_reports_outcome_and_last_error_lines() {
        let mut error_lines = RecentErrorLines::default();
        error_lines.record("WARNING: [youtube] v0: Some formats were skipped".to_string());
        for id in 1..=6 {
            error_lines.record(format!("ERROR: [youtube] v{id}: Video unavailable"));
        }

        assert_eq!(
            error_lines.stream_failure_message(1, &"exit status: 1"),
            "yt-dlp stream failed after 1 items (exit status: 1) \
             ERROR: [youtube] v2: Video unavailable ERROR: [youtube] v3: Video unavailable \
             ERROR: [youtube] v4: Video unavailable ERROR: [youtube] v5: Video unavailable \
             ERROR: [youtube] v6: Video unavailable"
        );
    }

    #[test]
    fn stream_should_fail_when_exit_success_but_no_items() {
        assert!(stream_should_fail(true, 0));
    }

    #[test]
    fn stream_should_fail_when_exit_failure_even_with_items() {
        assert!(stream_should_fail(false, 3));
    }

    #[test]
    fn stream_should_succeed_when_exit_success_and_items_present() {
        assert!(!stream_should_fail(true, 2));
    }

    #[test]
    fn detect_list_order_uses_timestamps() {
        let entries = vec![entry(Some(100), None), entry(Some(200), None)];
        assert_eq!(
            detect_list_order(&entries),
            Some(SourceListOrder::OldestFirst)
        );
    }

    #[test]
    fn detect_list_order_uses_upload_date_fallback() {
        let entries = vec![entry(None, Some("20240101")), entry(None, Some("20240102"))];
        assert_eq!(
            detect_list_order(&entries),
            Some(SourceListOrder::OldestFirst)
        );
    }

    #[test]
    fn detect_list_order_returns_none_when_undetermined() {
        let entries = vec![entry(None, None), entry(None, None)];
        assert_eq!(detect_list_order(&entries), None);
    }

    #[test]
    fn extract_list_tabs_filters_non_tab_urls() {
        let entries = vec![
            ProbeEntry {
                kind: Some("url".to_string()),
                timestamp: None,
                upload_date: None,
                uploader: None,
                extractor_key: None,
                ie_key: None,
                playlist_count: None,
                webpage_url: Some("https://example.com/other".to_string()),
                url: None,
                title: Some("Other".to_string()),
            },
            ProbeEntry {
                kind: Some("url".to_string()),
                timestamp: None,
                upload_date: None,
                uploader: None,
                extractor_key: None,
                ie_key: None,
                playlist_count: None,
                webpage_url: Some("https://example.com/videos".to_string()),
                url: None,
                title: Some("Videos".to_string()),
            },
        ];
        assert_eq!(
            extract_list_tabs(&entries),
            vec![SourceListTabOption {
                url: "https://example.com/videos".to_string(),
                label: "Videos".to_string(),
            }]
        );
    }

    #[test]
    fn extract_list_tabs_accepts_flat_youtube_playlist_links() {
        let json = r#"{"_type":"playlist","entries":[
            {"_type":"url","ie_key":"YoutubeTab","url":"https://www.youtube.com/playlist?list=PL1","title":"Builds"},
            {"_type":"url","ie_key":"Youtube","url":"https://www.youtube.com/watch?v=abc","title":"Video"}
        ]}"#;
        let probe: ProbeOutput = serde_json::from_str(json).expect("probe json");

        assert_eq!(
            extract_list_tabs(&flatten_probe_entries(probe.entries)),
            vec![SourceListTabOption {
                url: "https://www.youtube.com/playlist?list=PL1".to_string(),
                label: "Builds".to_string(),
            }]
        );
    }

    #[test]
    fn probe_output_skips_null_entries() {
        let json = r#"{"_type":"playlist","entries":[null,{"_type":"url","webpage_url":"https://example.com/videos","title":"Videos"}]}"#;
        let probe: ProbeOutput = serde_json::from_str(json).expect("probe json");
        let entries = flatten_probe_entries(probe.entries);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].webpage_url.as_deref(),
            Some("https://example.com/videos")
        );
    }
}
