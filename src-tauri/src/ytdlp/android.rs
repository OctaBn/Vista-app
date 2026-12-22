//! yt-dlp on Android: the copy bundled in the app (with its own Python and
//! QuickJS), run through Vista's Kotlin plugin, and the official copy kept
//! beside it for videos the bundled one can't read (`official`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tauri::AppHandle;
use tauri_plugin_vista_android::VistaAndroidExt;
use tokio::sync::OnceCell;

use super::official::{self, Engine};
use super::{Resolved, Status};

pub struct YtDlp {
    app: AppHandle,
    /// yt-dlp keeps what it worked out about YouTube's player code here, so
    /// later runs skip the slow part. Its default (~/.cache) isn't writable.
    cache: PathBuf,
    /// Holds `player_cache.py`, which lets yt-dlp keep YouTube's prepared
    /// player script; `None` if it couldn't be written.
    plugin_dir: Option<String>,
    /// `worker.py`, which the plugin keeps running so videos don't wait for
    /// Python to start; `None` if it couldn't be written (runs then start
    /// their own Python, as before).
    worker: Option<String>,
    /// The official yt-dlp, updated daily (`keep_official_current`).
    official: official::Store,
    /// Its own cache, so the two copies never share prepared files.
    official_cache: PathBuf,
    /// Which copy answered the last lookup that worked.
    last_used: Mutex<Option<String>>,
    /// The bundled copy's version, once it has answered.
    version: OnceCell<String>,
    /// Last time `challenge-solver` was cleared on a fork solving error.
    last_cache_wipe: Mutex<Option<Instant>>,
    cache_users: Arc<RwLock<()>>,
}

/// YouTube replaces its player every week or two; prepared copies of old
/// ones (4 MB each) are deleted after this long.
const PLAYER_CACHE_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Don't wipe and rebuild the prepared player on every single broken video.
const CACHE_WIPE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// Writes Vista's yt-dlp plugin where `--plugin-dirs` finds it.
fn install_plugin(bin_dir: &Path) -> Option<String> {
    let root = bin_dir.join("ytdlp-plugins");
    // yt-dlp looks for plugin packages inside the folder it's given.
    let dir = root.join("vista").join("yt_dlp_plugins").join("extractor");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::write(dir.join("vista_player_cache.py"), include_str!("player_cache.py")).ok()?;
    Some(root.to_string_lossy().into_owned())
}

/// Writes the worker script the plugin runs (see `YtdlpWorker.kt`).
fn install_worker(bin_dir: &Path) -> Option<String> {
    let path = bin_dir.join("ytdlp-worker.py");
    std::fs::create_dir_all(bin_dir).ok()?;
    std::fs::write(&path, include_str!("worker.py")).ok()?;
    Some(path.to_string_lossy().into_owned())
}

impl YtDlp {
    pub fn new(app: AppHandle, bin_dir: PathBuf) -> Self {
        Self {
            app,
            cache: bin_dir.join("cache"),
            official: official::Store::new(bin_dir.join("ytdlp-official")),
            official_cache: bin_dir.join("ytdlp-official-cache"),
            last_used: Mutex::new(None),
            version: OnceCell::new(),
            last_cache_wipe: Mutex::new(None),
            cache_users: Arc::default(),
            plugin_dir: install_plugin(&bin_dir),
            worker: install_worker(&bin_dir),
        }
        .trim_player_cache()
    }

    /// Where yt-dlp keeps prepared players (and its solver's own scripts).
    fn player_cache(&self) -> PathBuf {
        self.cache.join("challenge-solver")
    }

    /// Deletes prepared players nothing has written for a while.
    fn trim_player_cache(self) -> Self {
        let old = |e: &std::fs::DirEntry| {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age > PLAYER_CACHE_AGE)
        };
        for dir in [self.player_cache(), self.official_cache.join("challenge-solver")] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten().filter(old) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        self
    }

    /// The plugin blocks until yt-dlp is done, so call it off the async runtime.
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&AppHandle) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let app = self.app.clone();
        tauri::async_runtime::spawn_blocking(move || f(&app))
            .await
            .map_err(|e| e.to_string())?
    }

    pub async fn status(&self) -> Status {
        // The first ask also starts the persistent worker and imports YouTube
        // offline. Later asks (the About line) don't wake a worker that went idle:
        // the bundled copy's version can't change while the app runs.
        let version = self
            .version
            .get_or_try_init(|| async {
                let worker = self.worker.clone();
                let out = self
                    .call(move |app| app.vista_android().ytdlp(&["--version".into()], worker.as_deref()))
                    .await?;
                if out.exit_code == 0 && !out.out.trim().is_empty() {
                    Ok(format!("{} (OctaBn)", out.out.trim()))
                } else {
                    Err(out.err)
                }
            })
            .await
            .ok()
            .cloned();
        Status {
            installed: version.is_some(),
            managed: true,
            version,
            path: None,
            js_runtime: Some("quickjs"),
            fallback: self.official.current().map(|(v, _)| format!("{v} (official)")),
            last_used: self.last_used.lock().unwrap().clone(),
        }
    }

    /// Looks for a new official yt-dlp once a day while the app runs on an
    /// unmetered connection, and installs it once it runs on this phone.
    /// Lookups go on meanwhile: a new copy gets a file of its own, so a run
    /// still reading the old one isn't disturbed.
    pub async fn keep_official_current(&self, http: &reqwest::Client) {
        let mut backoff_hours: u64 = 1;
        loop {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            let due_in = self.official.next_due_secs(now);
            if due_in > 0 {
                tokio::time::sleep(Duration::from_secs(due_in)).await;
                continue;
            }
            let unmetered = self.call(|app| app.vista_android().unmetered()).await.unwrap_or(false);
            if !unmetered {
                tokio::time::sleep(Duration::from_secs(60 * 60)).await;
                continue;
            }
            match self.update_official(http).await {
                Ok(()) => {
                    self.official.mark_checked(now);
                    backoff_hours = 1;
                    tokio::time::sleep(official::CHECK_EVERY).await;
                }
                Err(e) => {
                    eprintln!("official yt-dlp update failed: {e}");
                    tokio::time::sleep(Duration::from_secs(backoff_hours * 60 * 60)).await;
                    backoff_hours = (backoff_hours * 2).min(6);
                }
            }
        }
    }

    async fn update_official(&self, http: &reqwest::Client) -> Result<(), String> {
        let installed = self.official.current().map(|(v, _)| v);
        let Some(release) = official::latest(http, installed.as_deref()).await? else {
            return Ok(());
        };
        if !self.official.worth_trying(&release.version) {
            return Ok(());
        }
        let (sha256, bytes) = official::download(http, &release).await?;
        let check = |part: PathBuf| async move {
            let archive = part.to_string_lossy().into_owned();
            let out = self.call(move |app| app.vista_android().ytdlp_once(&["--version".into()], &archive)).await?;
            if out.exit_code == 0 { Ok(out.out) } else { Err(out.err) }
        };
        match self.official.install(&release.version, &bytes, &sha256, check).await {
            Ok(()) => Ok(()),
            Err(e) if e.is_permanent() => {
                // Downloading it again would fail the same way; wait for the next release.
                eprintln!("official yt-dlp {} skipped: {e}", release.version);
                self.official.mark_failed(&release.version);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    pub async fn install(
        &self,
        _http: &reqwest::Client,
        _progress: impl FnMut(u64, Option<u64>),
    ) -> Result<String, String> {
        self.status()
            .await
            .version
            .ok_or_else(|| "yt-dlp does not run on this phone".to_string())
    }

    /// Runs the bundled copy, parses its streams, and retries once with the
    /// official copy if YouTube changed in a way the bundled copy can't handle
    /// yet. Each lookup starts with the bundled copy again.
    pub(super) async fn resolve_with_fallback(&self, args: &[&str], fast_client: bool) -> Result<Resolved, String> {
        let official = self.official.current();
        let version = official.as_ref().map(|(v, _)| v.clone());
        let fork = self.run_fork(args, fast_client);
        let retry = official.map(|(_, path)| {
            move || async move {
                let info = self.run_official(args, path).await?;
                let mut resolved = super::parse_resolved(&info)?;
                resolved.from_official = true;
                Ok(resolved)
            }
        });
        let (found, engine) = official::with_fallback(fork, retry).await;
        if found.is_ok() {
            let used = match (engine, version) {
                (Engine::Official, Some(v)) => format!("official {v}"),
                _ => "bundled".to_string(),
            };
            *self.last_used.lock().unwrap() = Some(used);
        }
        found
    }

    /// Runs the official copy directly once (used when a freshly issued fork
    /// stream URL fails CDN playback with 403). Returns `Ok(None)` if no
    /// official copy is installed yet.
    pub(super) async fn resolve_official_only(&self, args: &[&str]) -> Result<Option<Resolved>, String> {
        let Some((version, path)) = self.official.current() else {
            return Ok(None);
        };
        let info = self.run_official(args, path).await?;
        let mut resolved = super::parse_resolved(&info)?;
        resolved.from_official = true;
        *self.last_used.lock().unwrap() = Some(format!("official {version}"));
        Ok(Some(resolved))
    }

    /// The official copy, once, in a Python of its own (so the two copies'
    /// modules never mix), without Vista's player plugin, which is written
    /// for the bundled copy.
    async fn run_official(&self, args: &[&str], archive: PathBuf) -> Result<Value, String> {
        let cache = self.official_cache.to_string_lossy();
        let args: Vec<String> = super::BASE_ARGS
            .iter()
            .copied()
            .chain(["--cache-dir", &cache])
            .chain(["--extractor-args", "youtube:skip=dash,translated_subs"])
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect();
        let archive = archive.to_string_lossy().into_owned();
        let out = self.call(move |app| app.vista_android().ytdlp_once(&args, &archive)).await?;
        super::parse_output(out.exit_code == 0, out.out.as_bytes(), &out.err)
    }

    async fn run_fork(&self, args: &[&str], fast_client: bool) -> Result<Resolved, String> {
        let cache = self.cache.to_string_lossy();
        // Prefer `visionos` ahead of `tv_samsung` on initial lookups: `tv_samsung`
        // frequently carries 5-30 s server-side pre-roll ad 403 delays, whereas
        // `visionos` (and yt-dlp's automatic fallbacks for kids/live videos) starts
        // immediately. `player_cache.py` only asks `tv_samsung` when `visionos` has
        // nothing to play. Retries after a CDN 403 fall back to yt-dlp's default order.
        // For 001 players yt-dlp's embed ES6 script is smaller to prepare.
        // Keep its other defaults, including exceptions for specific players.
        const FAST_NORMAL: &str = "youtube:skip=dash,vod_hls,translated_subs;player_client=visionos,tv_samsung";
        const FAST_COMPACT: &str = "youtube:skip=dash,vod_hls,translated_subs;player_client=visionos,tv_samsung;player_js_variant=default,001>embed_es6_tcl";
        const DEFAULT_NORMAL: &str = "youtube:skip=dash,vod_hls,translated_subs";
        const DEFAULT_COMPACT: &str = "youtube:skip=dash,vod_hls,translated_subs;player_js_variant=default,001>embed_es6_tcl";
        let (normal, compact) = if fast_client { (FAST_NORMAL, FAST_COMPACT) } else { (DEFAULT_NORMAL, DEFAULT_COMPACT) };
        let run = async |options: &str| {
            let plugins = self.plugin_dir.as_deref().map(|d| ["--plugin-dirs", d]);
            let args: Vec<String> = super::BASE_ARGS
                .iter()
                .copied()
                .chain(["--cache-dir", &cache])
                .chain(plugins.into_iter().flatten())
                .chain(["--extractor-args", options])
                .chain(args.iter().copied())
                .map(str::to_string)
                .collect();
            let worker = self.worker.clone();
            let users = self.cache_users.clone();
            let out = self.call(move |app| {
                // Hold this inside the blocking call even if the async caller goes away.
                let _reader = users.read().unwrap();
                app.vista_android().ytdlp(&args, worker.as_deref())
            }).await?;
            let info = super::parse_output(out.exit_code == 0, out.out.as_bytes(), &out.err)?;
            super::parse_resolved(&info)
        };
        // Reuse the existing repair attempt for the default variant. A
        // missing cache or concurrent reader mustn't prevent this retry.
        let cooling_down = self.last_cache_wipe.lock().unwrap().is_some_and(|t| t.elapsed() < CACHE_WIPE_COOLDOWN);
        if cooling_down {
            return run(normal).await;
        }
        match run(compact).await {
            Err(e) if super::retry_default_player(&e) => {
                self.try_wipe_player_cache();
                run(normal).await
            }
            result => result,
        }
    }

    fn try_wipe_player_cache(&self) {
        let Ok(_writer) = self.cache_users.try_write() else { return };
        let mut last = self.last_cache_wipe.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < CACHE_WIPE_COOLDOWN) {
            return;
        }
        let _ = std::fs::remove_dir_all(self.player_cache());
        *last = Some(Instant::now());
    }
}
