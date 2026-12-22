//! Resolved streams, and the `media://` protocol the desktop <video> element
//! reads from.
//!
//! - `yt/<videoId>` streams the video's 360p file (picture and sound in one),
//!   fetched in ranges from YouTube's CDN, or from disk when it's downloaded
//! - `thumb/<videoId>` returns a downloaded video's thumbnail
//! - `img/<url>` returns a channel avatar through an on-disk cache
//!
//! On Android the native player fetches streams itself.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tauri::http::{header, Request, Response, StatusCode};
use tauri::{AppHandle, Manager, UriSchemeResponder};
use tokio::sync::OnceCell;

use crate::ytdlp::{Resolved, YtDlp};
use crate::AppState;

/// YouTube throttles large single requests, so stream in modest ranges.
const YT_CHUNK: u64 = 2 * 1024 * 1024;
/// Stream URLs expire after about six hours; refresh well before that.
const STREAM_TTL: Duration = Duration::from_secs(3 * 60 * 60);
/// YouTube's CDN rejects a stream URL with 403 for a moment after it is
/// issued, so wait this long before first using one, and retry 403s.
pub const URL_WARMUP: Duration = Duration::from_millis(1500);
const MAX_ATTEMPTS: u32 = 6;

type Fail = (StatusCode, String);

const MAX_STREAMS: usize = 64;

/// Signed file URLs carry a query parameter, HLS manifests a path segment.
fn url_expiry(url: &str) -> Option<u64> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    query.split('&').find_map(|p| p.strip_prefix("expire=")?.parse().ok())
        .or_else(|| path.split_once("/expire/")?.1.split('/').next()?.parse().ok())
}

struct Cached {
    stream: Arc<Resolved>,
    expiry: Option<u64>,
    fetched_at: u64,
}

impl Cached {
    fn new(stream: Resolved) -> Self {
        Self::fetched_at(stream, now_secs())
    }

    /// A link already expired when yt-dlp handed it out means the phone's
    /// clock is off: go by the cache's own timer instead of refetching every
    /// time. One about to expire keeps its time, so `fresh` turns it down.
    fn fetched_at(stream: Resolved, now: u64) -> Self {
        let expiry = stream.formats.iter()
            .flat_map(|f| std::iter::once(f.url.as_str()).chain(f.manifest_url.as_deref()))
            .filter_map(url_expiry)
            .filter(|&t| t > now)
            .min();
        Self { stream: Arc::new(stream), expiry, fetched_at: now }
    }

    fn fresh(&self, now: u64) -> bool {
        let stream = &self.stream;
        let ttl = if stream.live { Duration::from_secs(90) } else { STREAM_TTL };
        stream.resolved_at.elapsed() < ttl
            && now.saturating_sub(self.fetched_at) < ttl.as_secs()
            && self.expiry.is_none_or(|t| t > now.saturating_add(60))
    }
}

struct Entry {
    used: Instant,
    cell: Arc<OnceCell<Cached>>,
}

impl Entry {
    fn reusable(&self, now: u64) -> bool {
        // An empty cell with no other owner is a failed or cancelled lookup.
        self.cell.get().map_or_else(|| Arc::strong_count(&self.cell) > 1, |c| c.fresh(now))
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The ways to look a video up, quickest first.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    /// YouTube's fast client. YouTube sometimes gives out links that it then
    /// refuses, however long the player waits.
    Fast,
    /// yt-dlp's own choice of clients: slower, but its links worked then.
    DefaultClients,
    /// The official yt-dlp, in a Python of its own. It takes a phone half a minute.
    Official,
}

/// Looks a video up until YouTube accepts the links.
struct Search {
    /// YouTube just refused the links from the first step.
    refused: bool,
    found: Option<Resolved>,
    error: Option<String>,
}

impl Search {
    fn new(refused: bool) -> Self {
        Self { refused, found: None, error: None }
    }

    fn steps(&self) -> &'static [Step] {
        let all = &[Step::Fast, Step::DefaultClients, Step::Official];
        if self.refused { &all[1..] } else { all }
    }

    /// Takes one step's answer. Returns what to stop with, or None to go on.
    fn add(&mut self, answer: Result<Option<Resolved>, String>, accepted: bool) -> Option<Result<Resolved, String>> {
        match answer {
            Ok(Some(stream)) if accepted => return Some(Ok(stream)),
            Ok(Some(stream)) => self.found = Some(stream),
            Ok(None) => {}
            // YouTube wants to be left alone; asking in other ways would only annoy it more.
            Err(e) if crate::downloads::is_refusal(&e) => return Some(self.found.take().ok_or(e)),
            // The links of a stream that just ended are missing now and then, so ask once
            // more. Not a third time: it may simply have no recording.
            Err(e) if e.to_lowercase().contains("live event has ended") => {
                if self.error.is_some() {
                    return Some(self.found.take().ok_or(e));
                }
                self.error = Some(e);
            }
            // It tried the official copy already, where that could help.
            Err(e) if self.found.is_none() && !self.refused => return Some(Err(e)),
            Err(e) => self.error = Some(e),
        }
        None
    }

    /// Nothing was accepted: the last links found, for the player to try.
    fn finish(self) -> Result<Resolved, String> {
        let error = self.error;
        self.found.ok_or_else(|| error.unwrap_or_else(|| "yt-dlp found no streams for this video".into()))
    }
}

/// A link can be refused for a moment after it's issued.
const REFUSED_FOR: Duration = Duration::from_millis(1200);

/// Whether YouTube hands out what the player is about to ask for.
async fn accepted(http: &reqwest::Client, stream: &Resolved) -> bool {
    // The desktop player and live streams wait for their links themselves.
    if cfg!(desktop) || stream.live {
        return true;
    }
    let choice = crate::player::choose(stream, 1080);
    match (choice.video, choice.audio, choice.muxed) {
        (Some(v), Some(a), _) => {
            let (v, a) = tokio::join!(link_accepted(http, stream, v), link_accepted(http, stream, a));
            v && a
        }
        (_, _, Some(m)) => link_accepted(http, stream, m).await,
        _ => true,
    }
}

/// Anything but a clear refusal counts as yes: the player has its own retries.
async fn link_accepted(http: &reqwest::Client, stream: &Resolved, format: &crate::ytdlp::Format) -> bool {
    // Not ready until then (an ad would play first); the player waits for it.
    if format.available_at.is_some_and(|t| t > now_secs()) {
        return true;
    }
    let began = Instant::now();
    loop {
        let mut request = http.get(&format.url).timeout(Duration::from_secs(4));
        for (k, v) in &stream.headers {
            request = request.header(k.as_str(), v.as_str());
        }
        match request.header(header::RANGE, "bytes=0-1").send().await {
            Ok(r) if r.status() == 403 => {}
            _ => return true,
        }
        if began.elapsed() >= REFUSED_FOR {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

/// Keep one worker and only the most recent batch of suggestions.
#[derive(Default)]
pub struct Prefetch {
    pending: Option<std::collections::VecDeque<String>>,
}

impl Prefetch {
    /// True when the caller must start the worker.
    pub fn submit(&mut self, ids: std::collections::VecDeque<String>) -> bool {
        !ids.is_empty() && self.pending.replace(ids).is_none()
    }

    pub fn take_next(&mut self) -> Option<String> {
        let next = self.pending.as_mut()?.pop_front();
        if next.is_none() {
            self.pending = None;
        }
        next
    }
}

/// Share one lookup across prefetch, playback and downloads. Keep URLs in memory only.
#[derive(Default)]
pub struct StreamCache {
    map: Mutex<HashMap<String, Entry>>,
}

impl StreamCache {
    fn lookup(&self, key: String) -> Arc<OnceCell<Cached>> {
        self.lookup_for_play(key, false).0
    }

    fn lookup_for_play(&self, key: String, fresh: bool) -> (Arc<OnceCell<Cached>>, bool) {
        let mut map = self.map.lock().unwrap();
        let now = now_secs();
        map.retain(|_, entry| entry.reusable(now));
        // Replace a rejected URL and reserve the retry in one lock. A
        // concurrent download must join the retry instead of caching the bad URL.
        let mut refused = false;
        if fresh {
            if let Some(entry) = map.remove(&key) {
                refused = entry.cell.get().is_some_and(|c| {
                    !c.stream.from_official && now.saturating_sub(c.fetched_at) < 300
                        && c.stream.resolved_at.elapsed() < Duration::from_secs(300)
                });
            }
        }
        if let Some(entry) = map.get_mut(&key) {
            entry.used = Instant::now();
            return (entry.cell.clone(), false);
        }
        // Never evict an in-flight lookup, even during a burst of requests.
        while map.len() >= MAX_STREAMS {
            let Some(oldest) = map.iter().filter(|(_, e)| e.cell.initialized())
                .min_by_key(|(_, e)| e.used).map(|(key, _)| key.clone()) else { break };
            map.remove(&oldest);
        }
        let cell = Arc::new(OnceCell::new());
        map.insert(key, Entry { used: Instant::now(), cell: cell.clone() });
        (cell, refused)
    }

    pub async fn get(&self, http: &reqwest::Client, ytdlp: &YtDlp, id: &str) -> Result<Arc<Resolved>, String> {
        self.resolve(http, ytdlp, id, false).await
    }

    pub async fn resolve(&self, http: &reqwest::Client, ytdlp: &YtDlp, id: &str, fresh: bool) -> Result<Arc<Resolved>, String> {
        let (cell, refused) = if fresh {
            self.lookup_for_play(id.to_string(), true)
        } else {
            (self.lookup(id.to_string()), false)
        };
        let cached = cell.get_or_try_init(|| async {
            let mut search = Search::new(refused);
            for step in search.steps() {
                let answer = match step {
                    Step::Fast => ytdlp.resolve(id).await.map(Some),
                    Step::DefaultClients => ytdlp.resolve_default_clients(id).await.map(Some),
                    Step::Official => ytdlp.resolve_official(id).await,
                };
                let accepted = match &answer {
                    Ok(Some(stream)) => accepted(http, stream).await,
                    _ => false,
                };
                if let Some(result) = search.add(answer, accepted) {
                    return result.map(Cached::new);
                }
            }
            search.finish().map(Cached::new)
        }).await?;
        Ok(cached.stream.clone())
    }

    /// Looks a video up ahead of time, once: if YouTube refuses the links,
    /// nothing is kept, and the slower ways wait until someone opens it.
    pub async fn prepare(&self, http: &reqwest::Client, ytdlp: &YtDlp, id: &str) -> Result<(), String> {
        let cell = self.lookup(id.to_string());
        cell.get_or_try_init(|| async {
            let stream = ytdlp.resolve(id).await?;
            if accepted(http, &stream).await { Ok(Cached::new(stream)) } else { Err("YouTube refused the links".to_string()) }
        }).await.map(|_| ())
    }

    pub fn contains(&self, id: &str) -> bool {
        self.map.lock().unwrap().get(id).is_some_and(|e| e.reusable(now_secs()))
    }

    pub fn invalidate(&self, id: &str) {
        self.map.lock().unwrap().remove(id);
    }
}

pub fn handle(app: AppHandle, request: Request<Vec<u8>>, responder: UriSchemeResponder) {
    tauri::async_runtime::spawn(async move {
        let response = if request.method() == "OPTIONS" {
            base(StatusCode::NO_CONTENT).body(Vec::new()).unwrap()
        } else {
            serve(&app, &request).await.unwrap_or_else(|(status, msg)| {
                base(status)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(msg.into_bytes())
                    .unwrap()
            })
        };
        responder.respond(response);
    });
}

fn base(status: StatusCode) -> tauri::http::response::Builder {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*")
        .header(header::ACCESS_CONTROL_EXPOSE_HEADERS, "Content-Range, Content-Length")
}

/// Reads `Range: bytes=start-[end]`. Suffix ranges are treated as a full read.
fn parse_range(request: &Request<Vec<u8>>) -> (u64, Option<u64>) {
    let Some(spec) = request
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
    else {
        return (0, None);
    };
    let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
    let start = a.trim().parse().unwrap_or(0);
    let end = b.trim().parse().ok().filter(|&e| e >= start);
    (start, end)
}

async fn serve(app: &AppHandle, request: &Request<Vec<u8>>) -> Result<Response<Vec<u8>>, Fail> {
    let path = request.uri().path().trim_start_matches('/');
    let path = urlencoding::decode(path).map_err(|_| (StatusCode::BAD_REQUEST, "bad path".to_string()))?;
    let (kind, arg) = path.split_once('/').ok_or((StatusCode::NOT_FOUND, "not found".to_string()))?;
    let state = app.state::<AppState>();
    match kind {
        "yt" => serve_youtube(&state, arg, parse_range(request)).await,
        "img" => serve_remote_image(&state, arg).await,
        "thumb" if valid_video_id(arg) => {
            let bytes = tokio::fs::read(state.downloads.thumbnail(arg))
                .await
                .map_err(|_| (StatusCode::NOT_FOUND, "no thumbnail".to_string()))?;
            Ok(base(StatusCode::OK).header(header::CONTENT_TYPE, "image/jpeg").body(bytes).unwrap())
        }
        _ => Err((StatusCode::NOT_FOUND, "not found".into())),
    }
}

pub fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn serve_youtube(state: &AppState, id: &str, (start, req_end): (u64, Option<u64>)) -> Result<Response<Vec<u8>>, Fail> {
    if !valid_video_id(id) {
        return Err((StatusCode::BAD_REQUEST, "bad video id".into()));
    }
    // A downloaded video plays from disk, so it works offline.
    let saved = crate::db::download(&state.db.lock().unwrap(), id).ok().flatten();
    if let Some(files) = saved.as_ref().and_then(|d| state.downloads.files(d)) {
        return serve_file(&files[0], "video/mp4", (start, req_end)).await;
    }
    let bad_gateway = |e: String| (StatusCode::BAD_GATEWAY, e);
    for attempt in 1..=MAX_ATTEMPTS {
        let resolved = state.streams.get(&state.http, &state.ytdlp, id).await.map_err(bad_gateway)?;
        let stream = crate::player::choose(&resolved, 360)
            .muxed
            .cloned()
            .ok_or_else(|| bad_gateway("This video has no file the desktop player can play.".into()))?;
        let age = resolved.resolved_at.elapsed();
        if age < URL_WARMUP {
            tokio::time::sleep(URL_WARMUP - age).await;
        }
        let mut end = start + YT_CHUNK - 1;
        if let Some(e) = req_end {
            end = end.min(e);
        }
        if let Some(size) = stream.size {
            if start >= size {
                return Ok(base(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                    .body(Vec::new())
                    .unwrap());
            }
            end = end.min(size - 1);
        }

        let mut req = state.http.get(&stream.url);
        for (k, v) in &resolved.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
            .map_err(|e| bad_gateway(e.to_string()))?;
        let status = resp.status();
        if (status == 403 || status == 410) && attempt < MAX_ATTEMPTS {
            // Halfway through, assume the URL itself went bad and resolve a new one.
            if attempt == MAX_ATTEMPTS / 2 {
                state.streams.invalidate(id);
            }
            tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt.min(3)))).await;
            continue;
        }
        if !status.is_success() {
            return Err(bad_gateway(format!("YouTube returned {status}")));
        }
        let total = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse::<u64>().ok());
        let body = resp.bytes().await.map_err(|e| bad_gateway(e.to_string()))?.to_vec();
        let builder = match total {
            Some(total) => base(StatusCode::PARTIAL_CONTENT)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_RANGE, format!("bytes {start}-{}/{total}", start + body.len().max(1) as u64 - 1)),
            None => base(StatusCode::OK),
        };
        return Ok(builder
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CONTENT_LENGTH, body.len())
            .body(body)
            .unwrap());
    }
    Err(bad_gateway("stream URL keeps expiring".into()))
}

/// Serves a byte range of a file on disk.
async fn serve_file(path: &std::path::Path, mime: &str, (start, req_end): (u64, Option<u64>)) -> Result<Response<Vec<u8>>, Fail> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let io = |_: std::io::Error| (StatusCode::NOT_FOUND, "The file is missing or can't be read.".to_string());
    let mut file = tokio::fs::File::open(path).await.map_err(io)?;
    let len = file.metadata().await.map_err(io)?.len();
    if start >= len {
        return Ok(base(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Vec::new())
            .unwrap());
    }
    let end = req_end.unwrap_or(u64::MAX).min(start + YT_CHUNK * 2 - 1).min(len - 1);
    file.seek(std::io::SeekFrom::Start(start)).await.map_err(io)?;
    let mut body = vec![0; (end - start + 1) as usize];
    file.read_exact(&mut body).await.map_err(io)?;
    Ok(base(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
        .header(header::CONTENT_LENGTH, body.len())
        .body(body)
        .unwrap())
}

/// Avatars come from Google's image CDN, which answers bursts of requests
/// from the web view with 429. Fetching them here, once, and keeping them on
/// disk avoids that and makes repeat views free.
async fn serve_remote_image(state: &AppState, url: &str) -> Result<Response<Vec<u8>>, Fail> {
    let parsed = reqwest::Url::parse(url).map_err(|_| (StatusCode::BAD_REQUEST, "bad url".to_string()))?;
    let host = parsed.host_str().unwrap_or("");
    let allowed = parsed.scheme() == "https"
        && ["googleusercontent.com", "ytimg.com", "ggpht.com"]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")));
    if !allowed {
        return Err((StatusCode::FORBIDDEN, "host not allowed".into()));
    }
    let path = state.image_cache.path_for(url);
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => {
            let _slot = state.image_cache.fetch_slots.acquire().await;
            if let Ok(bytes) = tokio::fs::read(&path).await {
                if !bytes.is_empty() {
                    return Ok(base(StatusCode::OK)
                        .header(header::CONTENT_TYPE, sniff_image(&bytes))
                        .header(header::CACHE_CONTROL, "max-age=604800")
                        .body(bytes)
                        .unwrap());
                }
            }
            let bytes = fetch_image(&state.http, url).await?;
            static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = path.with_extension(format!("part-{n}"));
            if tokio::fs::write(&tmp, &bytes).await.is_err() || tokio::fs::rename(&tmp, &path).await.is_err() {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            bytes
        }
    };
    Ok(base(StatusCode::OK)
        .header(header::CONTENT_TYPE, sniff_image(&bytes))
        .header(header::CACHE_CONTROL, "max-age=604800")
        .body(bytes)
        .unwrap())
}

async fn fetch_image(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, Fail> {
    let fail = |e: String| (StatusCode::BAD_GATEWAY, e);
    for attempt in 0..3u64 {
        let resp = http.get(url).send().await.map_err(|e| fail(e.to_string()))?;
        if resp.status() == StatusCode::TOO_MANY_REQUESTS && attempt < 2 {
            tokio::time::sleep(Duration::from_millis(800 * (attempt + 1))).await;
            continue;
        }
        let resp = resp.error_for_status().map_err(|e| fail(e.to_string()))?;
        return Ok(resp.bytes().await.map_err(|e| fail(e.to_string()))?.to_vec());
    }
    Err(fail("image server is rate limiting".into()))
}

fn sniff_image(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        [b'G', b'I', b'F', ..] => "image/gif",
        _ => "image/jpeg",
    }
}

/// Avatars saved under the app's cache folder, named by a hash of their URL.
pub struct ImageCache {
    dir: std::path::PathBuf,
    fetch_slots: tokio::sync::Semaphore,
}

impl ImageCache {
    /// Cache size above which the oldest images are deleted at startup.
    const MAX_BYTES: u64 = 60 * 1024 * 1024;

    pub fn new(dir: std::path::PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            fetch_slots: tokio::sync::Semaphore::new(6),
        }
    }

    pub fn path_for(&self, url: &str) -> std::path::PathBuf {
        use sha2::{Digest, Sha256};
        self.dir.join(format!("{:x}", Sha256::digest(url.as_bytes())))
    }

    /// Deletes the least recently written images once the cache is too big.
    pub fn trim(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if total <= Self::MAX_BYTES {
            return;
        }
        files.sort_by_key(|f| f.0);
        for (_, len, path) in files {
            if total <= Self::MAX_BYTES * 3 / 4 {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn stream(url: &str) -> Resolved {
        Resolved {
            formats: vec![crate::ytdlp::Format {
                url: url.into(),
                ..Default::default()
            }],
            duration: None,
            chapters: Vec::new(),
            live: false,
            headers: Vec::new(),
            resolved_at: Instant::now(),
            from_official: false,
        }
    }

    #[test]
    fn checks_expiry_with_a_minute_to_spare() {
        let now = 1_800_000_000;
        let link = |expire: u64| stream(&format!("https://cdn/video?id=1&expire={expire}&itag=2"));
        let cached = Cached::fetched_at(link(now + 300), now);
        assert!(cached.fresh(now + 239));
        assert!(!cached.fresh(now + 240));
        // Under a minute left: looked up again at once, not kept for hours.
        assert!(!Cached::fetched_at(link(now + 30), now).fresh(now));
        assert!(!Cached::fetched_at(link(now + 60), now).fresh(now));
        assert!(Cached::fetched_at(link(now + 61), now).fresh(now));
        // A clock far ahead of YouTube's must not expire every link at once.
        assert!(Cached::fetched_at(link(now), now).fresh(now));
        assert!(Cached::fetched_at(link(300), now).fresh(now));
        assert!(Cached::new(link(300)).fresh(now_secs()));
        // Wall-clock TTL catches deep sleep even when `Instant` did not advance.
        assert!(!Cached::fetched_at(stream("https://cdn/video"), now).fresh(now + STREAM_TTL.as_secs()));
        // A past expiry on one URL must not hide another's that is about to pass.
        for (file, manifest) in [(now - 1, now + 30), (now + 30, now - 1)] {
            let mut mixed = link(file);
            mixed.formats[0].manifest_url = Some(format!("https://cdn/expire/{manifest}/index"));
            let cached = Cached::fetched_at(mixed, now);
            assert_eq!(cached.expiry, Some(now + 30));
            assert!(!cached.fresh(now));
        }
        assert_eq!(url_expiry("https://cdn/expire/456/index?foo=1"), Some(456));
        assert_eq!(url_expiry("https://cdn/file?expire=unknown"), None);
        let mut live = stream("https://cdn/video?expire=500");
        live.formats[0].manifest_url = Some("https://cdn/expire/400/index".into());
        live.live = true;
        live.resolved_at -= Duration::from_secs(91);
        let cached = Cached::fetched_at(live, 0);
        assert_eq!(cached.expiry, Some(400));
        assert!(!cached.fresh(0));
    }

    #[test]
    fn shares_pending_and_completed_lookups_but_retries_after_failure() {
        let cache = StreamCache::default();
        let key = "video".to_string();
        let pending = cache.lookup(key.clone());
        assert!(Arc::ptr_eq(&pending, &cache.lookup(key.clone())));
        drop(pending);
        assert!(!cache.contains("video"));
        let ready = cache.lookup(key.clone());
        assert!(ready.set(Cached::new(stream("https://cdn/video"))).is_ok());
        assert!(Arc::ptr_eq(&ready, &cache.lookup(key.clone())));
        cache.invalidate("video");
        assert!(!cache.contains("video"));
    }

    #[test]
    fn prefetch_finishes_a_batch_but_replaces_stale_suggestions() {
        let mut queue = Prefetch::default();
        assert!(queue.submit(["a".into(), "b".into()].into()));
        assert_eq!(queue.take_next().as_deref(), Some("a"));
        assert!(!queue.submit(["c".into(), "d".into()].into()));
        assert_eq!(queue.take_next().as_deref(), Some("c"));
        assert_eq!(queue.take_next().as_deref(), Some("d"));
        assert!(!queue.submit(["e".into()].into()));
        assert_eq!(queue.take_next().as_deref(), Some("e"));
        assert_eq!(queue.take_next(), None);
        assert!(queue.submit(["f".into()].into()));
    }

    #[test]
    fn retry_replaces_the_fork_and_accounts_for_sleep() {
        for (age, official, retry) in [(0, false, true), (301, false, false), (0, true, false)] {
            let cache = StreamCache::default();
            let first = cache.lookup("a".into());
            let mut s = stream("https://cdn/video");
            s.from_official = official;
            assert!(first.set(Cached::fetched_at(s, now_secs() - age)).is_ok());
            let (pending, refused) = cache.lookup_for_play("a".into(), true);
            assert_eq!(refused, retry);
            assert!(!Arc::ptr_eq(&first, &pending));
            assert!(Arc::ptr_eq(&pending, &cache.lookup("a".into())));
        }
    }

    #[test]
    fn goes_on_to_the_next_lookup_until_links_are_accepted() {
        use Step::*;
        // Which steps run, and whose links win, when `works` gives accepted links and `fails` finds none.
        let run = |refused: bool, works: Option<Step>, fails: &[Step]| {
            let mut search = Search::new(refused);
            let mut tried = Vec::new();
            for &step in search.steps() {
                tried.push(step);
                let answer = if fails.contains(&step) { Err(format!("{step:?} failed")) } else { Ok(Some(stream(&format!("{step:?}")))) };
                if let Some(result) = search.add(answer, works == Some(step)) {
                    return (tried, result.map(|s| s.formats[0].url.clone()));
                }
            }
            (tried, search.finish().map(|s| s.formats[0].url.clone()))
        };
        assert_eq!(run(false, Some(Fast), &[]), (vec![Fast], Ok("Fast".into())));
        assert_eq!(run(false, Some(DefaultClients), &[]), (vec![Fast, DefaultClients], Ok("DefaultClients".into())));
        // The player was refused: not the same links again, and the half-minute one last.
        assert_eq!(run(true, Some(DefaultClients), &[]), (vec![DefaultClients], Ok("DefaultClients".into())));
        assert_eq!(run(true, Some(Official), &[DefaultClients]), (vec![DefaultClients, Official], Ok("Official".into())));
        // A video that can't be looked up at all says so at once.
        assert_eq!(run(false, None, &[Fast]), (vec![Fast], Err("Fast failed".into())));
        // Refused links are still better than none.
        assert_eq!(run(false, None, &[Official]).1, Ok("DefaultClients".into()));
        assert_eq!(run(true, None, &[DefaultClients, Official]).1, Err("Official failed".into()));
        // A stream that just ended gets one more try, and not the half-minute one.
        let ended = || Err("ERROR: [youtube] abc: This live event has ended.".to_string());
        let mut search = Search::new(false);
        assert!(search.add(ended(), false).is_none());
        assert_eq!(search.add(Ok(Some(stream("DefaultClients"))), true).unwrap().unwrap().formats[0].url, "DefaultClients");
        let mut search = Search::new(false);
        assert!(search.add(ended(), false).is_none());
        assert!(search.add(ended(), false).is_some_and(|r| r.is_err()));
        // A bot check ends it, with the links there are.
        let bot = || Err("YouTube requires verification. Try again later.".to_string());
        assert!(Search::new(true).add(bot(), false).is_some_and(|r| r.is_err()));
        let mut search = Search::new(false);
        assert!(search.add(Ok(Some(stream("Fast"))), false).is_none());
        assert_eq!(search.add(bot(), false).unwrap().unwrap().formats[0].url, "Fast");
    }

    #[test]
    fn caps_the_cache_without_evicting_active_lookups() {
        let cache = StreamCache::default();
        let pending = cache.lookup("video".to_string());
        for i in 0..MAX_STREAMS + 2 {
            let cell = cache.lookup(i.to_string());
            assert!(cell.set(Cached::new(stream("https://cdn/video"))).is_ok());
        }
        assert_eq!(cache.map.lock().unwrap().len(), MAX_STREAMS);
        assert!(Arc::ptr_eq(&pending, &cache.lookup("video".to_string())));
    }
}
