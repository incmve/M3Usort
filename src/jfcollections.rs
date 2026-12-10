//! Jellyfin collections, managed by hand (admin only).
//!
//! Jellyfin stays the source: collections are read from and changed in Jellyfin
//! itself, so changes made in Jellyfin show up here too. M3Usort only remembers
//! which collections it created (only those can be deleted from here; Jellyfin's
//! own franchise collections like "Die Hard Collection" can't) and which movies
//! are waiting to be added: a movie just added to the library isn't in Jellyfin
//! until its next scan, so it is added as soon as Jellyfin has it.
//!
//! Jellyfin API: GET /Items?IncludeItemTypes=BoxSet, GET /Items?ParentId=<set>,
//! POST /Collections?Name=, POST|DELETE /Collections/{id}/Items?Ids=,
//! DELETE /Items/{id} (removes the collection, never the movies).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::Value;
use sqlx::SqlitePool;

use crate::catalog::now_secs;
use crate::integrations::as_text;
use crate::jellyfin::{Conn, conn};
use crate::web::AppState;

/// Collections are read again after this long, or right after a change.
const CACHE_SECS: i64 = 60;
/// A waiting movie that Jellyfin still doesn't know after this long is dropped.
const PENDING_DAYS: i64 = 7;
/// Waiting movies are looked up in Jellyfin at most this often.
const PENDING_EVERY_SECS: i64 = 120;

#[derive(Clone)]
pub struct Movie {
    pub id: String,
    pub name: String,
    pub year: Option<i64>,
}

#[derive(Clone)]
pub struct Collection {
    pub id: String,
    pub name: String,
    /// Made in M3Usort (may be deleted from here).
    pub mine: bool,
    pub movies: Vec<Movie>,
}

/// One waiting movie: (collection id, collection name, folder, stream id).
pub type Pending = (String, String, String, i64);

pub async fn ensure_tables(db: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS jf_collections_mine (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL)",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS jf_collection_pending (
            coll_id TEXT NOT NULL, coll_name TEXT NOT NULL, folder TEXT NOT NULL,
            stream_id INTEGER NOT NULL, created_at INTEGER NOT NULL,
            PRIMARY KEY (coll_id, folder))",
    )
    .execute(db)
    .await?;
    Ok(())
}

type Cache = Option<(i64, Arc<Vec<Collection>>)>;

fn cache() -> &'static tokio::sync::Mutex<Cache> {
    static C: std::sync::OnceLock<tokio::sync::Mutex<Cache>> = std::sync::OnceLock::new();
    C.get_or_init(|| tokio::sync::Mutex::new(None))
}

async fn forget_cache() {
    *cache().lock().await = None;
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).map(as_text).unwrap_or_default()
}

async fn need_conn(st: &AppState) -> Result<Conn, String> {
    conn(st)
        .await
        .ok_or_else(|| "Jellyfin is not set up (Admin → Settings → Jellyfin).".to_string())
}

/// An admin user id: collections are user-visible items, so ask as a user.
async fn admin_user(st: &AppState, c: &Conn) -> Result<String, String> {
    let users = c.get_json(st, "/Users", &[]).await?;
    users
        .as_array()
        .into_iter()
        .flatten()
        .find(|u| {
            u.get("Policy")
                .and_then(|p| p.get("IsAdministrator"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .or_else(|| users.as_array().and_then(|a| a.first()))
        .map(|u| text(u, "Id"))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Jellyfin has no users".to_string())
}

/// All collections with their movies (cached for a minute).
pub async fn list(st: &AppState, force: bool) -> Result<Arc<Vec<Collection>>, String> {
    let mut guard = cache().lock().await;
    if !force
        && let Some((at, v)) = guard.as_ref()
        && now_secs() - at < CACHE_SECS
    {
        return Ok(v.clone());
    }
    let c = need_conn(st).await?;
    let user = admin_user(st, &c).await?;
    let sets = c
        .items(
            st,
            &[
                ("IncludeItemTypes", "BoxSet"),
                ("userId", user.as_str()),
                ("EnableImages", "false"),
                ("SortBy", "SortName"),
            ],
        )
        .await?;
    let mine: Vec<String> = sqlx::query_scalar("SELECT id FROM jf_collections_mine")
        .fetch_all(&st.db)
        .await
        .unwrap_or_default();
    let mut out = Vec::new();
    for set in sets {
        let id = text(&set, "Id");
        if id.is_empty() {
            continue;
        }
        let v = c
            .get_json(
                st,
                "/Items",
                &[
                    ("ParentId", id.as_str()),
                    ("userId", user.as_str()),
                    ("Fields", "ProductionYear"),
                    ("EnableImages", "false"),
                    ("SortBy", "ProductionYear,SortName"),
                ],
            )
            .await?;
        let movies = v
            .get("Items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|m| Movie {
                id: text(m, "Id"),
                name: text(m, "Name"),
                year: m.get("ProductionYear").and_then(Value::as_i64),
            })
            .collect();
        out.push(Collection {
            mine: mine.iter().any(|m| m.eq_ignore_ascii_case(&id)),
            name: text(&set, "Name"),
            id,
            movies,
        });
    }
    // Forget "mine" entries of collections deleted in Jellyfin itself.
    for m in &mine {
        if !out.iter().any(|c| c.id.eq_ignore_ascii_case(m)) {
            let _ = sqlx::query("DELETE FROM jf_collections_mine WHERE id = ?")
                .bind(m)
                .execute(&st.db)
                .await;
        }
    }
    let v = Arc::new(out);
    *guard = Some((now_secs(), v.clone()));
    Ok(v)
}

async fn send(
    c: &Conn,
    st: &AppState,
    method: Method,
    path: &str,
    params: &[(&str, &str)],
) -> Result<Value, String> {
    let resp = c
        .request(st, method, path, params)?
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("cannot reach Jellyfin: {e}"))?;
    match resp.status() {
        s if s.is_success() => Ok(resp.json().await.unwrap_or(Value::Null)),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Err("Jellyfin refused the API key".into())
        }
        s => Err(format!("Jellyfin answered HTTP {s} for {path}")),
    }
}

/// New, empty collection made by M3Usort. Returns its id.
pub async fn create(st: &AppState, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.chars().count() < 2 {
        return Err("Give the collection a name (at least 2 characters).".into());
    }
    if list(st, false)
        .await?
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(name))
    {
        return Err(format!("There already is a collection called '{name}'."));
    }
    let c = need_conn(st).await?;
    let v = send(&c, st, Method::POST, "/Collections", &[("Name", name)]).await?;
    let id = text(&v, "Id");
    if id.is_empty() {
        return Err(
            "Jellyfin made the collection but didn't return its id; reload the page.".into(),
        );
    }
    let _ = sqlx::query(
        "INSERT OR REPLACE INTO jf_collections_mine (id, name, created_at) VALUES (?, ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(now_secs())
    .execute(&st.db)
    .await;
    tracing::info!("Collection made: {name}");
    forget_cache().await;
    Ok(id)
}

pub async fn add_items(st: &AppState, coll: &str, ids: &[String]) -> Result<(), String> {
    let c = need_conn(st).await?;
    let ids = ids.join(",");
    send(
        &c,
        st,
        Method::POST,
        &format!("/Collections/{coll}/Items"),
        &[("Ids", ids.as_str())],
    )
    .await?;
    forget_cache().await;
    Ok(())
}

pub async fn remove_item(st: &AppState, coll: &str, item: &str) -> Result<(), String> {
    let c = need_conn(st).await?;
    send(
        &c,
        st,
        Method::DELETE,
        &format!("/Collections/{coll}/Items"),
        &[("Ids", item)],
    )
    .await?;
    forget_cache().await;
    Ok(())
}

/// Delete a collection M3Usort made (the movies stay).
pub async fn delete(st: &AppState, coll: &str) -> Result<String, String> {
    let all = list(st, false).await?;
    let col = all
        .iter()
        .find(|c| c.id == coll)
        .ok_or("Collection not found; reload the page.")?;
    if !col.mine {
        return Err(format!(
            "'{}' wasn't made in M3Usort; delete it in Jellyfin itself if you really want to.",
            col.name
        ));
    }
    let c = need_conn(st).await?;
    send(&c, st, Method::DELETE, &format!("/Items/{coll}"), &[]).await?;
    let _ = sqlx::query("DELETE FROM jf_collections_mine WHERE id = ?")
        .bind(coll)
        .execute(&st.db)
        .await;
    let _ = sqlx::query("DELETE FROM jf_collection_pending WHERE coll_id = ?")
        .bind(coll)
        .execute(&st.db)
        .await;
    tracing::info!("Collection deleted: {}", col.name);
    forget_cache().await;
    Ok(col.name.clone())
}

// ------------------------------------------------------------------ movies

/// Jellyfin's id for each movie folder of M3Usort's library (Jellyfin's path is
/// its own mount; only the folder name is shared).
async fn movie_ids(st: &AppState, c: &Conn) -> Result<HashMap<String, String>, String> {
    let items = c
        .items(
            st,
            &[
                ("IncludeItemTypes", "Movie"),
                ("Fields", "Path"),
                ("EnableImages", "false"),
            ],
        )
        .await?;
    let mut out = HashMap::new();
    for m in items {
        let path = text(&m, "Path").replace('\\', "/");
        if let Some(folder) = Path::new(&path)
            .parent()
            .and_then(Path::file_name)
            .map(|f| f.to_string_lossy().to_string())
        {
            out.insert(folder, text(&m, "Id"));
        }
    }
    Ok(out)
}

/// The Jellyfin id of one library movie, if Jellyfin has it.
pub async fn movie_id(st: &AppState, folder: &str) -> Result<Option<String>, String> {
    // The library snapshot (cached) first; it holds paths of all movies.
    if let Ok(snap) = crate::jellyfin::snapshot(st, false).await {
        let hit = snap.items.iter().find(|i| {
            i.is_movie
                && Path::new(&i.path.replace('\\', "/"))
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|f| f.to_string_lossy() == folder)
        });
        if let Some(i) = hit {
            return Ok(Some(i.id.clone()));
        }
    }
    let c = need_conn(st).await?;
    Ok(movie_ids(st, &c).await?.remove(folder))
}

pub async fn pending_for(db: &SqlitePool, folder: &str) -> Vec<Pending> {
    sqlx::query_as(
        "SELECT coll_id, coll_name, folder, stream_id FROM jf_collection_pending WHERE folder = ? ORDER BY created_at",
    )
    .bind(folder)
    .fetch_all(db)
    .await
    .unwrap_or_default()
}

pub async fn pending_all(db: &SqlitePool) -> Vec<Pending> {
    sqlx::query_as(
        "SELECT coll_id, coll_name, folder, stream_id FROM jf_collection_pending ORDER BY created_at",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default()
}

/// Add a library movie to a collection, or remember it until Jellyfin has it.
/// Returns a message for the page.
pub async fn add_movie(
    st: &AppState,
    coll: &str,
    folder: &str,
    stream_id: i64,
) -> Result<String, String> {
    let all = list(st, false).await?;
    let col = all
        .iter()
        .find(|c| c.id == coll)
        .ok_or("Collection not found; reload the page.")?
        .clone();
    match movie_id(st, folder).await? {
        Some(id) => {
            if col.movies.iter().any(|m| m.id == id) {
                return Ok(format!("Already in '{}'.", col.name));
            }
            add_items(st, coll, &[id]).await?;
            tracing::info!("Added to collection '{}': {folder}", col.name);
            Ok(format!("Added to '{}'.", col.name))
        }
        None => {
            sqlx::query(
                "INSERT OR IGNORE INTO jf_collection_pending (coll_id, coll_name, folder, stream_id, created_at)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(coll)
            .bind(&col.name)
            .bind(folder)
            .bind(stream_id)
            .bind(now_secs())
            .execute(&st.db)
            .await
            .map_err(|e| e.to_string())?;
            Ok(format!(
                "Jellyfin doesn't have this movie yet. It goes into '{}' as soon as Jellyfin has scanned it.",
                col.name
            ))
        }
    }
}

pub async fn drop_pending(db: &SqlitePool, coll: &str, folder: &str) {
    let _ = sqlx::query("DELETE FROM jf_collection_pending WHERE coll_id = ? AND folder = ?")
        .bind(coll)
        .bind(folder)
        .execute(db)
        .await;
}

/// Scheduler hook: add waiting movies that Jellyfin now has.
pub async fn process_pending(st: &AppState) {
    static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    use std::sync::atomic::Ordering::SeqCst;
    let waiting = pending_all(&st.db).await;
    if waiting.is_empty() || now_secs() - LAST.load(SeqCst) < PENDING_EVERY_SECS {
        return;
    }
    LAST.store(now_secs(), SeqCst);
    let Some(c) = conn(st).await else { return };
    let ids = match movie_ids(st, &c).await {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!("collections: waiting movies not checked: {e}");
            return;
        }
    };
    let old: i64 = now_secs() - PENDING_DAYS * 86_400;
    for (coll, name, folder, _) in waiting {
        if let Some(id) = ids.get(&folder) {
            match add_items(st, &coll, std::slice::from_ref(id)).await {
                Ok(()) => {
                    tracing::info!("Added to collection '{name}': {folder}");
                    drop_pending(&st.db, &coll, &folder).await;
                }
                Err(e) => tracing::warn!("collection '{name}': {folder}: {e}"),
            }
        } else {
            let created: Option<i64> = sqlx::query_scalar(
                "SELECT created_at FROM jf_collection_pending WHERE coll_id = ? AND folder = ?",
            )
            .bind(&coll)
            .bind(&folder)
            .fetch_optional(&st.db)
            .await
            .ok()
            .flatten();
            if created.is_some_and(|t| t < old) {
                tracing::warn!(
                    "collection '{name}': Jellyfin still doesn't have '{folder}' after {PENDING_DAYS} days; no longer waiting"
                );
                drop_pending(&st.db, &coll, &folder).await;
            }
        }
    }
}
