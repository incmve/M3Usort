//! Let Jellyfin read the tracks (video, audio, subtitles) of .strm items.
//!
//! Jellyfin never looks inside a .strm file during a library scan; it only learns
//! the audio and subtitle tracks the first time someone presses play. Some
//! players (Chromecast with Google TV) then start without subtitles. Calling
//! `POST /Items/{id}/PlaybackInfo` makes Jellyfin read the stream and store the
//! tracks without anyone watching (checked in Jellyfin's MediaSourceManager:
//! .strm items always get a refresh with EnableRemoteContentProbe).
//!
//! Three ways onto the waiting list, read in this order:
//! - "Read tracks" on the Jellyfin page: one movie or all episodes of one show,
//!   also when the automatic part is off (priority 2);
//! - automatic (setting `jellyfin_probe`, off by default): every .strm M3Usort
//!   adds or puts back, read once Jellyfin has it (priority 0);
//! - automatic, existing items: every M3Usort .strm in Jellyfin without tracks,
//!   collected when switched on and once a day (priority 1), 5 a minute. Items
//!   that fail 3 times stay on the list as unreadable for 30 days.
//!
//! Every read briefly uses a provider connection, so a read only starts when a
//! connection has been free for 10 minutes in a row (switching episodes doesn't
//! count as free). In use = the higher of what M3Usort sees (Jellyfin sessions
//! playing + Live TV streams here) and the provider's own fresh count; free =
//! in use + 1 <= the account's maximum. Then up to 10 a minute, 5 s apart.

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

/// Reads per scheduler tick (one tick a minute), 5 s apart.
const PER_TICK: usize = 10;
const PAUSE: Duration = Duration::from_secs(5);
/// A connection must have been free this long before a read starts.
const QUIET_SECS: i64 = 600;
/// Provider count older than this is not trusted.
const PROVIDER_MAX_AGE: i64 = 120;
/// Existing items per tick: 300 an hour, ~5,000 in about 17 hours.
const EXISTING_PER_TICK: usize = 5;
/// Existing items are collected again this often.
const FILL_EVERY_SECS: i64 = 86_400;
/// A failed existing item is left alone this long before trying again.
const UNREADABLE_SECS: i64 = 30 * 86_400;
const AUTO: i64 = 0;
const EXISTING: i64 = 1;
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
    // priority 0 = new item, 1 = existing item, 2 = "Read tracks" button (jf_id
    // known for 1 and 2). New items are looked up by folder/file once Jellyfin has them.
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

pub struct Status {
    pub new: i64,
    pub manual: i64,
    pub existing: i64,
    pub unreadable: i64,
    pub done: i64,
}

impl Status {
    /// "about 17 hours" of free-connection time for the existing items.
    pub fn eta(&self) -> String {
        let per_hour = (EXISTING_PER_TICK * 60) as i64;
        let hours = (self.existing + per_hour - 1) / per_hour;
        match hours {
            0 => String::new(),
            1 => "about 1 hour".into(),
            h => format!("about {h} hours"),
        }
    }
}

pub async fn status(db: &SqlitePool) -> Status {
    let row: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(priority = 0), 0), COALESCE(SUM(priority = 2), 0),
                COALESCE(SUM(priority = 1 AND tries < ?), 0), COALESCE(SUM(priority = 1 AND tries >= ?), 0)
         FROM probe_queue",
    )
    .bind(MAX_TRIES)
    .bind(MAX_TRIES)
    .fetch_one(db)
    .await
    .unwrap_or((0, 0, 0, 0));
    let done = s::get(db, DONE_COUNT)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Status {
        new: row.0,
        manual: row.1,
        existing: row.2,
        unreadable: row.3,
        done,
    }
}

/// Automatic part switched off: forget the new and existing items still waiting.
pub async fn clear_auto(db: &SqlitePool) {
    let _ = sqlx::query("DELETE FROM probe_queue WHERE priority IN (0, 1)")
        .execute(db)
        .await;
}

async fn count_done(db: &SqlitePool) {
    let done = status(db).await.done;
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

/// Streams M3Usort sees: Jellyfin sessions playing something + Live TV here.
/// None when Jellyfin can't tell (then nothing is read).
async fn ours_in_use(st: &AppState, c: &Conn) -> Option<i64> {
    let v = c
        .get_json(st, "/Sessions", &[("activeWithinSeconds", "960")])
        .await
        .ok()?;
    let playing = v.as_array().map_or(0, |a| {
        a.iter()
            .filter(|s| s.get("NowPlayingItem").is_some_and(|n| !n.is_null()))
            .count()
    });
    Some((playing + LIVE_STREAMS.load(SeqCst)) as i64)
}

/// Allowed connections; unknown counts as 1 (then only when nothing plays).
async fn max_connections(db: &SqlitePool) -> i64 {
    crate::account::connections(db)
        .await
        .1
        .filter(|m| *m > 0)
        .unwrap_or(1)
}

/// The provider's own count, asked fresh; None when the answer is missing or old.
async fn provider_in_use(st: &AppState) -> Option<i64> {
    crate::account::fresh(st).await;
    let a = crate::account::load(&st.db).await?;
    if !a.error.is_empty() || now_secs() - a.checked > PROVIDER_MAX_AGE {
        return None;
    }
    a.active_cons.trim().parse().ok()
}

/// When a connection became free (unix), 0 = not free.
static FREE_SINCE: AtomicI64 = AtomicI64::new(0);

/// Given connections in use, the maximum, when one became free and now:
/// (may read, new free-since).
fn quiet_rule(in_use: i64, max: i64, free_since: i64, now: i64) -> (bool, i64) {
    if in_use + 1 > max {
        (false, 0)
    } else if free_since == 0 {
        (false, now)
    } else {
        (now - free_since >= QUIET_SECS, free_since)
    }
}

/// A connection has been free for 10 minutes in a row (asks the provider last).
async fn connection_free(st: &AppState, c: &Conn) -> bool {
    let Some(ours) = ours_in_use(st, c).await else {
        FREE_SINCE.store(0, SeqCst);
        return false;
    };
    let max = max_connections(&st.db).await;
    let (ok, since) = quiet_rule(ours, max, FREE_SINCE.load(SeqCst), now_secs());
    FREE_SINCE.store(since, SeqCst);
    if !ok {
        return false;
    }
    let theirs = provider_in_use(st).await.unwrap_or(0);
    if ours.max(theirs) + 1 > max {
        FREE_SINCE.store(0, SeqCst);
        return false;
    }
    true
}

/// Between reads of one batch: still a free connection (M3Usort's own count).
async fn still_free(st: &AppState, c: &Conn) -> bool {
    let ok = match ours_in_use(st, c).await {
        Some(n) => n < max_connections(&st.db).await,
        None => false,
    };
    if !ok {
        FREE_SINCE.store(0, SeqCst);
    }
    ok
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
    if tries >= MAX_TRIES && r.2 == EXISTING {
        // Keep it (as unreadable) so the daily collection doesn't add it again.
        tracing::warn!(
            "Probe failed {tries}×, skipping for 30 days: {}/{}: {why}",
            r.0,
            r.1
        );
        let _ = sqlx::query(
            "UPDATE probe_queue SET tries = ?, next_try = ? WHERE folder = ? AND file = ?",
        )
        .bind(tries)
        .bind(now_secs() + UNREADABLE_SECS)
        .bind(&r.0)
        .bind(&r.1)
        .execute(db)
        .await;
    } else if tries >= MAX_TRIES {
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

async fn read(st: &AppState, c: &Conn, user: &str, r: &Row, id: &str) {
    match probe_one(st, c, user, id).await {
        Ok(after) => {
            tracing::info!("Probed: {}/{} ({})", r.0, r.1, tracks_text(&after));
            drop_row(&st.db, &r.0, &r.1).await;
            count_done(&st.db).await;
        }
        Err(e) => failed(&st.db, r, &e).await,
    }
}

/// Scheduler hook (every minute).
pub async fn tick(st: &AppState) {
    static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_one) = BUSY.try_lock() else { return };
    let auto_on = enabled(&st.db).await;
    let now = now_secs();
    if auto_on {
        fill_existing_daily(st).await;
    }
    // "Read tracks" items first, then new, then existing (those two only while on).
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT folder, file, priority, jf_id, added_at, tries FROM probe_queue
         WHERE next_try <= ? AND (priority = 2 OR ?)
         ORDER BY CASE priority WHEN 2 THEN 0 WHEN 0 THEN 1 ELSE 2 END, added_at LIMIT 200",
    )
    .bind(now)
    .bind(auto_on)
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
    if !connection_free(st, &c).await {
        return;
    }

    // Automatic items are found by folder/file among Jellyfin's recent items.
    let auto: Vec<&Row> = rows.iter().filter(|r| r.2 == AUTO).collect();
    let found = if auto.is_empty() {
        HashMap::new()
    } else {
        let oldest = auto.iter().map(|r| r.4).min().unwrap_or(now);
        match recent_items(st, &c, &user, oldest).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("probe: Jellyfin items not read: {e}");
                HashMap::new()
            }
        }
    };

    let (mut done, mut existing) = (0, 0);
    for r in &rows {
        if done >= PER_TICK {
            break;
        }
        if r.2 == EXISTING {
            if existing >= EXISTING_PER_TICK {
                break; // existing items come last
            }
            existing += 1;
        }
        let id = if r.2 != AUTO {
            let Some(id) = r.3.clone() else {
                drop_row(&st.db, &r.0, &r.1).await;
                continue;
            };
            match item(st, &c, &user, &id).await {
                Some(it) if !has_tracks(&it) => id,
                // gone from Jellyfin, or it knows the tracks already
                _ => {
                    drop_row(&st.db, &r.0, &r.1).await;
                    continue;
                }
            }
        } else {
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
            text(it, "Id")
        };
        if done > 0 {
            tokio::time::sleep(PAUSE).await;
            if !still_free(st, &c).await {
                return;
            }
        }
        done += 1;
        read(st, &c, &user, r, &id).await;
    }
}

/// Collect existing items when switched on (first tick) and once a day after.
async fn fill_existing_daily(st: &AppState) {
    static LAST_FILL: AtomicI64 = AtomicI64::new(0);
    let now = now_secs();
    if now - LAST_FILL.load(SeqCst) < FILL_EVERY_SECS {
        return;
    }
    LAST_FILL.store(now, SeqCst);
    match fill_existing(st).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("Read tracks: {n} existing item(s) added to the list"),
        Err(e) => tracing::warn!("Read tracks: existing items not collected: {e}"),
    }
}

/// Every .strm movie/episode in Jellyfin from M3Usort's library without tracks
/// goes on the list (behind new items). Returns how many were added.
async fn fill_existing(st: &AppState) -> Result<usize, String> {
    let c = conn(st).await.ok_or("Jellyfin is not set up")?;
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
    let ours: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT folder FROM library_movies UNION SELECT folder FROM library_series",
    )
    .fetch_all(&st.db)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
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

/// Switched on: collect the existing items right away (not at the next tick).
pub fn start_fill(st: &AppState) {
    let st = st.clone();
    tokio::spawn(async move {
        match fill_existing(&st).await {
            Ok(n) => tracing::info!("Read tracks: {n} existing item(s) added to the list"),
            Err(e) => tracing::warn!("Read tracks: existing items not collected: {e}"),
        }
    });
}

/// "Read tracks" on the Jellyfin page: a movie, or every episode of a show, goes
/// on the list (also when the automatic part is off). Returns a message.
pub async fn add_item(st: &AppState, id: &str) -> Result<String, String> {
    let c = conn(st)
        .await
        .ok_or("Jellyfin is not set up (Admin → Settings → Jellyfin).")?;
    let user = admin_user(st, &c).await.ok_or("Jellyfin has no users")?;
    let it = item(st, &c, &user, id)
        .await
        .ok_or("Jellyfin doesn't have this item (any more)")?;
    let series = text(&it, "Type") == "Series";
    let items = if series {
        c.items(
            st,
            &[
                ("ParentId", id),
                ("IncludeItemTypes", "Episode"),
                ("userId", user.as_str()),
                ("Fields", "Path,MediaStreams"),
                ("EnableImages", "false"),
            ],
        )
        .await?
    } else {
        vec![it]
    };
    let now = now_secs();
    let (mut queued, mut known) = (0, 0);
    for i in &items {
        let Some((folder, file)) = key_of(&text(i, "Path")) else {
            continue; // not a .strm
        };
        if has_tracks(i) {
            known += 1;
            continue;
        }
        sqlx::query(
            "INSERT INTO probe_queue (folder, file, priority, jf_id, added_at) VALUES (?, ?, 2, ?, ?)
             ON CONFLICT(folder, file) DO UPDATE SET priority = 2, jf_id = excluded.jf_id, tries = 0, next_try = 0",
        )
        .bind(&folder)
        .bind(&file)
        .bind(text(i, "Id"))
        .bind(now)
        .execute(&st.db)
        .await
        .map_err(|e| e.to_string())?;
        queued += 1;
    }
    Ok(read_message(series, queued, known))
}

fn read_message(series: bool, queued: usize, known: usize) -> String {
    match (queued, known) {
        (0, 0) => "Nothing to read: no .strm files.".into(),
        (0, k) if series => format!("Nothing to do: all {k} episodes already have their tracks."),
        (0, _) => "Nothing to do: Jellyfin already has this movie's tracks.".into(),
        (q, k) => {
            let what = match (series, q) {
                (true, 1) => "1 episode".to_string(),
                (true, n) => format!("{n} episodes"),
                (false, _) => "This movie".to_string(),
            };
            let mut m =
                format!("{what} on the list. Read once a connection has been free for 10 minutes.");
            if k > 0 {
                m.push_str(&format!(" {k} already had their tracks."));
            }
            m
        }
    }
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

    #[test]
    fn reads_only_after_ten_quiet_minutes() {
        // 2 of 2 in use: not free, timer reset.
        assert_eq!(quiet_rule(2, 2, 500, 1000), (false, 0));
        // 1 of 2: free from now on, but not yet 10 minutes.
        assert_eq!(quiet_rule(1, 2, 0, 1000), (false, 1000));
        assert_eq!(quiet_rule(0, 2, 1000, 1599), (false, 1000));
        assert_eq!(quiet_rule(1, 2, 1000, 1600), (true, 1000));
        // Unknown maximum counts as 1: only when nothing plays.
        assert_eq!(quiet_rule(1, 1, 1000, 9999), (false, 0));
    }

    #[test]
    fn eta_for_existing_items() {
        let st = |existing| Status {
            new: 0,
            manual: 0,
            existing,
            unreadable: 0,
            done: 0,
        };
        assert_eq!(st(0).eta(), "");
        assert_eq!(st(250).eta(), "about 1 hour");
        assert_eq!(st(5083).eta(), "about 17 hours");
    }

    #[test]
    fn button_messages() {
        assert_eq!(
            read_message(true, 12, 3),
            "12 episodes on the list. Read once a connection has been free for 10 minutes. 3 already had their tracks."
        );
        assert_eq!(
            read_message(false, 0, 1),
            "Nothing to do: Jellyfin already has this movie's tracks."
        );
        assert_eq!(read_message(true, 0, 0), "Nothing to read: no .strm files.");
    }
}
