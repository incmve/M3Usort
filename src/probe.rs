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
//! A read makes Jellyfin open the stream ~3 times in a row; a provider can count
//! those as extra connections and drop a stream someone is watching (seen with
//! 1 of 2 in use). So reads only happen when nothing plays at all, for 10
//! minutes in a row: no Jellyfin session playing, no Live TV stream here, and
//! the provider (asked fresh before every read; it also sees streams that don't
//! go through M3Usort) reports 0 in use. Up to 10 a minute, 5 s apart.

use std::collections::{HashMap, HashSet};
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
const PROVIDER_MAX_AGE: i64 = 60;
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
    // .strm files Jellyfin is known to have tracks for (read by us, or by a play):
    // the Jellyfin page hides "Read tracks" for these.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS probe_done (
            folder TEXT NOT NULL, file TEXT NOT NULL, PRIMARY KEY (folder, file))",
    )
    .execute(db)
    .await?;
    let _ = DB.set(db.clone());
    Ok(())
}

async fn mark_done(db: &SqlitePool, folder: &str, file: &str) {
    let _ = sqlx::query("INSERT OR IGNORE INTO probe_done (folder, file) VALUES (?, ?)")
        .bind(folder)
        .bind(file)
        .execute(db)
        .await;
}

/// (folder, file) of every .strm known to have tracks.
pub async fn known(db: &SqlitePool) -> HashSet<(String, String)> {
    sqlx::query_as("SELECT folder, file FROM probe_done")
        .fetch_all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

pub async fn enabled(db: &SqlitePool) -> bool {
    s::get(db, ENABLED).await.ok().flatten().as_deref() == Some("1")
}

/// A .strm M3Usort just wrote ("Added" / "Put back"): probe it once Jellyfin
/// has it. Fire and forget; only queued when probing is on.
pub fn enqueue_new(folder: &str, file: &str) {
    let Some(db) = DB.get().cloned() else { return };
    let (folder, file) = (folder.to_string(), file.to_string());
    tokio::spawn(async move {
        // A new file: whatever Jellyfin knew is gone with the old item.
        let _ = sqlx::query("DELETE FROM probe_done WHERE folder = ? AND file = ?")
            .bind(&folder)
            .bind(&file)
            .execute(&db)
            .await;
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

/// Automatic part switched off: forget the new and existing items still waiting,
/// but keep the unreadable ones, so switching on again doesn't retry them.
pub async fn clear_auto(db: &SqlitePool) {
    let _ = sqlx::query("DELETE FROM probe_queue WHERE priority IN (0, 1) AND tries < ?")
        .bind(MAX_TRIES)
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
pub(crate) fn key_of(path: &str) -> Option<(String, String)> {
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

/// The provider's own count, asked now; None when it doesn't answer.
async fn provider_in_use(st: &AppState) -> Option<i64> {
    if let Err(e) = crate::account::check(st).await {
        tracing::debug!("probe: provider count not read: {e:#}");
        return None;
    }
    let a = crate::account::load(&st.db).await?;
    if !a.error.is_empty() || now_secs() - a.checked > PROVIDER_MAX_AGE {
        return None;
    }
    a.active_cons.trim().parse().ok()
}

/// When a connection became free (unix), 0 = not free.
static FREE_SINCE: AtomicI64 = AtomicI64::new(0);

/// Given streams playing, when the last one stopped and now:
/// (may read, new quiet-since).
fn quiet_rule(in_use: i64, free_since: i64, now: i64) -> (bool, i64) {
    if in_use > 0 {
        (false, 0)
    } else if free_since == 0 {
        (false, now)
    } else {
        (now - free_since >= QUIET_SECS, free_since)
    }
}

/// Nothing has played for 10 minutes in a row, and the provider agrees now.
async fn connection_free(st: &AppState, c: &Conn) -> bool {
    let Some(ours) = ours_in_use(st, c).await else {
        FREE_SINCE.store(0, SeqCst);
        return false;
    };
    let (ok, since) = quiet_rule(ours, FREE_SINCE.load(SeqCst), now_secs());
    FREE_SINCE.store(since, SeqCst);
    ok && provider_idle(st).await
}

/// The provider reports nothing in use (unknown counts as busy). A stream it
/// sees restarts the 10 minutes.
async fn provider_idle(st: &AppState) -> bool {
    let idle = provider_in_use(st).await == Some(0);
    if !idle {
        FREE_SINCE.store(0, SeqCst);
    }
    idle
}

/// Before each next read of a batch: still nothing playing anywhere.
async fn still_free(st: &AppState, c: &Conn) -> bool {
    if ours_in_use(st, c).await != Some(0) {
        FREE_SINCE.store(0, SeqCst);
        return false;
    }
    provider_idle(st).await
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
            mark_done(&st.db, &r.0, &r.1).await;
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
    fill_existing_daily(st, auto_on).await;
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
                Some(_) => {
                    drop_row(&st.db, &r.0, &r.1).await; // it knows the tracks already
                    mark_done(&st.db, &r.0, &r.1).await;
                    continue;
                }
                None => {
                    drop_row(&st.db, &r.0, &r.1).await; // gone from Jellyfin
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
                mark_done(&st.db, &r.0, &r.1).await;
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
/// Also when off: then it only records which items already have tracks.
async fn fill_existing_daily(st: &AppState, queue: bool) {
    static LAST_FILL: AtomicI64 = AtomicI64::new(0);
    let now = now_secs();
    if now - LAST_FILL.load(SeqCst) < FILL_EVERY_SECS {
        return;
    }
    if conn(st).await.is_none() {
        return; // try again once Jellyfin is set up
    }
    LAST_FILL.store(now, SeqCst);
    match fill_existing(st, queue).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("Read tracks: {n} existing item(s) added to the list"),
        Err(e) => tracing::warn!("Read tracks: existing items not collected: {e}"),
    }
}

/// Every .strm movie/episode in Jellyfin from M3Usort's library: with tracks it
/// is recorded as known, without (and `queue`) it goes on the list behind new
/// items. Returns how many were added to the list.
async fn fill_existing(st: &AppState, queue: bool) -> Result<usize, String> {
    let Some(c) = conn(st).await else {
        return Ok(0); // Jellyfin not set up
    };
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
        if !ours.contains(&folder) {
            continue;
        }
        if has_tracks(&it) {
            mark_done(&st.db, &folder, &file).await;
            continue;
        }
        if !queue {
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
        match fill_existing(&st, true).await {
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
            mark_done(&st.db, &folder, &file).await;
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
                format!("{what} on the list. Read once nothing has been playing for 10 minutes.");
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
        // Something playing: not now, timer reset.
        assert_eq!(quiet_rule(1, 500, 1000), (false, 0));
        // Nothing playing: quiet from now on, but not yet 10 minutes.
        assert_eq!(quiet_rule(0, 0, 1000), (false, 1000));
        assert_eq!(quiet_rule(0, 1000, 1599), (false, 1000));
        assert_eq!(quiet_rule(0, 1000, 1600), (true, 1000));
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
            "12 episodes on the list. Read once nothing has been playing for 10 minutes. 3 already had their tracks."
        );
        assert_eq!(
            read_message(false, 0, 1),
            "Nothing to do: Jellyfin already has this movie's tracks."
        );
        assert_eq!(read_message(true, 0, 0), "Nothing to read: no .strm files.");
    }
}
