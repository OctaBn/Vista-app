//! Downloads for offline watching. One video at a time, in the app's own
//! folder. On Android the video and audio streams are saved as two files,
//! since the player plays them together anyway (no merging needed); the
//! desktop test build saves the 360p file that has both.
//!
//! On Android a notification (DownloadService.kt) keeps the app running while
//! anything is downloading, so it goes on with the screen off or the app
//! closed. A download that stops halfway anyway (no network, Android ended
//! the app) carries on from where it stopped the next time.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Notify};

use crate::{db, player, AppState};

/// Bytes per request; YouTube slows down single requests for a whole file.
const CHUNK: u64 = 10 * 1024 * 1024;
const MAX_ATTEMPTS: u32 = 6;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    id: String,
    done: u64,
    total: u64,
}

/// What the notification shows; no `title` once the queue is done.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(desktop, allow(dead_code))]
struct Report {
    title: Option<String>,
    percent: i32,
    waiting: usize,
    /// Finished and failed since the queue last ran empty.
    finished: u32,
    failed: u32,
}

pub struct Downloads {
    dir: PathBuf,
    queue: Mutex<VecDeque<String>>,
    wake: Notify,
    /// The video being downloaded right now.
    current: Mutex<Option<String>>,
    /// Set to the current video's id to stop it.
    cancel: Mutex<Option<String>>,
    /// For the notification (see [`notify`]).
    report: watch::Sender<Report>,
}

impl Downloads {
    /// `pending` are unfinished downloads from earlier runs.
    pub fn new(dir: PathBuf, pending: Vec<String>) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            queue: Mutex::new(pending.into()),
            wake: Notify::new(),
            current: Mutex::new(None),
            cancel: Mutex::new(None),
            report: watch::Sender::new(Report::default()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn enqueue(&self, id: &str) {
        let mut queue = self.queue.lock().unwrap();
        let current = self.current.lock().unwrap();
        let cancelling = self.cancel.lock().unwrap().as_deref() == Some(id);
        if !queue.iter().any(|q| q == id) && (current.as_deref() != Some(id) || cancelling) {
            queue.push_back(id.to_string());
        }
        drop(current);
        drop(queue);
        self.wake.notify_one();
    }

    /// Stops a download (if it's running), forgets it and deletes its files.
    pub fn remove(&self, id: &str) {
        self.queue.lock().unwrap().retain(|q| q != id);
        if self.current.lock().unwrap().as_deref() == Some(id) {
            *self.cancel.lock().unwrap() = Some(id.to_string());
        }
        self.delete_files(id);
    }

    fn delete_files(&self, id: &str) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for e in entries.filter_map(Result::ok) {
            if e.file_name().to_string_lossy().starts_with(&format!("{id}.")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    pub fn current(&self) -> Option<String> {
        self.current.lock().unwrap().clone()
    }

    fn report(&self, new: Report) {
        self.report.send_if_modified(|r| {
            let changed = *r != new;
            *r = new;
            changed
        });
    }

    /// Updates the notification's percentage (and what's waiting).
    fn progress(&self, done: u64, total: u64) {
        let percent = (done * 100).checked_div(total).map_or(-1, |p| p.min(100) as i32);
        let waiting = self.queue.lock().unwrap().len();
        self.report.send_if_modified(|r| {
            let changed = r.percent != percent || r.waiting != waiting;
            r.percent = percent;
            r.waiting = waiting;
            changed
        });
    }

    fn cancelled(&self, id: &str) -> bool {
        self.cancel.lock().unwrap().as_deref() == Some(id)
    }

    /// The saved files of a finished download, if they're all still there.
    pub fn files(&self, d: &db::Download) -> Option<Vec<PathBuf>> {
        if !d.done || d.files.is_empty() {
            return None;
        }
        let paths: Vec<PathBuf> = d.files.iter().map(|f| self.dir.join(f)).collect();
        paths.iter().all(|p| p.exists()).then_some(paths)
    }

    pub fn thumbnail(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jpg"))
    }

    /// Works through the queue for as long as the app runs.
    pub async fn run(app: AppHandle) {
        let (mut finished, mut failed) = (0, 0);
        loop {
            let state = app.state::<AppState>();
            // Made current while the queue is locked, so a Cancel can't miss it.
            let (next, waiting) = {
                let mut queue = state.downloads.queue.lock().unwrap();
                let next = queue.pop_front();
                (*state.downloads.current.lock().unwrap()).clone_from(&next);
                (next, queue.len())
            };
            let Some(id) = next else {
                // Done for now: the notification says how it went.
                state.downloads.report(Report { finished, failed, ..Default::default() });
                (finished, failed) = (0, 0);
                state.downloads.wake.notified().await;
                continue;
            };
            let title = db::download(&state.db.lock().unwrap(), &id).ok().flatten().map(|d| d.video.title);
            let title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| "Downloading".into());
            state.downloads.report(Report { title: Some(title), percent: -1, waiting, finished, failed });
            let _ = app.emit("downloads-changed", ());
            let result = download(&app, &id).await;
            *state.downloads.current.lock().unwrap() = None;
            let cancelled = state.downloads.cancel.lock().unwrap().take().is_some_and(|c| c == id);
            if cancelled {
                state.downloads.delete_files(&id);
            } else if let Err(e) = result {
                failed += 1;
                let _ = db::download_failed(&state.db.lock().unwrap(), &id, &e);
            } else {
                finished += 1;
            }
            let _ = app.emit("downloads-changed", ());
        }
    }
}

/// Stops and forgets every unfinished download: the notification's Cancel.
#[cfg_attr(desktop, allow(dead_code))]
fn cancel_all(app: &AppHandle) {
    let state = app.state::<AppState>();
    let mut ids: Vec<String> = state.downloads.queue.lock().unwrap().drain(..).collect();
    ids.extend(state.downloads.current());
    for id in ids {
        state.downloads.remove(&id);
        let _ = db::download_remove(&state.db.lock().unwrap(), &id);
    }
    let _ = app.emit("downloads-changed", ());
}

/// Keeps Android's download notification up to date, one update at a time
/// (only the latest counts), and acts on its Cancel button.
#[cfg(target_os = "android")]
pub async fn notify(app: AppHandle) {
    use tauri_plugin_vista_android::{DownloadStatus, VistaAndroidExt};
    let mut changes = app.state::<AppState>().downloads.report.subscribe();
    // What `run` said before this started counts too.
    changes.mark_changed();
    loop {
        if changes.borrow().title.is_some() {
            // While downloading, check in every second even without news,
            // so a tap on Cancel is noticed soon.
            if let Ok(Err(_)) = tokio::time::timeout(Duration::from_secs(1), changes.changed()).await {
                break;
            }
        } else if changes.changed().await.is_err() {
            break;
        }
        let r = changes.borrow_and_update().clone();
        let status = DownloadStatus { title: r.title, percent: r.percent, waiting: r.waiting, finished: r.finished, failed: r.failed };
        let handle = app.clone();
        let cancel = tauri::async_runtime::spawn_blocking(move || handle.vista_android().download_status(&status)).await;
        match cancel {
            Ok(Ok(true)) => cancel_all(&app),
            Ok(Err(e)) => eprintln!("download notification: {e}"),
            _ => {}
        }
    }
}

async fn download(app: &AppHandle, id: &str) -> Result<(), String> {
    let state = app.state::<AppState>();
    let Some(item) = db::download(&state.db.lock().unwrap(), id).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    // Up to two tries: stream URLs can expire during a long download.
    let mut last = String::new();
    for fresh in [false, true] {
        if fresh {
            state.streams.invalidate(id);
        }
        match download_streams(app, &item).await {
            Ok(()) => return Ok(()),
            Err(e) if state.downloads.cancelled(id) => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

async fn download_streams(app: &AppHandle, item: &db::Download) -> Result<(), String> {
    let state = app.state::<AppState>();
    let id = &item.video.id;
    let resolved = state.streams.get(&state.ytdlp, id).await?;
    if resolved.live {
        return Err("Live streams can't be downloaded.".into());
    }
    let choice = player::choose(&resolved, item.quality);
    let parts = match (choice.video, choice.audio, choice.muxed) {
        (Some(v), Some(a), _) if cfg!(not(desktop)) => vec![(v, "video"), (a, "audio")],
        (_, _, Some(m)) => vec![(m, "both")],
        _ => return Err("No stream of this video can be downloaded.".into()),
    };
    let total: u64 = parts.iter().try_fold(0u64, |acc, (f, _)| f.size.map(|s| acc + s)).unwrap_or(0);
    let mut done_before = 0;
    let mut files = Vec::new();
    for (format, kind) in parts {
        let name = format!("{id}.{kind}.{}", format.ext);
        let path = state.downloads.dir.join(&name);
        if !path.exists() {
            let part = path.with_extension(format!("{}.part", format.ext));
            let mut last_emit = Instant::now() - Duration::from_secs(1);
            fetch_to_file(&state, id, &format.url, &resolved.headers, &part, |n| {
                if last_emit.elapsed() >= Duration::from_millis(500) {
                    last_emit = Instant::now();
                    let _ = app.emit("download-progress", Progress { id: id.clone(), done: done_before + n, total });
                    state.downloads.progress(done_before + n, total);
                }
            })
            .await?;
            tokio::fs::rename(&part, &path).await.map_err(|e| e.to_string())?;
        }
        done_before += tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
        files.push(name);
    }
    // The thumbnail too, so the Downloads list looks right offline.
    if let Ok(resp) = state.http.get(&item.video.thumbnail).send().await.and_then(|r| r.error_for_status()) {
        if let Ok(bytes) = resp.bytes().await {
            let _ = tokio::fs::write(state.downloads.thumbnail(id), &bytes).await;
        }
    }
    let conn = state.db.lock().unwrap();
    db::download_done(&conn, id, &files, done_before).map_err(|e| e.to_string())
}

fn range_complete(pos: u64, content_range: &str) -> bool {
    pos > 0 && content_range.strip_prefix("bytes */").and_then(|s| s.parse().ok()) == Some(pos)
}

/// Appends `url` to `path` in [`CHUNK`]-sized requests, starting from what's
/// already in the file.
async fn fetch_to_file(
    state: &AppState,
    id: &str,
    url: &str,
    headers: &[(String, String)],
    path: &Path,
    mut progress: impl FnMut(u64),
) -> Result<(), String> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(|e| e.to_string())?;
    let mut pos = file.metadata().await.map_err(|e| e.to_string())?.len();
    // yt-dlp's size can be an estimate. Only the server knows the actual end.
    let mut total: Option<u64> = None;
    let mut attempt = 0;
    while total.is_none_or(|t| pos < t) {
        if state.downloads.cancelled(id) {
            return Err("cancelled".into());
        }
        let end = total.map_or(pos + CHUNK - 1, |t| (pos + CHUNK).min(t) - 1);
        let mut req = state.http.get(url).timeout(Duration::from_secs(120));
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.header(reqwest::header::RANGE, format!("bytes={pos}-{end}")).send().await;
        let resp = match resp {
            Ok(r) if r.status() == 416 => {
                let range = r.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).unwrap_or("");
                if range_complete(pos, range) {
                    break;
                }
                return Err("YouTube refused the requested download range.".into());
            }
            Ok(r) if r.status() == reqwest::StatusCode::OK && pos > 0 => {
                // Server ignored Range and sent byte 0; never append onto a partial file.
                attempt += 1;
                if attempt >= MAX_ATTEMPTS {
                    return Err("YouTube refused to resume this download.".into());
                }
                tokio::time::sleep(Duration::from_millis(800 * u64::from(attempt))).await;
                continue;
            }
            Ok(r) if r.status().is_success() => r,
            // Fresh URLs answer 403 for a moment; the network may drop too.
            other => {
                attempt += 1;
                if attempt >= MAX_ATTEMPTS {
                    return Err(match other {
                        Ok(r) => format!("YouTube returned {}", r.status()),
                        Err(e) => format!("Download stopped: {e}"),
                    });
                }
                tokio::time::sleep(Duration::from_millis(800 * u64::from(attempt))).await;
                continue;
            }
        };
        let whole_file = resp.status() == reqwest::StatusCode::OK;
        if total.is_none() {
            total = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|v| v.parse().ok());
        }
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                attempt += 1;
                if attempt >= MAX_ATTEMPTS {
                    return Err(format!("Download stopped: {e}"));
                }
                tokio::time::sleep(Duration::from_millis(800 * u64::from(attempt))).await;
                continue;
            }
        };
        if bytes.is_empty() || total.is_some_and(|t| pos + bytes.len() as u64 > t) {
            return Err("YouTube returned an unexpected download length.".into());
        }
        file.write_all(&bytes).await.map_err(|e| e.to_string())?;
        pos += bytes.len() as u64;
        attempt = 0;
        progress(pos);
        // Without a known size, a short answer means the end.
        if whole_file || (total.is_none() && (bytes.len() as u64) < CHUNK) {
            break;
        }
    }
    file.flush().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_end_can_finish_a_resumed_download_on_416() {
        assert!(range_complete(100, "bytes */100"));
        assert!(!range_complete(50, "bytes */100"));
        assert!(!range_complete(150, "bytes */100"));
        assert!(!range_complete(0, "bytes */0"));
        assert!(!range_complete(100, ""));
    }
}
