//! Optional TMDB features (Admin → Settings → TMDB), each off by default and
//! only usable with a TMDB key:
//! - search TMDB when adding to the wanted list (pick the right title; the wanted
//!   entry keeps its TMDB id, so matching the catalog is exact).

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use sqlx::SqlitePool;

use crate::settings as s;
use crate::web::AppState;

pub const WANTED_SEARCH: &str = "tmdb_wanted_search";

static WANTED_SEARCH_ON: AtomicBool = AtomicBool::new(false);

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
}

pub async fn reload_st(st: &AppState) {
    let has_key = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY)
        .await
        .ok()
        .flatten()
        .is_some_and(|k| !k.is_empty());
    reload(&st.db, has_key).await;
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
                    let mut overview = text(r, "overview");
                    if overview.chars().count() > 160 {
                        overview = overview.chars().take(157).collect::<String>() + "…";
                    }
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
