//! Picking streams for a video and handing them to the player: the native
//! video player on Android, or the page's <video> element on desktop (which
//! is only meant for testing the app, so it plays the 360p file that has
//! sound and picture together).

use serde::Serialize;

use crate::extras::Segment;
use crate::ytdlp::{Format, Resolved};

/// The streams picked for one video at one quality.
#[derive(Debug, Default)]
pub struct Choice<'a> {
    pub video: Option<&'a Format>,
    pub audio: Option<&'a Format>,
    /// Picture and sound in one file (desktop, and videos without separate streams).
    pub muxed: Option<&'a Format>,
    /// The HLS playlist of a live stream, or of one that ended so recently
    /// that YouTube has no normal files of it yet.
    pub hls: Option<&'a str>,
    /// Every quality on offer, best first.
    pub heights: Vec<u32>,
}

/// Codecs the phone can play, best first for each size. Up to 1080p, H.264
/// is decoded in hardware by every phone; above it only VP9 and AV1 exist.
fn codec_rank(f: &Format, height: u32) -> u8 {
    let codec = f.vcodec.as_deref().unwrap_or("");
    let order: [&str; 3] = if height <= 1080 { ["avc1", "vp", "av01"] } else { ["vp", "av01", "avc1"] };
    order.iter().position(|c| codec.starts_with(c)).map_or(0, |i| 3 - i as u8)
}

fn plain(f: &Format) -> bool {
    f.protocol == "https"
}

pub fn choose(r: &Resolved, quality: u32) -> Choice<'_> {
    // A running stream's other links are only pieces of it.
    let plain = |f: &Format| plain(f) && !r.live;
    let videos: Vec<&Format> = r
        .formats
        .iter()
        .filter(|f| plain(f) && f.has_video() && !f.has_audio() && f.height.is_some())
        .filter(|f| codec_rank(f, f.height.unwrap_or(0)) > 0)
        .collect();
    let mut heights: Vec<u32> = videos.iter().filter_map(|f| f.height).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();
    let target = heights.iter().copied().find(|&h| h <= quality).or(heights.last().copied());
    let video = target.and_then(|h| {
        videos
            .iter()
            .copied()
            .filter(|f| f.height == Some(h))
            .max_by(|a, b| codec_rank(a, h).cmp(&codec_rank(b, h)).then(a.tbr.total_cmp(&b.tbr)))
    });
    // The original-language track, full dynamic range, AAC before Opus.
    let audio = r
        .formats
        .iter()
        .filter(|f| plain(f) && f.has_audio() && !f.has_video() && !f.is_drc())
        .max_by(|a, b| {
            a.language_preference
                .cmp(&b.language_preference)
                .then((a.ext == "m4a").cmp(&(b.ext == "m4a")))
                .then(a.tbr.total_cmp(&b.tbr))
        });
    let muxed = r
        .formats
        .iter()
        .filter(|f| plain(f) && f.has_video() && f.has_audio())
        .max_by(|a, b| a.height.cmp(&b.height));
    let hls = if muxed.is_none() && (video.is_none() || audio.is_none()) {
        r.formats
            .iter()
            .filter(|f| f.protocol.starts_with("m3u8"))
            .max_by(|a, b| a.height.cmp(&b.height))
            .and_then(|f| f.manifest_url.as_deref().or(Some(f.url.as_str())))
    } else {
        None
    };
    Choice { video, audio, muxed, hls, heights }
}

/// What the page needs to know about the video that is now playing.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayInfo {
    pub qualities: Vec<u32>,
    pub quality: Option<u32>,
    pub duration: Option<f64>,
    pub chapters: Vec<crate::ytdlp::Chapter>,
    pub segments: Vec<Segment>,
    pub live: bool,
    /// Desktop: the `media://` path for the page's <video> element.
    pub src: Option<String>,
    /// Playing a download.
    pub offline: bool,
}

/// How long the Android player retries a 403 at least. Short: `StreamCache` has
/// checked the links, and one refused for longer than this stays refused.
pub const MIN_RETRY_WINDOW_MS: u64 = 1_500;
/// Upper bound on waiting for a YouTube `available_at` pre-roll timestamp so
/// 15-30 s unskippable ad delays on fallback clients succeed while clock skew
/// or persistent 403s still reach fallback.
pub const MAX_RETRY_WINDOW_MS: u64 = 35_000;

/// Computes a fixed monotonic retry budget (in ms) for Android's progressive
/// `ChunkedDataSource` when opening a stream. Ready streams still start on the
/// first request with zero sleep; temporary 403s retry until this fixed window
/// elapses, avoiding comparing elapsed age to a shrinking remaining wait.
pub fn retry_window_ms(available_at: Option<u64>, now_secs: u64) -> u64 {
    let wait_ms = available_at
        .and_then(|avail| avail.checked_sub(now_secs))
        .map(|secs| secs.saturating_add(1).saturating_mul(1_000))
        .unwrap_or(0);
    wait_ms.clamp(MIN_RETRY_WINDOW_MS, MAX_RETRY_WINDOW_MS)
}

/// Everything the Android player needs to play a video.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadArgs {
    pub id: String,
    pub video_url: Option<String>,
    pub audio_url: Option<String>,
    /// Picture and sound in one file, when there are no separate streams.
    pub muxed_url: Option<String>,
    pub hls_url: Option<String>,
    pub headers: std::collections::HashMap<String, String>,
    /// Where to start, in seconds.
    pub start: f64,
    pub title: String,
    pub channel: String,
    pub artwork: String,
    pub segments: Vec<Segment>,
    pub qualities: Vec<u32>,
    pub quality: Option<u32>,
    /// Bounded 403 retry window (ms) for progressive streams before failing over.
    pub retry_window_ms: u64,
}

impl LoadArgs {
    pub fn new(id: &str, r: &Resolved, c: &Choice) -> Self {
        let (video, audio) = match (c.video, c.audio) {
            (Some(v), Some(a)) => (Some(v), Some(a)),
            _ => (None, None),
        };
        let available_at = if video.is_some() && audio.is_some() {
            [video, audio].into_iter().flatten().filter_map(|f| f.available_at).max()
        } else {
            c.muxed.and_then(|f| f.available_at)
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            id: id.to_string(),
            video_url: video.map(|f| f.url.clone()),
            audio_url: audio.map(|f| f.url.clone()),
            muxed_url: c.muxed.map(|f| f.url.clone()),
            hls_url: c.hls.map(str::to_string),
            headers: r.headers.iter().cloned().collect(),
            qualities: c.heights.clone(),
            quality: video.and_then(|f| f.height).or_else(|| c.muxed.and_then(|f| f.height)),
            retry_window_ms: retry_window_ms(available_at, now),
            ..Default::default()
        }
    }

    pub fn playable(&self) -> bool {
        self.hls_url.is_some() || self.video_url.is_some() || self.muxed_url.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn f(id: &str, height: Option<u32>, vcodec: Option<&str>, acodec: Option<&str>, ext: &str, tbr: f64) -> Format {
        Format {
            id: id.into(),
            url: format!("https://cdn/{id}"),
            height,
            vcodec: vcodec.map(str::to_string),
            acodec: acodec.map(str::to_string),
            ext: ext.into(),
            tbr,
            protocol: "https".into(),
            ..Default::default()
        }
    }

    fn resolved(formats: Vec<Format>) -> Resolved {
        Resolved { formats, headers: vec![], duration: None, chapters: vec![], live: false, resolved_at: Instant::now(), from_official: false }
    }

    #[test]
    fn picks_streams() {
        let mut hls = f("270", Some(1080), Some("avc1"), None, "mp4", 5000.0);
        hls.protocol = "m3u8_native".into();
        let r = resolved(vec![
            f("140-drc", None, None, Some("mp4a.40.2"), "m4a", 130.0),
            f("140", None, None, Some("mp4a.40.2"), "m4a", 129.0),
            f("251", None, None, Some("opus"), "webm", 137.0),
            f("18", Some(360), Some("avc1.42001E"), Some("mp4a.40.2"), "mp4", 484.0),
            f("136", Some(720), Some("avc1.4D401F"), None, "mp4", 592.0),
            f("247", Some(720), Some("vp9"), None, "webm", 733.0),
            f("137", Some(1080), Some("avc1.640028"), None, "mp4", 1769.0),
            f("399", Some(1080), Some("av01.0.08M.08"), None, "mp4", 897.0),
            f("271", Some(1440), Some("vp9"), None, "webm", 3692.0),
            f("400", Some(1440), Some("av01.0.12M.08"), None, "mp4", 2508.0),
            hls,
        ]);
        let c = choose(&r, 1080);
        assert_eq!(c.heights, [1440, 1080, 720]);
        assert_eq!(c.video.unwrap().id, "137");
        assert_eq!(c.audio.unwrap().id, "140");
        assert_eq!(c.muxed.unwrap().id, "18");
        assert!(c.hls.is_none());
        assert_eq!(choose(&r, 4320).video.unwrap().id, "271");
        assert_eq!(choose(&r, 720).video.unwrap().id, "136");
        // Below the smallest size on offer: the smallest.
        assert_eq!(choose(&r, 144).video.unwrap().id, "136");
        let args = LoadArgs::new("abc", &r, &c);
        assert_eq!(args.video_url.as_deref(), Some("https://cdn/137"));
        assert_eq!(args.qualities, [1440, 1080, 720]);
        assert_eq!(args.quality, Some(1080));
        assert!(args.playable());
    }

    #[test]
    fn streams_that_just_ended_use_hls() {
        let mut hls = f("270", Some(1080), Some("avc1"), None, "mp4", 5000.0);
        hls.protocol = "m3u8_native".into();
        hls.manifest_url = Some("https://manifest/master.m3u8".into());
        let mut pieces = f("137", Some(1080), Some("avc1"), None, "mp4", 4000.0);
        pieces.protocol = "http_dash_segments".into();
        let r = resolved(vec![pieces, hls]);
        let c = choose(&r, 1080);
        assert_eq!(c.hls, Some("https://manifest/master.m3u8"));
        assert!(c.video.is_none() && c.muxed.is_none() && c.heights.is_empty());
        assert!(LoadArgs::new("abc", &r, &c).playable());
    }

    #[test]
    fn live_streams_use_hls() {
        let mut hls = f("95", Some(720), Some("avc1"), Some("mp4a"), "mp4", 2000.0);
        hls.protocol = "m3u8_native".into();
        hls.manifest_url = Some("https://manifest/master.m3u8".into());
        // With `formats=incomplete`, yt-dlp lists the pieces of a live stream too.
        let mut r = resolved(vec![
            f("137", Some(1080), Some("avc1"), None, "mp4", 4000.0),
            f("140", None, None, Some("mp4a.40.2"), "m4a", 129.0),
            hls,
        ]);
        r.live = true;
        let c = choose(&r, 1080);
        assert_eq!(c.hls, Some("https://manifest/master.m3u8"));
        assert!(c.video.is_none() && c.heights.is_empty());
        assert!(LoadArgs::new("abc", &r, &c).playable());
    }

    #[test]
    fn retry_window_bounds_available_at_for_preroll_and_skew() {
        // Missing or past available_at keeps the short baseline window.
        assert_eq!(retry_window_ms(None, 1000), MIN_RETRY_WINDOW_MS);
        assert_eq!(retry_window_ms(Some(990), 1000), MIN_RETRY_WINDOW_MS);
        // A URL ready at +9 s gets a fixed 10 s monotonic window, so retrying at 7 s
        // still continues past 9 s, while a persistent 403 expires at 10 s.
        let window = retry_window_ms(Some(1009), 1000);
        assert_eq!(window, 10_000);
        assert!(7_000 < window);
        assert!(9_000 < window);
        assert!(10_000 >= window);
        // Unskippable 29 s pre-roll delays on tv_samsung fallback are honored.
        assert_eq!(retry_window_ms(Some(1029), 1000), 30_000);
        // Far-future timestamps (clock skew) are capped at 35 s so fallback still runs.
        assert_eq!(retry_window_ms(Some(9999), 1000), MAX_RETRY_WINDOW_MS);
    }

    #[test]
    fn load_args_ignores_unused_muxed_available_at() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut muxed = f("18", Some(360), Some("avc1.42001E"), Some("mp4a.40.2"), "mp4", 484.0);
        muxed.available_at = Some(now + 25);
        let r = resolved(vec![
            f("137", Some(1080), Some("avc1.640028"), None, "mp4", 1769.0),
            f("140", None, None, Some("mp4a.40.2"), "m4a", 129.0),
            muxed,
        ]);
        let c = choose(&r, 1080);
        let args = LoadArgs::new("abc", &r, &c);
        assert_eq!(args.retry_window_ms, MIN_RETRY_WINDOW_MS);
    }
}
