//! Downloads for offline watching. One video at a time, in the app's own
//! folder. On Android the video and audio streams are saved as two files,
//! since the player plays them together anyway (no merging needed); the
//! desktop test build saves the 360p file that has both.
//!
//! On Android a notification (DownloadService.kt) keeps the app running while
//! anything is downloading, so it goes on with the screen off or in the
//! background. One the network or YouTube stops waits for them and carries on
//! by itself; one still unfinished when the app closes carries on when it's
//! opened again, from where it stopped.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Notify};

use crate::ytdlp::{official, Format};
use crate::{db, player, AppState};

/// Bytes per request; YouTube slows down single requests for a whole file.
const CHUNK: u64 = 10 * 1024 * 1024;
const MAX_ATTEMPTS: u32 = 6;
/// How long to wait before each new try at a video the network failed. They
/// start over whenever a try gets further than the one before.
const RETRIES: [Duration; 5] =
    [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(30), Duration::from_secs(60)];
/// How long to leave YouTube alone when it asks to slow down (a bot check, or
/// too many requests). Doubles each time until a video works again.
const REFUSED_WAIT: Duration = Duration::from_secs(30);
const REFUSED_WAIT_MAX: Duration = Duration::from_secs(30 * 60);
/// How often to look whether the connection is back.
const CHECK: Duration = Duration::from_secs(5);
/// Android can be wrong about there being no connection (it can't check every
/// network), so a video is tried this often anyway.
const OFFLINE_TRY: Duration = Duration::from_secs(60);
/// How long the notification keeps the app running while nothing can download.
const PATIENCE: Duration = Duration::from_secs(30 * 60);
/// How long downloads hold still for a video that is loading, at most.
const MAKE_WAY: Duration = Duration::from_secs(40);
const MAKE_WAY_CHECK: Duration = Duration::from_millis(100);
/// How long one [`CHUNK`] may take.
const READ_TIME: Duration = Duration::from_secs(120);
/// Why an automatic download stopped: Wi-Fi turned into mobile data.
const METERED: &str = "waiting for Wi-Fi";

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
    /// Nothing can download right now.
    paused: bool,
    /// Finished and failed since the queue last ran empty.
    finished: u32,
    failed: u32,
}

/// What the waiting videos are waiting for, when it isn't their turn.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Waiting {
    Connection,
    Wifi,
    /// Until YouTube answers again.
    Youtube,
}

/// Whether the network (or a server having a bad moment) caused `error`, so
/// the same video may work later.
fn is_network(error: &str) -> bool {
    const HTTP: &[&str] = &[
        "error sending request", "download stopped", "connection closed", "remote end closed", "incompleteread",
        "unexpected_eof", "http error 5", "youtube returned 5", "youtube returned 403",
    ];
    let error = error.to_lowercase();
    official::NETWORK.iter().chain(HTTP).any(|w| error.contains(w))
}

/// Whether YouTube refuses for now, whichever video is asked for. Going on
/// with the next ones would only fail them all, and annoy it more.
pub fn is_refusal(error: &str) -> bool {
    let error = error.to_lowercase();
    ["requires verification", "not a bot", "rate-limited", "captcha challenge", "too many requests", "http error 429", "youtube returned 429"].iter().any(|w| error.contains(w))
}

/// How long to leave YouTube alone after its `count`th refusal in a row.
fn refused_wait(count: u32) -> Duration {
    REFUSED_WAIT.saturating_mul(1 << count.saturating_sub(1).min(16)).min(REFUSED_WAIT_MAX)
}

/// Lets downloads that failed for a reason that may have passed by now wait
/// for another try, when the app starts.
pub fn retry_unlucky(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    for d in db::downloads(conn)? {
        if !d.done && d.error.is_some_and(|e| is_network(&e) || is_refusal(&e)) {
            db::download_retry(conn, &d.video.id)?;
        }
    }
    Ok(())
}

/// A video waiting, or being downloaded.
#[derive(Debug, Clone)]
struct Job {
    id: String,
    /// Added by "Download Watch later", which keeps to Wi-Fi.
    auto: bool,
    /// Bytes saved so far, as far as this run knows.
    done: u64,
    /// Tries that failed since it last got further, and how far that was.
    tries: usize,
    reached: u64,
}

impl Job {
    fn new(id: String, auto: bool) -> Self {
        Self { id, auto, done: 0, tries: 0, reached: 0 }
    }

    /// How long to wait before trying again after `error`, or `None` when the
    /// video has failed. Without a connection it isn't the video's fault:
    /// those tries don't count, and `run` waits for the connection. An answer
    /// from YouTube means there is one, whatever Android says.
    fn again(&mut self, error: &str, online: bool) -> Option<Duration> {
        if self.done > self.reached {
            self.tries = 0;
        }
        self.reached = self.done;
        let network = is_network(error);
        let answered = ["youtube returned", "http error"].iter().any(|w| error.to_lowercase().contains(w));
        if network && !online && !answered {
            return Some(Duration::ZERO);
        }
        if !network && online {
            return None;
        }
        self.tries += 1;
        RETRIES.get(self.tries - 1).copied()
    }
}

/// `queue` is locked before `current`, and that before `cancel`.
pub struct Downloads {
    dir: PathBuf,
    queue: Mutex<VecDeque<Job>>,
    wake: Notify,
    /// The video being downloaded right now.
    current: Mutex<Option<Job>>,
    /// Set to the current video's id to stop it.
    cancel: Mutex<Option<String>>,
    waiting: Mutex<Option<Waiting>>,
    /// Since when the video being watched is loading (the page says).
    loading: Mutex<Option<Instant>>,
    /// For the notification (see [`notify`]).
    report: watch::Sender<Report>,
}

impl Downloads {
    /// `pending` are unfinished downloads from earlier runs, and whether they
    /// were automatic.
    pub fn new(dir: PathBuf, pending: Vec<(String, bool)>) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            queue: Mutex::new(pending.into_iter().map(|(id, auto)| Job::new(id, auto)).collect()),
            wake: Notify::new(),
            current: Mutex::new(None),
            cancel: Mutex::new(None),
            waiting: Mutex::new(None),
            loading: Mutex::new(None),
            report: watch::Sender::new(Report::default()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Queues a video, unless it is already. Asked for by hand, one that was
    /// queued automatically needn't wait for Wi-Fi.
    pub fn enqueue(&self, id: &str, auto: bool) {
        let mut queue = self.queue.lock().unwrap();
        let mut current = self.current.lock().unwrap();
        let cancelling = self.cancel.lock().unwrap().as_deref() == Some(id);
        let running = current.as_mut().filter(|j| j.id == id && !cancelling);
        if let Some(job) = queue.iter_mut().find(|j| j.id == id).or(running) {
            job.auto &= auto;
        } else {
            queue.push_back(Job::new(id.to_string(), auto));
        }
        drop(current);
        drop(queue);
        self.wake.notify_one();
    }

    /// Stops a download (if it's running), forgets it and deletes its files.
    pub fn remove(&self, id: &str) {
        let mut queue = self.queue.lock().unwrap();
        queue.retain(|j| j.id != id);
        if self.current.lock().unwrap().as_ref().is_some_and(|j| j.id == id) {
            *self.cancel.lock().unwrap() = Some(id.to_string());
        }
        drop(queue);
        self.wake.notify_one();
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
        self.current.lock().unwrap().as_ref().map(|j| j.id.clone())
    }

    /// What the waiting videos are waiting for, besides their turn.
    pub fn waiting(&self) -> Option<Waiting> {
        *self.waiting.lock().unwrap()
    }

    /// Whether the video being watched is loading. Downloads hold still then,
    /// so it gets the whole connection.
    pub fn video_loading(&self, loading: bool) {
        *self.loading.lock().unwrap() = loading.then(Instant::now);
    }

    fn makes_way(&self) -> bool {
        self.loading.lock().unwrap().is_some_and(|since| since.elapsed() < MAKE_WAY)
    }

    /// Tells the page what the waiting videos are waiting for, when it changes.
    fn hold(&self, app: &AppHandle, waiting: Option<Waiting>) {
        let before = std::mem::replace(&mut *self.waiting.lock().unwrap(), waiting);
        if before != waiting {
            let _ = app.emit("downloads-changed", ());
        }
    }

    /// Takes the first video that may download on this connection, and makes
    /// it current while the queue is locked, so a Cancel can't miss it.
    fn take_next(&self, unmetered: bool) -> Option<Job> {
        let mut queue = self.queue.lock().unwrap();
        let i = queue.iter().position(|j| !j.auto || unmetered)?;
        let job = queue.remove(i);
        self.current.lock().unwrap().clone_from(&job);
        job
    }

    /// Puts the current download back in line, first or `last`. False when it
    /// was cancelled meanwhile.
    fn requeue(&self, job: Job, last: bool) -> bool {
        let mut queue = self.queue.lock().unwrap();
        let mut current = self.current.lock().unwrap();
        if self.cancelled(&job.id) {
            return false;
        }
        // Asked for by hand while it ran.
        let auto = current.take().map_or(job.auto, |j| j.auto);
        let job = Job { auto, ..job };
        if last {
            queue.push_back(job);
        } else {
            queue.push_front(job);
        }
        true
    }

    /// Waits before the next try at `id`, or until it's no longer the next.
    async fn back_off(&self, id: &str, wait: Duration) {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let next = self.queue.lock().unwrap().front().is_some_and(|j| j.id == id);
            if left.is_zero() || !next {
                return;
            }
            let _ = tokio::time::timeout(left, self.wake.notified()).await;
        }
    }

    /// Whether the current download has to stop here: an automatic one, now
    /// that Wi-Fi is gone.
    async fn off_wifi(&self, app: &AppHandle) -> bool {
        if !self.current.lock().unwrap().as_ref().is_some_and(|j| j.auto) {
            return false;
        }
        !network(app).await.unmetered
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
        let state = app.state::<AppState>();
        let this = &state.downloads;
        let (mut finished, mut failed) = (0, 0);
        // When a video was last tried though Android says there's no connection,
        // and whether that worked: then Android is wrong about this one.
        let mut tried: Option<Instant> = None;
        let mut works = false;
        // YouTube's refusals in a row, and until when to leave it alone.
        let mut refused = 0;
        let mut quiet_until: Option<Instant> = None;
        // Since when nothing could download.
        let mut stuck: Option<Instant> = None;
        loop {
            let left = this.queue.lock().unwrap().len();
            if left == 0 {
                // Done for now: the notification says how it went.
                this.hold(&app, None);
                this.report(Report { finished, failed, ..Default::default() });
                (finished, failed) = (0, 0);
                (stuck, tried) = (None, None);
                // An old wake-up mustn't replace what was just reported.
                while this.queue.lock().unwrap().is_empty() {
                    this.wake.notified().await;
                }
                continue;
            }
            while this.makes_way() {
                tokio::time::sleep(MAKE_WAY_CHECK).await;
            }
            let net = network(&app).await;
            let may_try = if net.online || works {
                tried = None;
                true
            } else {
                let due = tried.get_or_insert_with(Instant::now).elapsed() >= OFFLINE_TRY;
                if due {
                    tried = Some(Instant::now());
                }
                due
            };
            let youtube = quiet_until.is_none_or(|t| Instant::now() >= t);
            let next = if may_try && youtube { this.take_next(net.unmetered) } else { None };
            let Some(mut job) = next else {
                // Not `may_try`: the odd try without a connection doesn't make one.
                let (why, title) = match (net.online || works, youtube) {
                    (false, _) => (Waiting::Connection, Some("Waiting for a connection")),
                    (true, false) => (Waiting::Youtube, Some("Waiting for YouTube")),
                    // It can take days, so it doesn't keep the app running.
                    (true, true) => (Waiting::Wifi, None),
                };
                this.hold(&app, Some(why));
                let title = title.filter(|_| stuck.get_or_insert_with(Instant::now).elapsed() < PATIENCE);
                if let Some(title) = title {
                    this.report(Report { title: Some(title.into()), percent: -1, waiting: left, paused: true, finished, failed });
                } else if this.report.borrow().title.is_some() {
                    // Done for now: the notification says how it went.
                    this.report(Report { finished, failed, ..Default::default() });
                    (finished, failed) = (0, 0);
                }
                let _ = tokio::time::timeout(CHECK, this.wake.notified()).await;
                continue;
            };
            *this.waiting.lock().unwrap() = None;
            let id = job.id.clone();
            let title = db::download(&state.db.lock().unwrap(), &id).ok().flatten().map(|d| d.video.title);
            let title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| "Downloading".into());
            this.report(Report { title: Some(title), percent: -1, waiting: left - 1, paused: false, finished, failed });
            let _ = app.emit("downloads-changed", ());
            let result = download(&app, &id).await;
            job.done = this.current.lock().unwrap().as_ref().map_or(0, |j| j.done);
            if job.done > job.reached {
                stuck = None;
            }
            let mut error = None;
            match result {
                Ok(()) => {
                    works = !net.online;
                    (stuck, refused, quiet_until) = (None, 0, None);
                }
                Err(_) if this.cancelled(&id) => {}
                Err(e) if e == METERED => {
                    // What worked was the Wi-Fi that's gone.
                    works = false;
                    if this.requeue(job, false) {
                        continue;
                    }
                }
                Err(e) if is_refusal(&e) => {
                    refused += 1;
                    quiet_until = Some(Instant::now() + refused_wait(refused));
                    job.tries += 1;
                    if job.tries > RETRIES.len() {
                        error = Some(e);
                    } else {
                        eprintln!("download of {id} refused: {e}");
                        // Some videos work when others don't, so those go first.
                        if this.requeue(job, true) {
                            continue;
                        }
                    }
                }
                Err(e) => {
                    works = false;
                    let online = network(&app).await.online;
                    match job.again(&e, online) {
                        Some(wait) => {
                            eprintln!("download of {id} interrupted: {e}");
                            if this.requeue(job, false) {
                                let _ = app.emit("downloads-changed", ());
                                this.back_off(&id, wait).await;
                                continue;
                            }
                        }
                        None => error = Some(e),
                    }
                }
            }
            *this.current.lock().unwrap() = None;
            let cancelled = this.cancel.lock().unwrap().take().is_some_and(|c| c == id);
            if cancelled {
                this.delete_files(&id);
            } else if let Some(e) = error {
                failed += 1;
                let _ = db::download_failed(&state.db.lock().unwrap(), &id, &e);
            } else {
                finished += 1;
            }
            let _ = app.emit("downloads-changed", ());
        }
    }
}

/// The connection, as Android sees it.
struct Network {
    online: bool,
    unmetered: bool,
}

async fn network(app: &AppHandle) -> Network {
    #[cfg(target_os = "android")]
    {
        use tauri_plugin_vista_android::VistaAndroidExt;
        let handle = app.clone();
        match tauri::async_runtime::spawn_blocking(move || handle.vista_android().network()).await {
            Ok(Ok(n)) => Network { online: n.online, unmetered: n.unmetered },
            // Not known: try, but don't spend mobile data on automatic downloads.
            _ => Network { online: true, unmetered: false },
        }
    }
    #[cfg(desktop)]
    {
        let _ = app;
        Network { online: true, unmetered: true }
    }
}

/// Stops and forgets every unfinished download: the notification's Cancel.
#[cfg_attr(desktop, allow(dead_code))]
fn cancel_all(app: &AppHandle) {
    let state = app.state::<AppState>();
    let ids: Vec<String> = {
        let mut queue = state.downloads.queue.lock().unwrap();
        // Together, so the current one can't slip back into the queue unseen.
        queue.drain(..).map(|j| j.id).chain(state.downloads.current()).collect()
    };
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
        let status = DownloadStatus { title: r.title, percent: r.percent, waiting: r.waiting, paused: r.paused, finished: r.finished, failed: r.failed };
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
            Err(e) if state.downloads.cancelled(id) || e == METERED => return Err(e),
            // Another lookup wouldn't help.
            Err(e) if is_refusal(&e) || !network(app).await.online => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

async fn download_streams(app: &AppHandle, item: &db::Download) -> Result<(), String> {
    let state = app.state::<AppState>();
    let id = &item.video.id;
    let resolved = state.streams.get(&state.http, &state.ytdlp, id).await?;
    if resolved.live {
        return Err("Live streams can't be downloaded.".into());
    }
    let choice = player::choose(&resolved, item.quality);
    let parts = match (choice.video, choice.audio, choice.muxed) {
        (Some(v), Some(a), _) if cfg!(not(desktop)) => vec![(v, "video"), (a, "audio")],
        (_, _, Some(m)) => vec![(m, "both")],
        _ if choice.hls.is_some() => return Err("This live stream just ended. Try again once YouTube has processed it.".into()),
        _ => return Err("No stream of this video can be downloaded.".into()),
    };
    let total: u64 = parts.iter().try_fold(0u64, |acc, (f, _)| f.size.map(|s| acc + s)).unwrap_or(0);
    let mut done_before = 0;
    let mut files = Vec::new();
    for (format, kind) in parts {
        let name = format!("{id}.{kind}.{}", format.ext);
        let path = state.downloads.dir.join(&name);
        if !path.exists() {
            // Named after the format too: a later try may choose another one,
            // whose bytes can't go on after these.
            let part = part_file(&state.downloads.dir, id, kind, format);
            drop_other_parts(&state.downloads.dir, &format!("{id}.{kind}."), &part);
            let mut last_emit = Instant::now() - Duration::from_secs(1);
            fetch_to_file(app, id, &format.url, &resolved.headers, &part, |n| {
                if let Some(job) = state.downloads.current.lock().unwrap().as_mut() {
                    job.done = done_before + n;
                }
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

/// Where a stream is saved until it's complete.
fn part_file(dir: &Path, id: &str, kind: &str, format: &Format) -> PathBuf {
    let name: String = format.id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    dir.join(format!("{id}.{kind}.{name}.{}.part", format.ext))
}

/// Deletes half-saved files starting with `prefix`, except `keep`.
fn drop_other_parts(dir: &Path, prefix: &str, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path != keep && name.starts_with(prefix) && name.ends_with(".part") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn range_complete(pos: u64, content_range: &str) -> bool {
    pos > 0 && content_range.strip_prefix("bytes */").and_then(|s| s.parse().ok()) == Some(pos)
}

/// The whole answer, held up while the video being watched is loading. That
/// time doesn't count towards [`READ_TIME`].
async fn read_body(downloads: &Downloads, id: &str, mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let mut left = READ_TIME;
    loop {
        let began = Instant::now();
        let read = tokio::time::timeout(left, resp.chunk()).await.map_err(|_| "timed out")?;
        let Some(bytes) = read.map_err(|e| e.to_string())? else { return Ok(body) };
        left = left.saturating_sub(began.elapsed());
        body.extend_from_slice(&bytes);
        while downloads.makes_way() && !downloads.cancelled(id) {
            tokio::time::sleep(MAKE_WAY_CHECK).await;
        }
    }
}

/// Appends `url` to `path` in [`CHUNK`]-sized requests, starting from what's
/// already in the file.
async fn fetch_to_file(
    app: &AppHandle,
    id: &str,
    url: &str,
    headers: &[(String, String)],
    path: &Path,
    mut progress: impl FnMut(u64),
) -> Result<(), String> {
    let state = app.state::<AppState>();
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
        if state.downloads.off_wifi(app).await {
            return Err(METERED.into());
        }
        let end = total.map_or(pos + CHUNK - 1, |t| (pos + CHUNK).min(t) - 1);
        let mut req = state.http.get(url);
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
                // What is saved doesn't belong to this file: start over next time.
                let _ = tokio::fs::remove_file(path).await;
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
        let bytes = match read_body(&state.downloads, id, resp).await {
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
            let _ = tokio::fs::remove_file(path).await;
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

    fn queue(jobs: &[(&str, bool)]) -> Downloads {
        let dir = std::env::temp_dir().join("vista-download-queue-test");
        Downloads::new(dir, jobs.iter().map(|(id, auto)| (id.to_string(), *auto)).collect())
    }

    fn ids(d: &Downloads) -> Vec<String> {
        d.queue.lock().unwrap().iter().map(|j| j.id.clone()).collect()
    }

    #[test]
    fn downloads_make_way_for_a_loading_video_but_not_forever() {
        let d = queue(&[]);
        assert!(!d.makes_way());
        d.video_loading(true);
        assert!(d.makes_way());
        d.video_loading(false);
        assert!(!d.makes_way());
        *d.loading.lock().unwrap() = Instant::now().checked_sub(MAKE_WAY);
        assert!(!d.makes_way());
    }

    #[test]
    fn a_running_download_stops_reading_while_a_video_loads() {
        use std::io::{Read, Write};
        const SIZE: usize = 20 << 20;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let _ = c.read(&mut [0; 4096]);
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\n\r\n");
            let _ = c.write_all(&vec![7; SIZE]);
        });
        let d = std::sync::Arc::new(queue(&[]));
        d.video_loading(true);
        let loaded = d.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            loaded.video_loading(false);
        });
        let began = Instant::now();
        let body = tauri::async_runtime::block_on(async {
            let resp = reqwest::Client::new().get(url).send().await.unwrap();
            read_body(&d, "a", resp).await.unwrap()
        });
        assert!(began.elapsed() >= Duration::from_millis(500));
        assert!(body.len() == SIZE && body.iter().all(|b| *b == 7));
    }

    #[test]
    fn network_errors_and_refusals_are_tried_again() {
        for e in [
            "Download stopped: error sending request for url",
            "YouTube returned 503 Service Unavailable",
            "ERROR: [youtube] abc: Unable to download API page: <urlopen error [Errno 7] No address associated with hostname>",
        ] {
            assert!(is_network(e) && !is_refusal(e), "{e}");
        }
        assert!(is_refusal("This content isn't available, try again later. The current session has been rate-limited by YouTube for up to an hour."));
        assert!(is_refusal("YouTube requires verification. Try again later."));
        assert!(is_refusal("ERROR: [youtube] abc: Sign in to confirm you\u{2019}re not a bot."));
        for e in ["This video is private.", "No stream of this video can be downloaded.", "This video is unavailable."] {
            assert!(!is_network(e) && !is_refusal(e), "{e}");
        }
        assert_eq!(refused_wait(1), REFUSED_WAIT);
        assert_eq!(refused_wait(2), REFUSED_WAIT * 2);
        assert_eq!(refused_wait(99), REFUSED_WAIT_MAX);
    }

    #[test]
    fn tries_only_count_with_a_connection_and_without_progress() {
        let lost = "Download stopped: timed out";
        let mut job = Job::new("a".into(), false);
        for _ in 0..20 {
            assert_eq!(job.again(lost, false), Some(Duration::ZERO));
        }
        for wait in RETRIES {
            assert_eq!(job.again(lost, true), Some(wait));
        }
        assert_eq!(job.again(lost, true), None);
        // It got further, so it starts over.
        job.done = 1;
        assert_eq!(job.again(lost, true), Some(RETRIES[0]));
        assert_eq!(job.again("This video is private.", true), None);
        // YouTube answered, so these count without a connection too.
        let mut job = Job::new("b".into(), false);
        for wait in RETRIES {
            assert_eq!(job.again("YouTube returned 403 Forbidden", false), Some(wait));
        }
        assert_eq!(job.again("YouTube returned 403 Forbidden", false), None);
    }

    #[test]
    fn automatic_ones_wait_for_wifi_unless_asked_for() {
        let d = queue(&[("auto", true), ("hand", false)]);
        assert_eq!(d.take_next(false).unwrap().id, "hand");
        *d.current.lock().unwrap() = None;
        assert!(d.take_next(false).is_none());
        d.enqueue("auto", false);
        assert_eq!(ids(&d), ["auto"]);
        let job = d.take_next(false).unwrap();
        assert!(!job.auto && ids(&d).is_empty());
        // Queueing the running one again changes nothing.
        d.enqueue("auto", true);
        assert!(ids(&d).is_empty());
    }

    #[test]
    fn asking_for_a_running_automatic_one_keeps_it_going() {
        let d = queue(&[("a", true), ("b", true)]);
        let job = d.take_next(true).unwrap();
        d.enqueue("a", false);
        assert!(d.requeue(job, true));
        assert_eq!(ids(&d), ["b", "a"]);
        assert_eq!(d.take_next(false).unwrap().id, "a");
    }

    #[test]
    fn a_cancelled_one_is_not_queued_again() {
        let d = queue(&[("a", false), ("b", false)]);
        let job = d.take_next(true).unwrap();
        d.remove("a");
        assert!(!d.requeue(job, false));
        assert_eq!(ids(&d), ["b"]);
    }

    #[test]
    fn only_the_same_format_carries_on() {
        let dir = std::env::temp_dir().join(format!("vista-parts-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let format = |id: &str| Format { id: id.into(), ext: "mp4".into(), ..Default::default() };
        let (old, new) = (part_file(&dir, "vid", "video", &format("136")), part_file(&dir, "vid", "video", &format("137")));
        let others = [dir.join("vid.audio.140.m4a.part"), dir.join("vid.video.mp4"), dir.join("other.video.136.mp4.part")];
        for p in others.iter().chain([&old, &new]) {
            std::fs::write(p, "x").unwrap();
        }
        drop_other_parts(&dir, "vid.video.", &new);
        assert!(!old.exists() && new.exists() && others.iter().all(|p| p.exists()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
