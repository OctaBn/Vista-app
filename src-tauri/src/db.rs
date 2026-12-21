//! Everything Vista remembers, in one SQLite file: subscriptions, the feed of
//! their uploads, watch history (with where you stopped), Watch later and
//! your own playlists.
//! Videos are stored as JSON next to the columns they are looked up by.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::feeds::Entry;
use crate::youtube::Playlist;
use crate::{Channel, Video};

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS subscriptions (
            channel_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            avatar TEXT,
            added INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS feed (
            video_id TEXT PRIMARY KEY,
            channel_id TEXT NOT NULL,
            published INTEGER NOT NULL,
            short INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS feed_published ON feed (published DESC);
        CREATE TABLE IF NOT EXISTS history (
            video_id TEXT PRIMARY KEY,
            data TEXT NOT NULL,
            position REAL NOT NULL DEFAULT 0,
            duration REAL,
            watched INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS history_watched ON history (watched DESC);
        CREATE TABLE IF NOT EXISTS later (
            video_id TEXT PRIMARY KEY,
            data TEXT NOT NULL,
            added INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS downloads (
            video_id TEXT PRIMARY KEY,
            data TEXT NOT NULL,
            quality INTEGER NOT NULL,
            files TEXT NOT NULL DEFAULT '[]',
            size INTEGER NOT NULL DEFAULT 0,
            done INTEGER NOT NULL DEFAULT 0,
            error TEXT,
            added INTEGER NOT NULL,
            auto INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS saved_playlists (
            playlist_id TEXT PRIMARY KEY,
            data TEXT NOT NULL,
            added INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS searches (
            query TEXT PRIMARY KEY COLLATE NOCASE,
            at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS my_playlists (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            created INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS my_playlist_videos (
            playlist_id INTEGER NOT NULL REFERENCES my_playlists (id) ON DELETE CASCADE,
            video_id TEXT NOT NULL,
            data TEXT NOT NULL,
            added INTEGER NOT NULL,
            PRIMARY KEY (playlist_id, video_id)
        );
        CREATE TABLE IF NOT EXISTS hidden (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            added INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;
    // Vista 0.7.2 and older didn't note which downloads were automatic.
    if conn.prepare("SELECT auto FROM downloads LIMIT 0").is_err() {
        conn.execute_batch(
            "ALTER TABLE downloads ADD COLUMN auto INTEGER NOT NULL DEFAULT 0;
            UPDATE downloads SET auto = 1 WHERE done = 0 AND video_id IN (SELECT video_id FROM later);",
        )?;
    }
    Ok(conn)
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn to_json(v: &Video) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn from_json(s: String) -> Option<Video> {
    serde_json::from_str(&s).ok()
}

// ---- subscriptions -------------------------------------------------------

pub fn subscriptions(conn: &Connection) -> rusqlite::Result<Vec<Channel>> {
    let mut stmt = conn.prepare("SELECT channel_id, name, avatar FROM subscriptions ORDER BY name COLLATE NOCASE")?;
    let rows = stmt.query_map([], |r| {
        Ok(Channel {
            id: r.get(0)?,
            name: r.get(1)?,
            avatar: r.get(2)?,
            ..Default::default()
        })
    })?;
    rows.collect()
}

pub fn subscribe(conn: &Connection, c: &Channel) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO subscriptions (channel_id, name, avatar, added) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (channel_id) DO UPDATE SET name = excluded.name, avatar = COALESCE(excluded.avatar, avatar)",
        params![c.id, c.name, c.avatar, now()],
    )?;
    Ok(())
}

pub fn unsubscribe(conn: &Connection, channel_id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM subscriptions WHERE channel_id = ?1", [channel_id])?;
    conn.execute("DELETE FROM feed WHERE channel_id = ?1", [channel_id])?;
    Ok(())
}

pub fn is_subscribed(conn: &Connection, channel_id: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM subscriptions WHERE channel_id = ?1", [channel_id], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

/// Channels whose name or avatar still need looking up (imported ones).
pub fn incomplete_subscriptions(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT channel_id FROM subscriptions WHERE avatar IS NULL")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    rows.collect()
}

/// Adds the channels from a Google Takeout `subscriptions.csv`. Returns how
/// many were new.
pub fn import_subscriptions(conn: &mut Connection, channels: &[Channel]) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let mut added = 0;
    for c in channels {
        added += tx.execute(
            "INSERT OR IGNORE INTO subscriptions (channel_id, name, avatar, added) VALUES (?1, ?2, NULL, ?3)",
            params![c.id, c.name, now()],
        )?;
    }
    tx.commit()?;
    Ok(added)
}

// ---- feed ----------------------------------------------------------------

/// How long feed entries are kept.
const FEED_KEEP_SECS: i64 = 120 * 24 * 60 * 60;

pub fn save_feed(conn: &mut Connection, entries: &[Entry]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO feed (video_id, channel_id, published, short, data) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (video_id) DO UPDATE SET data = excluded.data, short = excluded.short",
        )?;
        for e in entries {
            let (Some(channel_id), Some(published)) = (&e.video.channel_id, e.video.published_at) else {
                continue;
            };
            stmt.execute(params![e.video.id, channel_id, published, e.short, to_json(&e.video)])?;
        }
    }
    tx.execute("DELETE FROM feed WHERE published < ?1", [now() - FEED_KEEP_SECS])?;
    tx.execute("DELETE FROM feed WHERE channel_id NOT IN (SELECT channel_id FROM subscriptions)", [])?;
    tx.commit()
}

/// The newest uploads of subscribed channels, with each channel's avatar.
pub fn feed(conn: &Connection, shorts: bool, limit: u32) -> rusqlite::Result<Vec<Video>> {
    let mut stmt = conn.prepare(
        "SELECT f.data, s.avatar FROM feed f JOIN subscriptions s ON s.channel_id = f.channel_id
         WHERE ?1 OR f.short = 0 ORDER BY f.published DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![shorts, limit], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
    Ok(rows
        .filter_map(Result::ok)
        .filter_map(|(data, avatar)| {
            let mut v = from_json(data)?;
            v.avatar = avatar;
            Some(v)
        })
        .collect())
}

pub fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

// ---- history and Watch later --------------------------------------------

/// A watched video and where it was left off.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Watched {
    pub video: Video,
    pub position: f64,
    pub duration: Option<f64>,
    pub watched: i64,
}

pub fn history_add(conn: &Connection, v: &Video) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO history (video_id, data, duration, watched) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (video_id) DO UPDATE SET data = excluded.data, watched = excluded.watched,
           duration = COALESCE(excluded.duration, duration)",
        params![v.id, to_json(v), v.duration, now()],
    )?;
    Ok(())
}

pub fn history_progress(conn: &Connection, id: &str, position: f64, duration: Option<f64>) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE history SET position = ?2, duration = COALESCE(?3, duration) WHERE video_id = ?1",
        params![id, position, duration],
    )?;
    Ok(())
}

pub fn history(conn: &Connection, limit: u32) -> rusqlite::Result<Vec<Watched>> {
    let mut stmt = conn.prepare("SELECT data, position, duration, watched FROM history ORDER BY watched DESC LIMIT ?1")?;
    let rows = stmt.query_map([limit], |r| {
        Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    Ok(rows
        .filter_map(Result::ok)
        .filter_map(|(data, position, duration, watched)| {
            Some(Watched {
                video: from_json(data)?,
                position,
                duration,
                watched,
            })
        })
        .collect())
}

/// Every video in the history, however long ago.
pub fn watched_ids(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT video_id FROM history")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    rows.collect()
}

/// Where each of `ids` was left off, for progress bars on thumbnails.
pub fn positions(conn: &Connection, ids: &[String]) -> rusqlite::Result<Vec<(String, f64, Option<f64>)>> {
    let mut stmt = conn.prepare("SELECT position, duration FROM history WHERE video_id = ?1")?;
    let mut out = Vec::new();
    for id in ids {
        if let Some((p, d)) = stmt.query_row([id], |r| Ok((r.get(0)?, r.get(1)?))).optional()? {
            out.push((id.clone(), p, d));
        }
    }
    Ok(out)
}

pub fn history_remove(conn: &Connection, id: Option<&str>) -> rusqlite::Result<()> {
    match id {
        Some(id) => conn.execute("DELETE FROM history WHERE video_id = ?1", [id])?,
        None => conn.execute("DELETE FROM history", [])?,
    };
    Ok(())
}

pub fn later(conn: &Connection) -> rusqlite::Result<Vec<Video>> {
    let mut stmt = conn.prepare("SELECT data FROM later ORDER BY added DESC")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.filter_map(Result::ok).filter_map(from_json).collect())
}

pub fn later_set(conn: &Connection, v: &Video, saved: bool) -> rusqlite::Result<()> {
    if saved {
        conn.execute(
            "INSERT OR REPLACE INTO later (video_id, data, added) VALUES (?1, ?2, ?3)",
            params![v.id, to_json(v), now()],
        )?;
    } else {
        conn.execute("DELETE FROM later WHERE video_id = ?1", [&v.id])?;
    }
    Ok(())
}

pub fn is_later(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM later WHERE video_id = ?1", [id], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

// ---- downloads -----------------------------------------------------------

/// A video saved for offline watching, or waiting to be.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Download {
    pub video: Video,
    pub quality: u32,
    /// File names in the downloads folder: video and audio, or one file with both.
    pub files: Vec<String>,
    pub size: u64,
    pub done: bool,
    pub error: Option<String>,
}

pub fn download_add(conn: &Connection, v: &Video, quality: u32, auto: bool) -> rusqlite::Result<bool> {
    let added = conn.execute(
        "INSERT OR IGNORE INTO downloads (video_id, data, quality, added, auto) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![v.id, to_json(v), quality, now(), auto],
    )?;
    download_retry(conn, &v.id)?;
    // Asked for by hand, it needn't wait for Wi-Fi any more.
    if !auto {
        conn.execute("UPDATE downloads SET auto = 0 WHERE video_id = ?1", [&v.id])?;
    }
    Ok(added > 0)
}

/// Makes a failed download wait for another try.
pub fn download_retry(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE downloads SET error = NULL WHERE video_id = ?1 AND done = 0", [id])?;
    Ok(())
}

pub fn download_done(conn: &Connection, id: &str, files: &[String], size: u64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE downloads SET files = ?2, size = ?3, done = 1, error = NULL WHERE video_id = ?1",
        params![id, serde_json::to_string(files).unwrap_or_default(), size as i64],
    )?;
    Ok(())
}

pub fn download_failed(conn: &Connection, id: &str, error: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE downloads SET error = ?2 WHERE video_id = ?1", params![id, error])?;
    Ok(())
}

pub fn download_remove(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM downloads WHERE video_id = ?1", [id])?;
    Ok(())
}

/// Reads a `downloads` row selected as `data, quality, files, size, done, error`.
fn download_row(r: &rusqlite::Row) -> rusqlite::Result<Option<Download>> {
    let Some(video) = from_json(r.get(0)?) else { return Ok(None) };
    Ok(Some(Download {
        video,
        quality: r.get(1)?,
        files: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
        size: r.get::<_, i64>(3)? as u64,
        done: r.get(4)?,
        error: r.get(5)?,
    }))
}

pub fn downloads(conn: &Connection) -> rusqlite::Result<Vec<Download>> {
    let mut stmt = conn.prepare("SELECT data, quality, files, size, done, error FROM downloads ORDER BY added DESC")?;
    let rows = stmt.query_map([], download_row)?;
    Ok(rows.filter_map(Result::ok).flatten().collect())
}

pub fn download(conn: &Connection, id: &str) -> rusqlite::Result<Option<Download>> {
    conn.query_row("SELECT data, quality, files, size, done, error FROM downloads WHERE video_id = ?1", [id], download_row)
        .optional()
        .map(Option::flatten)
}

/// Ids still waiting to download, newest first, and whether "Download Watch
/// later" added them.
pub fn pending_downloads(conn: &Connection) -> rusqlite::Result<Vec<(String, bool)>> {
    let mut stmt = conn.prepare("SELECT video_id, auto FROM downloads WHERE done = 0 AND error IS NULL ORDER BY added DESC")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

// ---- searches --------------------------------------------------------------

/// Searches kept for recommendations.
const SEARCHES_KEPT: u32 = 50;

pub fn search_add(conn: &Connection, query: &str) -> rusqlite::Result<()> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO searches (query, at) VALUES (?1, ?2) ON CONFLICT (query) DO UPDATE SET at = excluded.at",
        params![query, now()],
    )?;
    conn.execute(
        "DELETE FROM searches WHERE query NOT IN (SELECT query FROM searches ORDER BY at DESC LIMIT ?1)",
        [SEARCHES_KEPT],
    )?;
    Ok(())
}

/// The latest searches, newest first.
pub fn searches(conn: &Connection, limit: u32) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT query FROM searches ORDER BY at DESC LIMIT ?1")?;
    let rows = stmt.query_map([limit], |r| r.get(0))?;
    rows.collect()
}

pub fn search_remove(conn: &Connection, query: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM searches WHERE query = ?1", [query])?;
    Ok(())
}

pub fn searches_clear(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM searches", [])?;
    Ok(())
}

// ---- not interested ------------------------------------------------------

/// A video or channel kept out of For you, topics and autoplay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hidden {
    /// A video id, or a channel id ("UC…").
    pub id: String,
    /// "video" or "channel".
    pub kind: String,
    /// The video's title or the channel's name, for Settings to list.
    pub name: String,
}

pub fn hide(conn: &Connection, h: &Hidden) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO hidden (id, kind, name, added) VALUES (?1, ?2, ?3, ?4)",
        params![h.id, h.kind, h.name, now()],
    )?;
    Ok(())
}

pub fn unhide(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM hidden WHERE id = ?1", [id])?;
    Ok(())
}

/// Newest first.
pub fn hidden(conn: &Connection) -> rusqlite::Result<Vec<Hidden>> {
    let mut stmt = conn.prepare("SELECT id, kind, name FROM hidden ORDER BY added DESC")?;
    let rows = stmt.query_map([], |r| Ok(Hidden { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)? }))?;
    rows.collect()
}

// ---- saved playlists -----------------------------------------------------

pub fn saved_playlists(conn: &Connection) -> rusqlite::Result<Vec<Playlist>> {
    let mut stmt = conn.prepare("SELECT data FROM saved_playlists ORDER BY added DESC")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.filter_map(Result::ok).filter_map(|s| serde_json::from_str(&s).ok()).collect())
}

pub fn playlist_save(conn: &Connection, p: &Playlist, saved: bool) -> rusqlite::Result<()> {
    if saved {
        conn.execute(
            "INSERT OR REPLACE INTO saved_playlists (playlist_id, data, added) VALUES (?1, ?2, ?3)",
            params![p.id, serde_json::to_string(p).unwrap_or_default(), now()],
        )?;
    } else {
        conn.execute("DELETE FROM saved_playlists WHERE playlist_id = ?1", [&p.id])?;
    }
    Ok(())
}

pub fn is_playlist_saved(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM saved_playlists WHERE playlist_id = ?1", [id], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

// ---- your own playlists --------------------------------------------------

/// A playlist you made in Vista.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MyPlaylist {
    pub id: i64,
    pub name: String,
    pub count: i64,
    /// The first video's thumbnail.
    pub thumbnail: Option<String>,
    /// Whether the video asked about is in it (see [`my_playlists`]).
    pub has: bool,
}

/// Longest name kept, in characters.
const PLAYLIST_NAME_MAX: usize = 100;

fn playlist_name(name: &str) -> Result<String, String> {
    let name: String = name.trim().chars().take(PLAYLIST_NAME_MAX).collect();
    if name.is_empty() {
        return Err("Give the playlist a name.".into());
    }
    Ok(name)
}

/// Newest first. With `video_id`, `has` says which ones hold that video.
pub fn my_playlists(conn: &Connection, video_id: Option<&str>) -> rusqlite::Result<Vec<MyPlaylist>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.name,
            (SELECT count(*) FROM my_playlist_videos v WHERE v.playlist_id = p.id),
            (SELECT data FROM my_playlist_videos v WHERE v.playlist_id = p.id ORDER BY added, rowid LIMIT 1),
            EXISTS (SELECT 1 FROM my_playlist_videos v WHERE v.playlist_id = p.id AND v.video_id = ?1)
         FROM my_playlists p ORDER BY p.created DESC, p.id DESC",
    )?;
    let rows = stmt.query_map([video_id], |r| {
        Ok(MyPlaylist {
            id: r.get(0)?,
            name: r.get(1)?,
            count: r.get(2)?,
            thumbnail: r.get::<_, Option<String>>(3)?.and_then(from_json).map(|v| v.thumbnail),
            has: r.get(4)?,
        })
    })?;
    rows.collect()
}

/// The playlist and its videos, in the order they were added.
pub fn my_playlist(conn: &Connection, id: i64) -> rusqlite::Result<Option<(MyPlaylist, Vec<Video>)>> {
    let Some(p) = my_playlists(conn, None)?.into_iter().find(|p| p.id == id) else {
        return Ok(None);
    };
    let mut stmt = conn.prepare("SELECT data FROM my_playlist_videos WHERE playlist_id = ?1 ORDER BY added, rowid")?;
    let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?;
    let videos = rows.filter_map(Result::ok).filter_map(from_json).collect();
    Ok(Some((p, videos)))
}

/// Makes a playlist and returns its id.
pub fn my_playlist_create(conn: &Connection, name: &str) -> Result<i64, String> {
    let name = playlist_name(name)?;
    conn.execute("INSERT INTO my_playlists (name, created) VALUES (?1, ?2)", params![name, now()])
        .map_err(|e| e.to_string())?;
    Ok(conn.last_insert_rowid())
}

pub fn my_playlist_rename(conn: &Connection, id: i64, name: &str) -> Result<(), String> {
    let name = playlist_name(name)?;
    conn.execute("UPDATE my_playlists SET name = ?1 WHERE id = ?2", params![name, id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Deletes the playlist and its list of videos (not the videos' downloads).
pub fn my_playlist_delete(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM my_playlists WHERE id = ?1", [id])?;
    Ok(())
}

/// Adds `v` to the end of the playlist, or takes it out. Adding one that's
/// already in keeps its place.
pub fn my_playlist_set(conn: &Connection, id: i64, v: &Video, added: bool) -> rusqlite::Result<()> {
    if added {
        conn.execute(
            "INSERT OR IGNORE INTO my_playlist_videos (playlist_id, video_id, data, added) VALUES (?1, ?2, ?3, ?4)",
            params![id, v.id, to_json(v), now()],
        )?;
    } else {
        conn.execute("DELETE FROM my_playlist_videos WHERE playlist_id = ?1 AND video_id = ?2", params![id, v.id])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, channel_id: &str, published: i64) -> Video {
        Video {
            id: id.into(),
            title: format!("Video {id}"),
            channel_id: Some(channel_id.into()),
            published_at: Some(published),
            ..Default::default()
        }
    }

    fn channel(id: &str, name: &str) -> Channel {
        Channel { id: id.into(), name: name.into(), avatar: Some(format!("https://yt3.ggpht.com/{id}")), ..Default::default() }
    }

    #[test]
    fn feed_follows_subscriptions() {
        let mut conn = open(Path::new(":memory:")).unwrap();
        subscribe(&conn, &channel("UCa", "Alpha")).unwrap();
        subscribe(&conn, &channel("UCb", "beta")).unwrap();
        let t = now();
        let entries = vec![
            Entry { video: video("v1", "UCa", t - 100), short: false },
            Entry { video: video("v2", "UCb", t - 50), short: true },
            Entry { video: video("v3", "UCb", t - 10), short: false },
            Entry { video: video("old", "UCa", t - FEED_KEEP_SECS - 1), short: false },
        ];
        save_feed(&mut conn, &entries).unwrap();
        let ids = |vs: Vec<Video>| vs.into_iter().map(|v| v.id).collect::<Vec<_>>();
        assert_eq!(ids(feed(&conn, true, 10).unwrap()), ["v3", "v2", "v1"]);
        assert_eq!(ids(feed(&conn, false, 10).unwrap()), ["v3", "v1"]);
        assert_eq!(feed(&conn, false, 10).unwrap()[0].avatar.as_deref(), Some("https://yt3.ggpht.com/UCb"));
        unsubscribe(&conn, "UCb").unwrap();
        assert_eq!(ids(feed(&conn, true, 10).unwrap()), ["v1"]);
        let names: Vec<_> = subscriptions(&conn).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["Alpha"]);
    }

    #[test]
    fn imports_keep_existing_channels() {
        let mut conn = open(Path::new(":memory:")).unwrap();
        subscribe(&conn, &channel("UCa", "Alpha")).unwrap();
        let imported = [Channel { id: "UCa".into(), name: "Old name".into(), ..Default::default() }, Channel { id: "UCz".into(), name: "Zed".into(), ..Default::default() }];
        assert_eq!(import_subscriptions(&mut conn, &imported).unwrap(), 1);
        assert_eq!(incomplete_subscriptions(&conn).unwrap(), ["UCz"]);
        assert_eq!(subscriptions(&conn).unwrap()[0].name, "Alpha");
        // Filling in the avatar keeps the channel and completes it.
        subscribe(&conn, &channel("UCz", "Zed")).unwrap();
        assert!(incomplete_subscriptions(&conn).unwrap().is_empty());
    }

    #[test]
    fn remembers_progress_and_later() {
        let conn = open(Path::new(":memory:")).unwrap();
        let v = video("abc", "UCa", 0);
        history_add(&conn, &v).unwrap();
        history_progress(&conn, "abc", 42.5, Some(600.0)).unwrap();
        let h = history(&conn, 10).unwrap();
        assert_eq!((h[0].position, h[0].duration), (42.5, Some(600.0)));
        // Watching again keeps the place.
        history_add(&conn, &v).unwrap();
        assert_eq!(positions(&conn, &["abc".into(), "nope".into()]).unwrap(), [("abc".to_string(), 42.5, Some(600.0))]);
        history_remove(&conn, None).unwrap();
        assert!(history(&conn, 10).unwrap().is_empty());

        later_set(&conn, &v, true).unwrap();
        assert!(is_later(&conn, "abc").unwrap());
        assert_eq!(later(&conn).unwrap().len(), 1);
        later_set(&conn, &v, false).unwrap();
        assert!(!is_later(&conn, "abc").unwrap());
    }

    #[test]
    fn keeps_downloads_and_playlists() {
        let conn = open(Path::new(":memory:")).unwrap();
        let v = video("abc", "UCa", 0);
        assert!(download_add(&conn, &v, 720, false).unwrap());
        assert!(!download_add(&conn, &v, 720, false).unwrap());
        download_failed(&conn, "abc", "no network").unwrap();
        assert_eq!(download(&conn, "abc").unwrap().unwrap().error.as_deref(), Some("no network"));
        // Asking again clears the error.
        download_add(&conn, &v, 720, false).unwrap();
        assert!(download(&conn, "abc").unwrap().unwrap().error.is_none());
        download_done(&conn, "abc", &["abc.video.mp4".into(), "abc.audio.m4a".into()], 1234).unwrap();
        let d = download(&conn, "abc").unwrap().unwrap();
        assert!(d.done && d.size == 1234 && d.files.len() == 2);
        download_remove(&conn, "abc").unwrap();
        assert!(downloads(&conn).unwrap().is_empty());

        let p = Playlist { id: "PLx".into(), title: "Rain".into(), ..Default::default() };
        playlist_save(&conn, &p, true).unwrap();
        assert!(is_playlist_saved(&conn, "PLx").unwrap());
        assert_eq!(saved_playlists(&conn).unwrap(), std::slice::from_ref(&p));
        playlist_save(&conn, &p, false).unwrap();
        assert!(saved_playlists(&conn).unwrap().is_empty());
    }

    #[test]
    fn keeps_your_own_playlists() {
        let conn = open(Path::new(":memory:")).unwrap();
        assert!(my_playlist_create(&conn, "   ").is_err());
        let walks = my_playlist_create(&conn, "  Walks ").unwrap();
        let rain = my_playlist_create(&conn, "Rain").unwrap();
        let (a, b) = (video("a", "UCa", 0), video("b", "UCa", 0));
        my_playlist_set(&conn, walks, &b, true).unwrap();
        my_playlist_set(&conn, walks, &a, true).unwrap();
        // Adding it again keeps its place.
        my_playlist_set(&conn, walks, &b, true).unwrap();
        let (p, videos) = my_playlist(&conn, walks).unwrap().unwrap();
        assert_eq!((p.name.as_str(), p.count), ("Walks", 2));
        assert_eq!(videos.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        let lists = my_playlists(&conn, Some("a")).unwrap();
        assert_eq!(lists.iter().map(|p| (p.id, p.has)).collect::<Vec<_>>(), [(rain, false), (walks, true)]);

        my_playlist_rename(&conn, walks, "Long walks").unwrap();
        my_playlist_set(&conn, walks, &b, false).unwrap();
        assert_eq!(my_playlist(&conn, walks).unwrap().unwrap().0.name, "Long walks");
        assert_eq!(my_playlist(&conn, walks).unwrap().unwrap().1, [a]);
        my_playlist_delete(&conn, walks).unwrap();
        assert!(my_playlist(&conn, walks).unwrap().is_none());
        let left: i64 = conn.query_row("SELECT count(*) FROM my_playlist_videos", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn remembers_searches() {
        let conn = open(Path::new(":memory:")).unwrap();
        search_add(&conn, "cats").unwrap();
        search_add(&conn, "  ").unwrap();
        search_add(&conn, "dogs").unwrap();
        // Searching again (any case) moves it to the front instead of repeating it.
        conn.execute("UPDATE searches SET at = at - 10", []).unwrap();
        search_add(&conn, "Cats").unwrap();
        assert_eq!(searches(&conn, 10).unwrap(), ["cats", "dogs"]);
        search_remove(&conn, "dogs").unwrap();
        assert_eq!(searches(&conn, 10).unwrap(), ["cats"]);
        for i in 0..SEARCHES_KEPT + 5 {
            search_add(&conn, &format!("q{i}")).unwrap();
        }
        assert_eq!(searches(&conn, 1000).unwrap().len(), SEARCHES_KEPT as usize);
        searches_clear(&conn).unwrap();
        assert!(searches(&conn, 10).unwrap().is_empty());
    }

    #[test]
    fn finds_one_download() {
        let conn = open(Path::new(":memory:")).unwrap();
        for id in ["a", "b", "c"] {
            download_add(&conn, &video(id, "UCa", 0), 720, false).unwrap();
        }
        download_done(&conn, "a", &["a.mp4".into()], 10).unwrap();
        download_failed(&conn, "c", "nope").unwrap();
        let b = download(&conn, "b").unwrap().unwrap();
        assert_eq!((b.video.id.as_str(), b.quality, b.done), ("b", 720, false));
        let a = download(&conn, "a").unwrap().unwrap();
        assert_eq!((a.files, a.size, a.done), (vec!["a.mp4".to_string()], 10, true));
        assert_eq!(download(&conn, "c").unwrap().unwrap().error.as_deref(), Some("nope"));
        assert!(download(&conn, "zzz").unwrap().is_none());
        assert_eq!(pending_downloads(&conn).unwrap(), [("b".to_string(), false)]);
        assert_eq!(downloads(&conn).unwrap().len(), 3);
        // A failed one can wait for another try; a finished one stays finished.
        download_retry(&conn, "a").unwrap();
        download_retry(&conn, "c").unwrap();
        assert_eq!(pending_downloads(&conn).unwrap().len(), 2);
        assert!(download(&conn, "a").unwrap().unwrap().done);
    }

    #[test]
    fn automatic_downloads_stay_automatic_until_asked_for() {
        let conn = open(Path::new(":memory:")).unwrap();
        let v = video("a", "UCa", 0);
        let auto = |conn: &Connection| pending_downloads(conn).unwrap()[0].1;
        download_add(&conn, &v, 720, true).unwrap();
        assert!(auto(&conn));
        download_add(&conn, &v, 720, false).unwrap();
        assert!(!auto(&conn));
        download_add(&conn, &v, 720, true).unwrap();
        assert!(!auto(&conn));
    }

    #[test]
    fn older_downloads_learn_which_were_automatic() {
        let path = std::env::temp_dir().join(format!("vista-old-downloads-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = open(&path).unwrap();
        for id in ["saved", "asked"] {
            download_add(&conn, &video(id, "UCa", 0), 720, false).unwrap();
        }
        later_set(&conn, &video("saved", "UCa", 0), true).unwrap();
        conn.execute_batch("ALTER TABLE downloads DROP COLUMN auto").unwrap();
        drop(conn);
        for _ in 0..2 {
            let mut pending = pending_downloads(&open(&path).unwrap()).unwrap();
            pending.sort();
            assert_eq!(pending, [("asked".to_string(), false), ("saved".to_string(), true)]);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn knows_everything_watched() {
        let conn = open(Path::new(":memory:")).unwrap();
        for n in 0..600 {
            history_add(&conn, &video(&format!("v{n}"), "UCa", 0)).unwrap();
        }
        let watched = watched_ids(&conn).unwrap();
        assert!(watched.len() == 600 && watched.contains("v0") && watched.contains("v599"));
    }
}
