//! Optional TMDB features (Admin → Settings → TMDB), each off by default and
//! only usable with a TMDB key:
//! - search TMDB when adding to the wanted list (pick the right title; the wanted
//!   entry keeps its TMDB id, so matching the catalog is exact).
//! - a Discover page: trending / popular / coming soon from TMDB, checked
//!   against the catalog, the library and the wanted list.
//! - importing the user's TMDB watchlist into the wanted list. That needs the
//!   user's one-time approval on themoviedb.org ("Connect TMDB account"), which
//!   gives a session id; M3Usort only reads the watchlist.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use sqlx::SqlitePool;

use crate::settings as s;
use crate::web::AppState;

pub const WANTED_SEARCH: &str = "tmdb_wanted_search";
pub const DISCOVER: &str = "tmdb_discover";
pub const WATCHLIST: &str = "tmdb_watchlist";
const ACCOUNT_ID: &str = "tmdb_account_id";
const ACCOUNT_NAME: &str = "tmdb_account_name";

static WANTED_SEARCH_ON: AtomicBool = AtomicBool::new(false);
static DISCOVER_ON: AtomicBool = AtomicBool::new(false);
static WATCHLIST_ON: AtomicBool = AtomicBool::new(false);
static ACCOUNT: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Import the watchlist (setting on, a key and a connected account).
pub fn watchlist() -> bool {
    WATCHLIST_ON.load(Ordering::Relaxed)
}

/// The connected TMDB account's name, if any.
pub fn account_name() -> Option<String> {
    ACCOUNT.read().ok().and_then(|a| a.clone())
}

/// The Discover page is on (setting on and a key stored).
pub fn discover() -> bool {
    DISCOVER_ON.load(Ordering::Relaxed)
}

/// Search TMDB when adding to the wanted list (setting on and a key stored).
pub fn wanted_search() -> bool {
    WANTED_SEARCH_ON.load(Ordering::Relaxed)
}

/// Read the settings again (startup and after saving settings).
pub async fn reload(st_db: &SqlitePool, has_key: bool) {
    let on = |v: Option<String>| has_key && v.as_deref() == Some("1");
    WANTED_SEARCH_ON.store(
        on(s::get(st_db, WANTED_SEARCH).await.ok().flatten()),
        Ordering::Relaxed,
    );
    DISCOVER_ON.store(
        on(s::get(st_db, DISCOVER).await.ok().flatten()),
        Ordering::Relaxed,
    );
}

pub async fn reload_st(st: &AppState) {
    let has_key = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY)
        .await
        .ok()
        .flatten()
        .is_some_and(|k| !k.is_empty());
    reload(&st.db, has_key).await;
    let session = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_SESSION)
        .await
        .ok()
        .flatten()
        .is_some_and(|k| !k.is_empty());
    let name = if session {
        s::get(&st.db, ACCOUNT_NAME).await.ok().flatten()
    } else {
        None
    };
    let wanted = s::get(&st.db, WATCHLIST).await.ok().flatten().as_deref() == Some("1");
    WATCHLIST_ON.store(has_key && session && wanted, Ordering::Relaxed);
    if let Ok(mut a) = ACCOUNT.write() {
        *a = name;
    }
}

async fn key(st: &AppState) -> Result<String, String> {
    s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY)
        .await
        .map_err(|e| e.to_string())?
        .filter(|k| !k.is_empty())
        .ok_or_else(|| "no TMDB key".to_string())
}

/// Step 1 of "Connect TMDB account": a request token, and the TMDB page where
/// the user approves it; TMDB then sends the browser back to `back`.
pub async fn connect_url(st: &AppState, back: &str) -> Result<String, String> {
    let key = key(st).await?;
    let v = crate::tmdb::get_json(
        &st.http,
        &crate::integrations::tmdb_base(),
        &key,
        "authentication/token/new",
        &[],
    )
    .await?;
    let token = v
        .get("request_token")
        .and_then(Value::as_str)
        .ok_or("TMDB gave no request token")?;
    if let Ok(mut p) = PENDING.lock() {
        *p = Some((token.to_string(), crate::catalog::now_secs()));
    }
    let mut url = reqwest::Url::parse(&format!("https://www.themoviedb.org/authenticate/{token}"))
        .map_err(|e| e.to_string())?;
    url.query_pairs_mut().append_pair("redirect_to", back);
    Ok(url.to_string())
}

/// The request token the admin asked for (TMDB sends the browser back from
/// another site, so the admin cookie, SameSite=Strict, isn't sent: only this
/// token, valid an hour and once, proves the round trip started here).
static PENDING: std::sync::Mutex<Option<(String, i64)>> = std::sync::Mutex::new(None);

/// Step 2: the approved request token becomes a session; store it with the
/// account's id and name.
pub async fn finish_connect(st: &AppState, request_token: &str) -> Result<String, String> {
    let ok = PENDING.lock().ok().is_some_and(|mut p| {
        let hit = p
            .as_ref()
            .is_some_and(|(t, at)| t == request_token && crate::catalog::now_secs() - at < 3600);
        if hit {
            *p = None;
        }
        hit
    });
    if !ok {
        return Err(
            "this link is unknown or expired; start again from Admin → Settings → TMDB".into(),
        );
    }
    let key = key(st).await?;
    let base = crate::integrations::tmdb_base();
    let v = crate::tmdb::send_json(
        &st.http,
        &base,
        &key,
        reqwest::Method::POST,
        "authentication/session/new",
        &[],
        &serde_json::json!({ "request_token": request_token }),
    )
    .await?;
    let session = v
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or("TMDB gave no session (was the request approved?)")?
        .to_string();
    let acc = crate::tmdb::get_json(
        &st.http,
        &base,
        &key,
        "account",
        &[("session_id", &session)],
    )
    .await?;
    let id = acc
        .get("id")
        .and_then(Value::as_i64)
        .ok_or("TMDB gave no account id")?;
    let name = acc
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    s::set_secret(&st.db, &st.key, s::SECRET_TMDB_SESSION, &session)
        .await
        .map_err(|e| e.to_string())?;
    s::set(&st.db, ACCOUNT_ID, &id.to_string())
        .await
        .map_err(|e| e.to_string())?;
    s::set(&st.db, ACCOUNT_NAME, &name)
        .await
        .map_err(|e| e.to_string())?;
    // Connecting is only for the watchlist: switch the import on (the box may
    // have been ticked without saving before clicking Connect).
    s::set(&st.db, WATCHLIST, "1")
        .await
        .map_err(|e| e.to_string())?;
    reload_st(st).await;
    tracing::info!("TMDB account connected: {name}");
    Ok(name)
}

/// Forget the session here and at TMDB.
pub async fn disconnect(st: &AppState) {
    if let (Ok(key), Ok(Some(session))) = (
        key(st).await,
        s::get_secret(&st.db, &st.key, s::SECRET_TMDB_SESSION).await,
    ) {
        let _ = crate::tmdb::send_json(
            &st.http,
            &crate::integrations::tmdb_base(),
            &key,
            reqwest::Method::DELETE,
            "authentication/session",
            &[],
            &serde_json::json!({ "session_id": session }),
        )
        .await;
    }
    let _ = s::delete_secret(&st.db, s::SECRET_TMDB_SESSION).await;
    let _ = sqlx::query("DELETE FROM settings WHERE name IN (?, ?)")
        .bind(ACCOUNT_ID)
        .bind(ACCOUNT_NAME)
        .execute(&st.db)
        .await;
    reload_st(st).await;
    tracing::info!("TMDB account disconnected");
}

/// Put new watchlist titles on the wanted list (each VOD run). A title is
/// imported once: removing it from the wanted list keeps it off.
pub async fn sync_watchlist(st: &AppState) -> Result<usize, String> {
    if !watchlist() {
        return Ok(0);
    }
    let key = key(st).await?;
    let base = crate::integrations::tmdb_base();
    let session = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_SESSION)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no TMDB session")?;
    let account = s::get(&st.db, ACCOUNT_ID)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no TMDB account")?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tmdb_watchlist_seen (
            kind TEXT NOT NULL, tmdb_id TEXT NOT NULL, seen_at INTEGER NOT NULL,
            PRIMARY KEY (kind, tmdb_id))",
    )
    .execute(&st.db)
    .await
    .map_err(|e| e.to_string())?;
    let mut added = 0;
    for (kind, media) in [("movie", "movies"), ("series", "tv")] {
        let is_movie = kind == "movie";
        let mut hits = Vec::new();
        for page in 1..=20u32 {
            let p = page.to_string();
            let v = crate::tmdb::get_json(
                &st.http,
                &base,
                &key,
                &format!("account/{account}/watchlist/{media}"),
                &[
                    ("session_id", &session),
                    ("page", &p),
                    ("language", "en-US"),
                ],
            )
            .await?;
            if v.is_null() {
                return Err(
                    "TMDB doesn't know this account or session any more; connect again".into(),
                );
            }
            hits.extend(parse_hits(&v, is_movie, 100));
            let pages = v.get("total_pages").and_then(Value::as_u64).unwrap_or(1);
            if u64::from(page) >= pages {
                break;
            }
        }
        for h in hits {
            let seen = sqlx::query(
                "INSERT INTO tmdb_watchlist_seen (kind, tmdb_id, seen_at) VALUES (?, ?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(kind)
            .bind(&h.tmdb_id)
            .bind(crate::catalog::now_secs())
            .execute(&st.db)
            .await
            .map_err(|e| e.to_string())?;
            if seen.rows_affected() == 0 {
                continue; // imported before (maybe removed since: leave it off)
            }
            // Already wanted, found, or in the library: nothing to do.
            let lib_sql = if is_movie {
                "SELECT 1 FROM library_movies lm JOIN movies m USING (stream_id) WHERE m.tmdb_id = ? LIMIT 1"
            } else {
                "SELECT 1 FROM library_series ls JOIN series x USING (series_id) WHERE x.tmdb_id = ? LIMIT 1"
            };
            let have: Option<i64> = sqlx::query_scalar(lib_sql)
                .bind(&h.tmdb_id)
                .fetch_optional(&st.db)
                .await
                .map_err(|e| e.to_string())?;
            let wanted: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM wanted WHERE kind = ? AND tmdb_id = ? LIMIT 1")
                    .bind(kind)
                    .bind(&h.tmdb_id)
                    .fetch_optional(&st.db)
                    .await
                    .map_err(|e| e.to_string())?;
            if have.is_some() || wanted.is_some() {
                continue;
            }
            let term = h.term();
            let r = sqlx::query(
                "INSERT INTO wanted (kind, term, created_at, tmdb_id, poster, release)
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(kind)
            .bind(&term)
            .bind(crate::catalog::now_secs())
            .bind(&h.tmdb_id)
            .bind(Some(&h.poster).filter(|p| !p.is_empty()))
            .bind(Some(&h.release).filter(|p| !p.is_empty()))
            .execute(&st.db)
            .await
            .map_err(|e| e.to_string())?;
            if r.rows_affected() > 0 {
                tracing::info!("Wanted added: {term} ({kind}) — from the TMDB watchlist");
                added += 1;
            }
        }
    }
    Ok(added)
}

/// Columns the wanted list needs for TMDB (added at startup; older images just
/// ignore them).
pub async fn ensure_columns(db: &SqlitePool) -> anyhow::Result<()> {
    let have: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('wanted')")
        .fetch_all(db)
        .await?;
    for col in ["tmdb_id", "poster", "release"] {
        if !have.iter().any(|c| c == col) {
            // col is one of the three fixed names above.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE wanted ADD COLUMN {col} TEXT"
            )))
            .execute(db)
            .await?;
        }
    }
    Ok(())
}

/// One TMDB search result to pick from.
#[derive(Debug, Clone)]
pub struct Hit {
    pub tmdb_id: String,
    pub title: String,
    /// "2026" or "".
    pub year: String,
    /// yyyy-mm-dd or "".
    pub release: String,
    pub poster: String,
    pub overview: String,
}

impl Hit {
    /// The plot cut to about two lines (the wanted list's choice box).
    pub fn short(&self) -> String {
        if self.overview.chars().count() > 160 {
            self.overview.chars().take(157).collect::<String>() + "…"
        } else {
            self.overview.clone()
        }
    }

    /// The title's page on themoviedb.org.
    pub fn tmdb_url(&self, is_movie: bool) -> String {
        format!(
            "https://www.themoviedb.org/{}/{}",
            if is_movie { "movie" } else { "tv" },
            self.tmdb_id
        )
    }

    /// What goes on the wanted list: "Dune: Part Three (2026)".
    pub fn term(&self) -> String {
        if self.year.is_empty() {
            self.title.clone()
        } else {
            format!("{} ({})", self.title, self.year)
        }
    }
}

pub fn parse_hits(v: &Value, is_movie: bool, max: usize) -> Vec<Hit> {
    let text = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    v.get("results")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    let id = r.get("id").and_then(Value::as_i64)?;
                    let title = text(r, if is_movie { "title" } else { "name" });
                    if title.is_empty() {
                        return None;
                    }
                    let release = text(
                        r,
                        if is_movie {
                            "release_date"
                        } else {
                            "first_air_date"
                        },
                    );
                    let poster = r
                        .get("poster_path")
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                        .map(|p| format!("https://image.tmdb.org/t/p/w185{p}"))
                        .unwrap_or_default();
                    let overview = text(r, "overview");
                    Some(Hit {
                        tmdb_id: id.to_string(),
                        year: release.get(..4).unwrap_or("").to_string(),
                        title,
                        release,
                        poster,
                        overview,
                    })
                })
                .take(max)
                .collect()
        })
        .unwrap_or_default()
}

/// TMDB path of a Discover list.
fn list_path(list: &str, is_movie: bool) -> &'static str {
    match (list, is_movie) {
        ("popular", true) => "movie/popular",
        ("popular", false) => "tv/popular",
        ("soon", true) => "movie/upcoming",
        ("soon", false) => "tv/on_the_air",
        (_, true) => "trending/movie/week",
        (_, false) => "trending/tv/week",
    }
}

/// One Discover list page; answers are kept for an hour (TMDB lists change
/// slowly, and every guest opening the page shouldn't cost a call).
pub async fn discover_list(
    st: &AppState,
    list: &str,
    is_movie: bool,
    page: u32,
) -> Result<(Vec<Hit>, u32), String> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    type Cache = HashMap<String, (i64, Vec<Hit>, u32)>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    let path = list_path(list, is_movie);
    let ck = format!("{path}?{page}");
    let now = crate::catalog::now_secs();
    if let Some((at, hits, pages)) = CACHE
        .lock()
        .ok()
        .and_then(|c| c.as_ref()?.get(&ck).cloned())
        && now - at < 3600
    {
        return Ok((hits, pages));
    }
    let key = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY)
        .await
        .map_err(|e| e.to_string())?
        .filter(|k| !k.is_empty())
        .ok_or("no TMDB key")?;
    let p = page.to_string();
    let v = crate::tmdb::get_json(
        &st.http,
        &crate::integrations::tmdb_base(),
        &key,
        path,
        &[("language", "en-US"), ("page", &p)],
    )
    .await?;
    let pages = v
        .get("total_pages")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .min(20) as u32;
    let hits = parse_hits(&v, is_movie, 20);
    if let Ok(mut c) = CACHE.lock() {
        let c = c.get_or_insert_with(HashMap::new);
        c.retain(|_, (at, _, _)| now - *at < 3600);
        c.insert(ck, (now, hits.clone(), pages));
    }
    Ok((hits, pages))
}

/// Search TMDB for a wanted title (one page, best matches first).
pub async fn search(st: &AppState, is_movie: bool, query: &str) -> Result<Vec<Hit>, String> {
    let key = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY)
        .await
        .map_err(|e| e.to_string())?
        .filter(|k| !k.is_empty())
        .ok_or("no TMDB key")?;
    let base = crate::integrations::tmdb_base();
    let v = crate::tmdb::search(
        &st.http,
        &base,
        &key,
        crate::tmdb::media(is_movie),
        query,
        &[],
        1,
    )
    .await?;
    Ok(parse_hits(&v, is_movie, 8))
}

/// "comes out 2026-12-18" when the release date is in the future, else "".
pub fn coming(release: &str) -> String {
    let today = crate::localtime::date(crate::catalog::now_secs());
    if release.len() == 10 && !today.is_empty() && release > today.as_str() {
        format!("comes out {release}")
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hits_from_tmdb() {
        let v: Value = serde_json::json!({"results":[
            {"id": 1, "title": "Dune: Part Three", "release_date": "2026-12-18", "poster_path": "/a.jpg", "overview": "x"},
            {"id": 2, "title": "", "release_date": ""},
            {"id": 3, "title": "Dune", "release_date": ""}
        ]});
        let h = parse_hits(&v, true, 8);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].term(), "Dune: Part Three (2026)");
        assert_eq!(h[0].poster, "https://image.tmdb.org/t/p/w185/a.jpg");
        assert_eq!(h[1].term(), "Dune");
        let tv: Value = serde_json::json!({"results":[{"id": 9, "name": "Frisco King", "first_air_date": "2025-03-01"}]});
        assert_eq!(parse_hits(&tv, false, 8)[0].term(), "Frisco King (2025)");
        assert_eq!(coming("2999-01-02"), "comes out 2999-01-02");
        assert_eq!(coming("2001-01-01"), "");
        assert_eq!(coming(""), "");
    }
}
