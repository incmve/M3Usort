//! Let Jellyfin read the tracks (video, audio, subtitles) of new .strm items.
//!
//! Jellyfin never looks inside a .strm file during a library scan; it only learns
//! the audio and subtitle tracks the first time someone presses play. Some
//! players (Chromecast with Google TV) then start without subtitles. Calling
//! `POST /Items/{id}/PlaybackInfo` makes Jellyfin read the stream and store the
//! tracks without anyone watching (checked in Jellyfin's MediaSourceManager:
//! .strm items always get a refresh with EnableRemoteContentProbe).
//!
//! Off by default (setting `jellyfin_probe`). When on:
//! - every .strm M3Usort adds or puts back goes on a waiting list;
//! - once Jellyfin knows the item, it is probed unless Jellyfin already has its
//!   tracks; the result is checked, failures are tried again (3 times);
//! - "Probe existing items" adds the library's unprobed items once, behind new ones.
//!
//! Brakes, as every probe briefly uses a provider connection: one at a time,
//! 5 s apart, existing items at most 30 an hour, and never while someone is
//! watching (a Jellyfin session playing, or a Live TV stream in M3Usort).

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::catalog::now_secs;
use crate::integrations::as_text;
use crate::jellyfin::{Conn, conn};
use crate::settings as s;
use crate::web::AppState;

pub const ENABLED: &str = "jellyfin_probe";
const DONE_COUNT: &str = "jellyfin_probe_done";

/// New items per scheduler tick (one tick a minute), 5 s apart.
const NEW_PER_TICK: usize = 10;
const PAUSE: Duration = Duration::from_secs(5);
/// Existing items: at most one per 2 minutes (30 an hour).
const BACKLOG_EVERY_SECS: i64 = 120;
const MAX_TRIES: i64 = 3;
/// An item Jellyfin still doesn't have after this long is dropped.
const WAIT_DAYS: i64 = 7;
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);

/// Live TV streams M3Usort is passing through right now.
pub static LIVE_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// Counts a Live TV stream for as long as it lives.
pub struct LiveGuard;
impl LiveGuard {
    pub fn new() -> Self {
        LIVE_STREAMS.fetch_add(1, SeqCst);
        LiveGuard
    }
}
impl Drop for LiveGuard {
    fn drop(&mut self) {
        LIVE_STREAMS.fetch_sub(1, SeqCst);
    }
}

static DB: OnceLock<SqlitePool> = OnceLock::new();

pub async fn ensure_table(db: &SqlitePool) -> anyhow::Result<()> {
    // priority 0 = new item, 1 = existing (backlog). jf_id is known for backlog
    // items; new ones are looked up by folder/file once Jellyfin has them.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS probe_queue (
            folder TEXT NOT NULL, file TEXT NOT NULL,
            priority INTEGER NOT NULL DEFAULT 0, jf_id TEXT,
            added_at INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0,
            next_try INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (folder, file))",
    )
    .execute(db)
    .await?;
    let _ = DB.set(db.clone());
    Ok(())
}

pub async fn enabled(db: &SqlitePool) -> bool {
    s::get(db, ENABLED).await.ok().flatten().as_deref() == Some("1")
}

/// A .strm M3Usort just wrote ("Added" / "Put back"): probe it once Jellyfin
/// has it. Fire and forget; does nothing when probing is off.
pub fn enqueue_new(folder: &str, file: &str) {
    let Some(db) = DB.get().cloned() else { return };
    let (folder, file) = (folder.to_string(), file.to_string());
    tokio::spawn(async move {
        if !enabled(&db).await {
            return;
        }
        let _ = sqlx::query(
            "INSERT INTO probe_queue (folder, file, priority, added_at) VALUES (?, ?, 0, ?)
             ON CONFLICT(folder, file) DO UPDATE SET priority = 0, tries = 0, next_try = 0",
        )
        .bind(&folder)
        .bind(&file)
        .bind(now_secs())
        .execute(&db)
        .await;
    });
}

/// (waiting new, waiting existing, done in total)
pub async fn status(db: &SqlitePool) -> (i64, i64, i64) {
    let row: (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(priority = 0), 0), COALESCE(SUM(priority = 1), 0) FROM probe_queue",
    )
    .fetch_one(db)
    .await
    .unwrap_or((0, 0));
    let done = s::get(db, DONE_COUNT)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    (row.0, row.1, done)
}

pub async fn clear(db: &SqlitePool) {
    let _ = sqlx::query("DELETE FROM probe_queue").execute(db).await;
}

async fn count_done(db: &SqlitePool) {
    let (_, _, done) = status(db).await;
    let _ = s::set(db, DONE_COUNT, &(done + 1).to_string()).await;
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).map(as_text).unwrap_or_default()
}

/// (folder, file) of a Jellyfin path: ".../Omerta/Omerta S01E01.strm".
fn key_of(path: &str) -> Option<(String, String)> {
    let p = path.replace('\\', "/");
    let p = Path::new(&p);
    let file = p.file_name()?.to_string_lossy().to_string();
    let folder = p.parent()?.file_name()?.to_string_lossy().to_string();
    file.to_lowercase()
        .ends_with(".strm")
        .then_some((folder, file))
}

/// Jellyfin already knows the tracks when there is a video stream.
fn has_tracks(item: &Value) -> bool {
    item.get("MediaStreams")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|s| text(s, "Type") == "Video"))
}

/// "video, 2 audio, 3 subtitles"
fn tracks_text(item: &Value) -> String {
    let streams = item
        .get("MediaStreams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let n = |t: &str| streams.iter().filter(|s| text(s, "Type") == t).count();
    let mut parts = Vec::new();
    if n("Video") > 0 {
        parts.push("video".to_string());
    }
    parts.push(format!("{} audio", n("Audio")));
    let subs = n("Subtitle");
    parts.push(format!(
        "{subs} subtitle{}",
        if subs == 1 { "" } else { "s" }
    ));
    parts.join(", ")
}

async fn admin_user(st: &AppState, c: &Conn) -> Option<String> {
    let users = c.get_json(st, "/Users", &[]).await.ok()?;
    let arr = users.as_array()?;
    arr.iter()
        .find(|u| {
            u.get("Policy")
                .and_then(|p| p.get("IsAdministrator"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .or_else(|| arr.first())
        .map(|u| text(u, "Id"))
        .filter(|id| !id.is_empty())
}

/// Someone is watching: a Jellyfin session playing, or a Live TV stream here.
async fn someone_watching(st: &AppState, c: &Conn) -> bool {
    if LIVE_STREAMS.load(SeqCst) > 0 {
        return true;
    }
    match c
        .get_json(st, "/Sessions", &[("activeWithinSeconds", "960")])
        .await
    {
        Ok(v) => v.as_array().is_some_and(|a| {
            a.iter()
                .any(|s| s.get("NowPlayingItem").is_some_and(|n| !n.is_null()))
        }),
        Err(_) => true, // can't tell: don't risk it
    }
}

/// Jellyfin's movies and episodes made since `since` (unix), by (folder, file).
async fn recent_items(
    st: &AppState,
    c: &Conn,
    user: &str,
    since: i64,
) -> Result<HashMap<(String, String), Value>, String> {
    let since = jiff::Timestamp::from_second(since - 3600)
        .map(|t| t.to_string())
        .unwrap_or_default();
    let items = c
        .items(
            st,
            &[
                ("IncludeItemTypes", "Movie,Episode"),
                ("userId", user),
                ("Fields", "Path,MediaStreams"),
                ("MinDateCreated", since.as_str()),
                ("EnableImages", "false"),
            ],
        )
        .await?;
    Ok(items
        .into_iter()
        .filter_map(|i| key_of(&text(&i, "Path")).map(|k| (k, i)))
        .collect())
}

async fn item(st: &AppState, c: &Conn, user: &str, id: &str) -> Option<Value> {
    let v = c
        .get_json(
            st,
            "/Items",
            &[
                ("Ids", id),
                ("userId", user),
                ("Fields", "Path,MediaStreams"),
            ],
        )
        .await
        .ok()?;
    v.get("Items")?.as_array()?.first().cloned()
}

/// Ask Jellyfin to read the stream; true when it stored tracks.
async fn probe_one(st: &AppState, c: &Conn, user: &str, id: &str) -> Result<Value, String> {
    let resp = c
        .request(
            st,
            Method::POST,
            &format!("/Items/{id}/PlaybackInfo"),
            &[("userId", user)],
        )?
        .timeout(PROBE_TIMEOUT)
        .json(&json!({}))
        .send()
        .await
        .map_err(|e| format!("Jellyfin didn't answer: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Jellyfin answered HTTP {}", resp.status()));
    }
    let after = item(st, c, user, id)
        .await
        .ok_or("item gone from Jellyfin")?;
    if has_tracks(&after) {
        Ok(after)
    } else {
        Err("Jellyfin stored no tracks (stream unreachable or empty?)".into())
    }
}

/// (folder, file, priority, jf_id, added_at, tries)
type Row = (String, String, i64, Option<String>, i64, i64);

async fn drop_row(db: &SqlitePool, folder: &str, file: &str) {
    let _ = sqlx::query("DELETE FROM probe_queue WHERE folder = ? AND file = ?")
        .bind(folder)
        .bind(file)
        .execute(db)
        .await;
}

async fn failed(db: &SqlitePool, r: &Row, why: &str) {
    let tries = r.5 + 1;
    if tries >= MAX_TRIES {
        tracing::warn!("Probe failed {tries}×, giving up: {}/{}: {why}", r.0, r.1);
        drop_row(db, &r.0, &r.1).await;
    } else {
        tracing::info!(
            "Probe failed ({tries}/{MAX_TRIES}), trying later: {}/{}: {why}",
            r.0,
            r.1
        );
        let _ = sqlx::query(
            "UPDATE probe_queue SET tries = ?, next_try = ? WHERE folder = ? AND file = ?",
        )
        .bind(tries)
        .bind(now_secs() + 1800 * tries)
        .bind(&r.0)
        .bind(&r.1)
        .execute(db)
        .await;
    }
}

/// Scheduler hook (every minute).
pub async fn tick(st: &AppState) {
    static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static LAST_BACKLOG: AtomicI64 = AtomicI64::new(0);
    let Ok(_one) = BUSY.try_lock() else { return };
    if !enabled(&st.db).await {
        return;
    }
    let now = now_secs();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT folder, file, priority, jf_id, added_at, tries FROM probe_queue
         WHERE next_try <= ? ORDER BY priority, added_at LIMIT 200",
    )
    .bind(now)
    .fetch_all(&st.db)
    .await
    .unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    let Some(c) = conn(st).await else { return };
    let Some(user) = admin_user(st, &c).await else {
        return;
    };
    if someone_watching(st, &c).await {
        return;
    }

    // New items: look them up by folder/file among Jellyfin's recent items.
    let new: Vec<&Row> = rows.iter().filter(|r| r.2 == 0).collect();
    let mut probed = 0;
    if !new.is_empty() {
        let oldest = new.iter().map(|r| r.4).min().unwrap_or(now);
        let found = match recent_items(st, &c, &user, oldest).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("probe: Jellyfin items not read: {e}");
                return;
            }
        };
        for r in new {
            let Some(it) = found.get(&(r.0.clone(), r.1.clone())) else {
                if now - r.4 > WAIT_DAYS * 86_400 {
                    tracing::warn!(
                        "Probe: Jellyfin still doesn't have {}/{} after {WAIT_DAYS} days; no longer waiting",
                        r.0,
                        r.1
                    );
                    drop_row(&st.db, &r.0, &r.1).await;
                }
                continue; // not scanned by Jellyfin yet
            };
            if has_tracks(it) {
                drop_row(&st.db, &r.0, &r.1).await; // Jellyfin already knows them
                continue;
            }
            if probed >= NEW_PER_TICK {
                break;
            }
            if probed > 0 {
                tokio::time::sleep(PAUSE).await;
                if someone_watching(st, &c).await {
                    return;
                }
            }
            probed += 1;
            let id = text(it, "Id");
            match probe_one(st, &c, &user, &id).await {
                Ok(after) => {
                    tracing::info!("Probed: {}/{} ({})", r.0, r.1, tracks_text(&after));
                    drop_row(&st.db, &r.0, &r.1).await;
                    count_done(&st.db).await;
                }
                Err(e) => failed(&st.db, r, &e).await,
            }
        }
    }

    // Existing items: one at most every 2 minutes, only when no new one was probed.
    if probed > 0 || now - LAST_BACKLOG.load(SeqCst) < BACKLOG_EVERY_SECS {
        return;
    }
    let Some(r) = rows.iter().find(|r| r.2 == 1) else {
        return;
    };
    LAST_BACKLOG.store(now, SeqCst);
    let Some(id) = r.3.clone() else {
        drop_row(&st.db, &r.0, &r.1).await;
        return;
    };
    match item(st, &c, &user, &id).await {
        None => drop_row(&st.db, &r.0, &r.1).await, // gone from Jellyfin
        Some(it) if has_tracks(&it) => drop_row(&st.db, &r.0, &r.1).await,
        Some(_) => match probe_one(st, &c, &user, &id).await {
            Ok(after) => {
                tracing::info!("Probed: {}/{} ({})", r.0, r.1, tracks_text(&after));
                drop_row(&st.db, &r.0, &r.1).await;
                count_done(&st.db).await;
            }
            Err(e) => failed(&st.db, r, &e).await,
        },
    }
}

/// "Probe existing items": every .strm movie/episode in Jellyfin from M3Usort's
/// library without known tracks goes on the list (behind new items).
pub async fn add_backlog(st: &AppState) -> Result<usize, String> {
    let c = conn(st)
        .await
        .ok_or("Jellyfin is not set up (Admin → Settings → Jellyfin).")?;
    let user = admin_user(st, &c).await.ok_or("Jellyfin has no users")?;
    let items = c
        .items(
            st,
            &[
                ("IncludeItemTypes", "Movie,Episode"),
                ("userId", user.as_str()),
                ("Fields", "Path,MediaStreams"),
                ("EnableImages", "false"),
            ],
        )
        .await?;
    let mut ours: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT folder FROM library_movies UNION SELECT folder FROM library_series",
    )
    .fetch_all(&st.db)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
    ours.shrink_to_fit();
    let now = now_secs();
    let mut n = 0;
    for it in items {
        let Some((folder, file)) = key_of(&text(&it, "Path")) else {
            continue;
        };
        if !ours.contains(&folder) || has_tracks(&it) {
            continue;
        }
        let r = sqlx::query(
            "INSERT OR IGNORE INTO probe_queue (folder, file, priority, jf_id, added_at) VALUES (?, ?, 1, ?, ?)",
        )
        .bind(&folder)
        .bind(&file)
        .bind(text(&it, "Id"))
        .bind(now)
        .execute(&st.db)
        .await
        .map_err(|e| e.to_string())?;
        n += r.rows_affected() as usize;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_from_jellyfin_paths() {
        assert_eq!(
            key_of("/media/tv/Omerta/Omerta S01E01.strm"),
            Some(("Omerta".into(), "Omerta S01E01.strm".into()))
        );
        assert_eq!(
            key_of("D:\\Media\\Movies\\Elf (2003)\\Elf (2003).strm"),
            Some(("Elf (2003)".into(), "Elf (2003).strm".into()))
        );
        assert_eq!(key_of("/media/movies/Real/Real.mkv"), None);
    }

    #[test]
    fn tracks_are_described() {
        let v = json!({"MediaStreams": [{"Type": "Video"}, {"Type": "Audio"}, {"Type": "Audio"},
            {"Type": "Subtitle"}]});
        assert!(has_tracks(&v));
        assert_eq!(tracks_text(&v), "video, 2 audio, 1 subtitle");
        assert!(!has_tracks(&json!({"MediaStreams": []})));
    }
}
