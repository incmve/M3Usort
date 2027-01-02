//! The .strm library: adding movies/series, wanted search terms, adopting existing
//! folders, adding new episodes, and the VOD job that ties it together.
//!
//! Compatible with folders written by the Python version:
//!   movies:  <movies_dir>/<Name>/<Name>.strm  →  <server>/movie/<user>/<pass>/<stream_id>.mkv
//!   series:  <series_dir>/<Name>/<Name> S01E02.strm  →  <server>/series/<user>/<pass>/<episode_id>.mkv
//! Existing folders are adopted (matched to the catalog by name), never renamed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

tokio::task_local! {
    /// Who asked for this, for the log: "admin (192.168.1.5)",
    /// "guest (192.168.1.20)", "'marcel' via reverse proxy (8.8.4.4)".
    /// Not set for the scheduled runs.
    pub static BY: String;
}

/// " — by guest (192.168.1.20)", or "" when not started by someone.
pub fn by() -> String {
    BY.try_with(|b| format!(" — by {b}")).unwrap_or_default()
}

use serde_json::Value;

use crate::catalog::{self, now_secs};
use crate::integrations::{self, Xtream};
use crate::settings as s;
use crate::web::AppState;

/// Same pause between per-series API calls as the Python version (avoids HTTP 429).
const SERIES_CALL_DELAY: Duration = Duration::from_millis(500);
/// A string-match wanted term that hits more titles than this is not added
/// (the Python version would add all of them, e.g. "the" → thousands of folders).
const MAX_STRING_MATCHES: usize = 25;
const FUZZY_THRESHOLD: f64 = 75.0;
/// Real video files (anything Jellyfin would play besides .strm).
pub const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "m4v", "ts", "m2ts", "mts", "mov", "wmv", "mpg", "mpeg", "webm", "flv",
    "vob", "iso", "divx", "ogm", "3gp", "rmvb",
];

pub fn is_video_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| VIDEO_EXTS.contains(&ext.to_lowercase().as_str()))
}

// ------------------------------------------------------------------ run summary

/// What a VOD run did. Details go to the log line by line; the UI gets counts.
#[derive(Default)]
pub struct RunLog {
    adopted_movies: usize,
    adopted_series: usize,
    wanted_found: Vec<String>,
    /// Wanted titles looked for this run.
    wanted_checked: usize,
    episodes: usize,
    series_updated: usize,
    series_failed: usize,
    series_switched: usize,
    /// Shows whose folder was deleted outside M3Usort.
    series_removed: usize,
    /// Movies whose provider entry disappeared and were pointed at a new one.
    movies_repaired: Vec<String>,
    /// Movies gone at the provider without a replacement (all, not just new ones).
    movies_gone: usize,
    /// New wanted titles from the TMDB watchlist.
    watchlist_added: usize,
    jellyfin: Option<String>,
}

impl RunLog {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.adopted_movies + self.adopted_series > 0 {
            parts.push(format!(
                "adopted {} movie and {} series folder(s)",
                self.adopted_movies, self.adopted_series
            ));
        }
        if !self.wanted_found.is_empty() {
            parts.push(format!("wanted found: {}", self.wanted_found.join(", ")));
        } else if self.wanted_checked > 0 {
            parts.push(format!(
                "{} wanted checked, none found",
                self.wanted_checked
            ));
        }
        if self.episodes > 0 {
            parts.push(format!(
                "+{} episode(s) in {} series",
                self.episodes, self.series_updated
            ));
        }
        if self.series_switched > 0 {
            parts.push(format!(
                "{} series switched to a working catalog entry",
                self.series_switched
            ));
        }
        if self.watchlist_added > 0 {
            parts.push(format!(
                "{} new from the TMDB watchlist",
                self.watchlist_added
            ));
        }
        if !self.movies_repaired.is_empty() {
            parts.push(format!(
                "movies repaired: {}",
                self.movies_repaired.join(", ")
            ));
        }
        if self.movies_gone > 0 {
            parts.push(format!(
                "{} movie(s) gone at the provider",
                self.movies_gone
            ));
        }
        if self.series_removed > 0 {
            parts.push(format!(
                "{} series left the library (folder deleted)",
                self.series_removed
            ));
        }
        if self.series_failed > 0 {
            parts.push(format!(
                "{} series failed (see Series in library)",
                self.series_failed
            ));
        }
        if let Some(j) = &self.jellyfin {
            parts.push(j.clone());
        }
        if parts.is_empty() {
            "nothing new".into()
        } else {
            parts.join("; ")
        }
    }
}

// ------------------------------------------------------------------ names and paths

/// Turn a provider title into one safe folder/file name component. Same as the
/// title for normal names (Python compatibility); characters that would create
/// sub-folders or escape the base folder are replaced. None if nothing usable remains.
pub fn safe_name(title: &str) -> Option<String> {
    let mut out: String = title
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string();
    // Leave room for " S01E01.strm" within the usual 255-byte file name limit.
    while out.len() > 200 {
        out.pop();
    }
    let out = out.trim_end().to_string();
    if out.is_empty() || out.chars().all(|c| c == '.') {
        None
    } else {
        Some(out)
    }
}

const QUALITY_TAGS: &[&str] = &[
    "4k", "hdr", "sdr", "uhd", "bluray", "bdrip", "brrip", "web-dl", "webdl", "webrip", "dvdrip",
    "remux", "hevc", "x264", "x265", "h264", "h.264", "h265", "h.265", "dts", "aac", "atmos",
];

/// Drop everything from the first quality tag ("4K", "HDR", "x265", …) on. Keeps case.
pub fn cut_quality_tags(name: &str) -> String {
    name.split_whitespace()
        .take_while(|w| {
            let w = w.to_lowercase();
            !QUALITY_TAGS
                .contains(&w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '.'))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Python's normalize_movie_name: drop everything from the first quality tag on,
/// then a trailing "(year)"; lowercase.
pub fn normalize_title(name: &str) -> String {
    strip_year(&cut_quality_tags(name)).0.trim().to_lowercase()
}

/// "Title (2010)" → ("Title", Some(2010)).
pub fn strip_year(name: &str) -> (String, Option<i32>) {
    let t = name.trim_end();
    if t.ends_with(')') && t.len() >= 6 {
        let open = t.len() - 6;
        if t.is_char_boundary(open)
            && &t[open..open + 1] == "("
            && let Ok(y) = t[open + 1..t.len() - 1].parse::<i32>()
        {
            return (t[..open].trim_end().to_string(), Some(y));
        }
    }
    (t.to_string(), None)
}

fn enc(s: &str) -> String {
    // Encode only what would break the URL path; normal user/passwords stay as in Python.
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
        .replace("%40", "@")
        .replace("%2D", "-")
        .replace("%2E", ".")
        .replace("%5F", "_")
        .replace("%7E", "~")
}

pub fn movie_url(x: &Xtream, stream_id: i64) -> String {
    format!(
        "{}/movie/{}/{}/{stream_id}.mkv",
        x.server,
        enc(&x.username),
        enc(&x.password)
    )
}

pub fn episode_url(x: &Xtream, episode_id: &str) -> String {
    format!(
        "{}/series/{}/{}/{}.mkv",
        x.server,
        enc(&x.username),
        enc(&x.password),
        enc(episode_id)
    )
}

/// Write via a temp file + rename, so Jellyfin never sees a half-written .strm.
async fn write_strm(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("strm.tmp");
    tokio::fs::write(&tmp, content).await?;
    tokio::fs::rename(&tmp, path).await
}

struct Dirs {
    movies: Option<PathBuf>,
    series: Option<PathBuf>,
    overwrite_movies: bool,
    overwrite_series: bool,
}

async fn dirs(st: &AppState) -> anyhow::Result<Dirs> {
    let get = |k| s::get(&st.db, k);
    let path = |v: Option<String>| v.filter(|p| !p.is_empty()).map(PathBuf::from);
    Ok(Dirs {
        movies: path(get(s::MOVIES_DIR).await?),
        series: path(get(s::SERIES_DIR).await?),
        overwrite_movies: get(s::OVERWRITE_MOVIES).await?.as_deref() == Some("1"),
        overwrite_series: get(s::OVERWRITE_SERIES).await?.as_deref() == Some("1"),
    })
}

async fn xtream(st: &AppState) -> anyhow::Result<Xtream> {
    catalog::load_xtream(st)
        .await?
        .ok_or_else(|| anyhow::anyhow!("provider is not configured"))
}

// ------------------------------------------------------------------ movies

/// Add one movie from the catalog. Returns a short message for the UI.
pub async fn add_movie(st: &AppState, stream_id: i64, via: &str) -> anyhow::Result<String> {
    let d = dirs(st).await?;
    let base = d
        .movies
        .ok_or_else(|| anyhow::anyhow!("no movies folder set (Admin → Settings → Folders)"))?;
    let x = xtream(st).await?;
    let name: String = sqlx::query_scalar("SELECT name FROM movies WHERE stream_id = ?")
        .bind(stream_id)
        .fetch_optional(&st.db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("movie {stream_id} is not in the catalog"))?;
    let folder =
        safe_name(&name).ok_or_else(|| anyhow::anyhow!("'{name}' has no usable file name"))?;
    let dir = base.join(&folder);
    ensure_no_video(&dir).await?;
    let file = dir.join(format!("{folder}.strm"));
    let existed = file.exists();
    if !existed || d.overwrite_movies {
        tokio::fs::create_dir_all(&dir).await?;
        write_strm(&file, &movie_url(&x, stream_id)).await?;
        log_file(existed, false, &folder, &format!("{folder}.strm"));
    }
    record_movie(st, stream_id, &folder, via).await?;
    if !existed {
        tracing::info!("Added to library: {folder}{}", by());
    }
    Ok(if existed && !d.overwrite_movies {
        format!("'{name}' was already there")
    } else {
        format!("Added '{name}'")
    })
}

async fn record_movie(
    st: &AppState,
    stream_id: i64,
    folder: &str,
    via: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO library_movies (stream_id, folder, added_at, via) VALUES (?, ?, ?, ?)
         ON CONFLICT (stream_id) DO UPDATE SET folder = excluded.folder",
    )
    .bind(stream_id)
    .bind(folder)
    .bind(now_secs())
    .bind(via)
    .execute(&st.db)
    .await?;
    Ok(())
}

// ------------------------------------------------------------------ series

pub struct Episode {
    pub id: String,
    pub season: i64,
    pub episode: i64,
}

/// Parse get_series_info → episodes. Handles both shapes providers use:
/// {"episodes": {"1": [..], "2": [..]}} and {"episodes": [[..], [..]]}.
pub fn parse_episodes(info: &Value) -> Vec<Episode> {
    let mut out = Vec::new();
    let mut push = |season_key: Option<i64>, ep: &Value| {
        let id = ep
            .get("id")
            .map(integrations::as_text)
            .filter(|s| !s.is_empty());
        let num = |k: &str| match ep.get(k) {
            Some(Value::Number(n)) => n.as_f64().map(|f| f as i64),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok().map(|f| f as i64),
            _ => None,
        };
        if let (Some(id), Some(e)) = (id, num("episode_num")) {
            out.push(Episode {
                id,
                season: num("season").or(season_key).unwrap_or(1),
                episode: e,
            });
        }
    };
    match info.get("episodes") {
        Some(Value::Object(seasons)) => {
            for (k, eps) in seasons {
                for ep in eps.as_array().into_iter().flatten() {
                    push(k.parse().ok(), ep);
                }
            }
        }
        Some(Value::Array(seasons)) => {
            for eps in seasons {
                for ep in eps.as_array().into_iter().flatten() {
                    push(None, ep);
                }
            }
        }
        _ => {}
    }
    out
}

/// Python's file name: "<Name> S01E02.strm" (zero-padded to at least 2 digits).
pub fn episode_file(folder: &str, e: &Episode) -> String {
    format!("{folder} S{:02}E{:02}.strm", e.season, e.episode)
}

async fn fetch_episodes(st: &AppState, x: &Xtream, series_id: i64) -> anyhow::Result<Vec<Episode>> {
    let mut url = x.api_url("get_series_info").map_err(anyhow::Error::msg)?;
    url.query_pairs_mut()
        .append_pair("series_id", &series_id.to_string());
    let resp = st
        .http
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            integrations::provider_user_agent(),
        )
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    anyhow::ensure!(
        resp.status().is_success(),
        "get_series_info answered HTTP {}",
        resp.status()
    );
    let body = resp.text().await?;
    let info: Value = serde_json::from_str(&body).map_err(|_| {
        anyhow::anyhow!("series {series_id}: answer is not JSON: {}", snippet(&body))
    })?;
    // Episodes are what we need; some providers leave "info" empty but still send them.
    let eps = parse_episodes(&info);
    anyhow::ensure!(
        !eps.is_empty(),
        "provider returned no episodes for series {series_id}: {}",
        snippet(&body)
    );
    Ok(eps)
}

/// First part of a provider answer, for error messages (credentials never appear in it).
fn snippet(body: &str) -> String {
    let t: String = body.trim().chars().take(160).collect();
    if body.trim().chars().count() > 160 {
        format!("{t}…")
    } else if t.is_empty() {
        "(empty answer)".into()
    } else {
        t
    }
}

/// One log line per .strm file, coloured on the Logs page: "Added: folder/file",
/// "Put back: …" (was missing, written again) or "Overwritten: …".
fn log_file(existed: bool, put_back: bool, folder: &str, file: &str) {
    let what = if existed {
        "Overwritten"
    } else if put_back {
        "Put back"
    } else {
        "Added"
    };
    tracing::info!("{what}: {folder}/{file}");
    if !existed {
        // New or put back: let Jellyfin read its tracks (when probing is on).
        crate::probe::enqueue_new(folder, file);
    }
}

/// Writes missing (or, with `overwrite`, all) episode files. Returns files written.
/// `put_back`: the show didn't change at the provider, so a missing file was
/// deleted and is written again. `new` collects the codes ("S01E02") of files
/// that did not exist yet.
async fn write_episodes(
    dir: &Path,
    folder: &str,
    eps: &[Episode],
    x: &Xtream,
    overwrite: bool,
    put_back: bool,
    mut new: Option<&mut Vec<String>>,
) -> anyhow::Result<usize> {
    tokio::fs::create_dir_all(dir).await?;
    let mut written = 0;
    let mut seen = HashSet::new();
    for e in eps {
        let name = episode_file(folder, e);
        let file = dir.join(&name);
        let existed = file.exists();
        if overwrite || !existed {
            write_strm(&file, &episode_url(x, &e.id)).await?;
            log_file(existed, put_back, folder, &name);
            written += 1;
            if !existed
                && seen.insert((e.season, e.episode))
                && let Some(v) = new.as_deref_mut()
            {
                v.push(format!("S{:02}E{:02}", e.season, e.episode));
            }
        }
    }
    Ok(written)
}

/// Add a series from the catalog: one get_series_info call, then all episodes.
pub async fn add_series(
    st: &AppState,
    series_id: i64,
    via: &str,
) -> anyhow::Result<(String, usize)> {
    let d = dirs(st).await?;
    let base = d
        .series
        .ok_or_else(|| anyhow::anyhow!("no series folder set (Admin → Settings → Folders)"))?;
    let x = xtream(st).await?;
    let (name, version): (String, Option<i64>) =
        sqlx::query_as("SELECT name, added FROM series WHERE series_id = ?")
            .bind(series_id)
            .fetch_optional(&st.db)
            .await?
            .ok_or_else(|| anyhow::anyhow!("series {series_id} is not in the catalog"))?;
    let existing = existing_series_folder(st, series_id).await?;
    // Already in the library: missing files are put back, not new.
    let in_library = existing.is_some();
    let folder = match existing {
        Some(f) => f, // keep the folder it already has
        None => {
            safe_name(&name).ok_or_else(|| anyhow::anyhow!("'{name}' has no usable folder name"))?
        }
    };
    ensure_no_video(&base.join(&folder)).await?;
    let eps = fetch_episodes(st, &x, series_id).await?;
    let written = write_episodes(
        &base.join(&folder),
        &folder,
        &eps,
        &x,
        d.overwrite_series,
        in_library,
        None,
    )
    .await?;
    if !in_library {
        tracing::info!(
            "Added to library: {folder} ({} episodes){}",
            episode_files(&eps),
            by()
        );
    }
    sqlx::query(
        "INSERT INTO library_series (series_id, folder, added_at, via, synced_version, last_sync, episodes, last_error)
         VALUES (?, ?, ?, ?, ?, ?, ?, NULL)
         ON CONFLICT (series_id) DO UPDATE SET synced_version = excluded.synced_version,
           last_sync = excluded.last_sync, episodes = excluded.episodes, last_error = NULL",
    )
    .bind(series_id)
    .bind(&folder)
    .bind(now_secs())
    .bind(via)
    .bind(version)
    .bind(now_secs())
    .bind(episode_files(&eps))
    .execute(&st.db)
    .await?;
    let msg = if written == 0 {
        format!("'{name}': all {} episodes were already there", eps.len())
    } else {
        format!(
            "Added '{name}': {written} of {} episode(s) written",
            eps.len()
        )
    };
    Ok((msg, written))
}

async fn existing_series_folder(st: &AppState, series_id: i64) -> anyhow::Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT folder FROM library_series WHERE series_id = ?")
            .bind(series_id)
            .fetch_optional(&st.db)
            .await?,
    )
}

/// Number of `.strm` files directly in a show folder.
/// Episode files a show should have: one per season/episode number (a provider
/// sometimes lists the same episode twice; both go to the same file).
fn episode_files(eps: &[Episode]) -> i64 {
    eps.iter()
        .map(|e| (e.season, e.episode))
        .collect::<HashSet<_>>()
        .len() as i64
}

async fn count_strm(dir: &Path) -> usize {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return 0;
    };
    let mut n = 0;
    while let Ok(Some(e)) = rd.next_entry().await {
        if e.file_name()
            .to_string_lossy()
            .to_lowercase()
            .ends_with(".strm")
        {
            n += 1;
        }
    }
    n
}

/// series_id, folder, synced_version, catalog version, episode files.
type SeriesRow = (i64, String, Option<i64>, Option<i64>, i64);

/// New episodes for every series in the library. Only series whose catalog
/// "last_modified" changed since the last sync are fetched, 0.5 s apart.
/// A show with fewer `.strm` files than episodes (one was deleted) is fetched
/// too, and only the missing files are written back.
async fn sync_series(st: &AppState, log: &mut RunLog) -> anyhow::Result<usize> {
    let d = dirs(st).await?;
    let Some(base) = d.series else { return Ok(0) };
    let x = xtream(st).await?;
    let rows: Vec<SeriesRow> = sqlx::query_as(
        "SELECT l.series_id, l.folder, l.synced_version, s.added, COALESCE(l.episodes, 0)
         FROM library_series l LEFT JOIN series s ON s.series_id = l.series_id",
    )
    .fetch_all(&st.db)
    .await?;
    let mut written = 0;
    let mut put_back = 0;
    let mut calls = 0;
    let mut alt_index: Option<NameIndex> = None; // built only when needed
    let mut in_library: HashSet<i64> = rows.iter().map(|r| r.0).collect();
    // A show whose whole folder is gone was deleted outside M3Usort (Jellyfin,
    // JellyClean, a file manager): it leaves the library instead of coming back.
    // Unless many are gone at once: then the share is probably not mounted.
    let missing: Vec<&String> = rows
        .iter()
        .filter(|r| !base.join(&r.1).is_dir())
        .map(|r| &r.1)
        .collect();
    let unmounted = !base.is_dir() || (missing.len() > 3 && missing.len() * 2 > rows.len());
    if unmounted && !missing.is_empty() {
        tracing::warn!(
            "series sync: {} of {} series folders are missing in {}; is the share mounted? Skipping them this run",
            missing.len(),
            rows.len(),
            base.display()
        );
    }
    for (id, folder, synced, current, episodes) in rows {
        if !base.join(&folder).is_dir() {
            if !unmounted {
                sqlx::query("DELETE FROM library_series WHERE series_id = ?")
                    .bind(id)
                    .execute(&st.db)
                    .await?;
                in_library.remove(&id);
                tracing::info!(
                    "{folder}: folder deleted outside M3Usort, removed from the library"
                );
                log.series_removed += 1;
            }
            continue;
        }
        // Gone from the catalog: still try (other entries with the same name may work).
        let gone = current.is_none();
        let current = current.unwrap_or(0);
        let dir = base.join(&folder);
        if let Err(e) = ensure_no_video(&dir).await {
            set_series_error(st, id, &format!("{e:#}")).await?;
            continue;
        }
        let has_files = dir.is_dir();
        // New at the provider (not just files to put back): goes in the daily summary.
        let changed = gone || synced != Some(current);
        if !gone && synced == Some(current) && has_files {
            let present = count_strm(&dir).await as i64;
            if present >= episodes {
                continue; // unchanged at the provider and all episode files there
            }
            tracing::info!(
                "{folder}: {} episode file(s) missing, putting them back",
                episodes - present
            );
        }
        if calls > 0 {
            tokio::time::sleep(SERIES_CALL_DELAY).await;
        }
        calls += 1;
        // Try the series' own id first; if the provider has nothing for it, try other
        // catalog entries with the same name (stale duplicates are common).
        let mut tried = vec![id];
        let mut result = fetch_episodes(st, &x, id).await.map(|eps| (id, eps));
        if result.is_err() {
            let index = match &alt_index {
                Some(i) => i,
                None => {
                    let all: Vec<(i64, String, Option<i64>)> =
                        sqlx::query_as("SELECT series_id, name, added FROM series")
                            .fetch_all(&st.db)
                            .await?;
                    alt_index.insert(NameIndex::new(&all))
                }
            };
            for alt in index.find_all(&folder) {
                if tried.contains(&alt) || in_library.contains(&alt) || tried.len() >= 4 {
                    continue;
                }
                tried.push(alt);
                tokio::time::sleep(SERIES_CALL_DELAY).await;
                if let Ok(eps) = fetch_episodes(st, &x, alt).await {
                    result = Ok((alt, eps));
                    break;
                }
            }
        }
        match result {
            Ok((used_id, eps)) => {
                let mut new_codes = Vec::new();
                let n = write_episodes(
                    &dir,
                    &folder,
                    &eps,
                    &x,
                    d.overwrite_series,
                    !changed,
                    Some(&mut new_codes),
                )
                .await?;
                if changed && has_files && !new_codes.is_empty() {
                    crate::notify::record_episodes(&st.db, &folder, &new_codes).await;
                }
                written += n;
                if !changed {
                    put_back += n;
                }
                if n > 0 {
                    log.episodes += n;
                    log.series_updated += 1;
                }
                if used_id != id {
                    tracing::info!(
                        "{folder}: series {id} has no episodes at the provider; switched to {used_id}"
                    );
                    log.series_switched += 1;
                    in_library.insert(used_id);
                }
                let version: Option<i64> =
                    sqlx::query_scalar("SELECT added FROM series WHERE series_id = ?")
                        .bind(used_id)
                        .fetch_optional(&st.db)
                        .await?
                        .flatten();
                sqlx::query(
                    "UPDATE library_series SET series_id = ?, synced_version = ?, last_sync = ?, episodes = ?, last_error = NULL
                     WHERE series_id = ?",
                )
                .bind(used_id)
                .bind(version.unwrap_or(current))
                .bind(now_secs())
                .bind(episode_files(&eps))
                .bind(id)
                .execute(&st.db)
                .await?;
            }
            Err(e) => {
                let note = if tried.len() > 1 {
                    format!(
                        "{e:#} (also tried {} other catalog entries with this name)",
                        tried.len() - 1
                    )
                } else {
                    format!("{e:#}")
                };
                tracing::warn!("{folder}: {note}");
                log.series_failed += 1;
                set_series_error(st, id, &note).await?;
            }
        }
    }
    if calls > 0 {
        tracing::info!(
            "series sync: {calls} series fetched, {} added, {put_back} put back",
            written - put_back
        );
    }
    Ok(written)
}

async fn set_series_error(st: &AppState, id: i64, err: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE library_series SET last_error = ? WHERE series_id = ?")
        .bind(err)
        .bind(id)
        .execute(&st.db)
        .await?;
    Ok(())
}

// ------------------------------------------------------------------ adopting existing folders

enum Content {
    Empty,
    StrmOnly,
    VideoOnly,
    Mixed,
}

/// What a folder holds, including subfolders (season folders), so a real
/// video one level down still counts.
async fn folder_content(dir: &Path) -> std::io::Result<Content> {
    let dir = dir.to_path_buf();
    let scan = tokio::task::spawn_blocking(move || crate::files::scan(&dir))
        .await
        .map_err(std::io::Error::other)??;
    Ok(
        match (scan.files + scan.dirs > 0, scan.strm > 0, scan.video > 0) {
            (false, _, _) => Content::Empty,
            (_, true, true) => Content::Mixed,
            (_, false, true) => Content::VideoOnly,
            _ => Content::StrmOnly,
        },
    )
}

/// True when a folder holds real video files (not only .strm).
pub async fn has_video(dir: &Path) -> bool {
    !matches!(
        folder_content(dir).await,
        Ok(Content::Empty) | Ok(Content::StrmOnly)
    )
}

/// Refuse to write .strm files next to real video files (Jellyfin would show both).
async fn ensure_no_video(dir: &Path) -> anyhow::Result<()> {
    if dir.is_dir()
        && matches!(
            folder_content(dir).await?,
            Content::VideoOnly | Content::Mixed
        )
    {
        anyhow::bail!(
            "'{}' already contains video files; not adding .strm files there (would show up twice in Jellyfin)",
            dir.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        );
    }
    Ok(())
}

async fn subfolders(base: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(base).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            if e.file_type().await.is_ok_and(|t| t.is_dir()) {
                let n = e.file_name().to_string_lossy().to_string();
                if !n.starts_with('.') {
                    out.push(n);
                }
            }
        }
    }
    out.sort();
    out
}

/// Match folders that aren't in the library yet (e.g. made by the Python version)
/// to the catalog by name: exact, case-insensitive, then Python's normalized name.
/// Folders with real video files are left alone (no duplicates in Jellyfin).
/// Movies in the library whose entry the provider removed (it often re-adds the
/// same film under a new id): find the same film again, by TMDB id or by title
/// and year, and point the .strm at it. Series already do this in sync_series.
async fn repair_movies(st: &AppState, log: &mut RunLog) -> anyhow::Result<usize> {
    let Some(base) = dirs(st).await?.movies else {
        return Ok(0);
    };
    // Remembers each library movie's TMDB id while the provider still lists it,
    // because the catalog row (and its id) is gone once the provider drops it.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS library_movie_ids (
            stream_id INTEGER PRIMARY KEY, tmdb_id TEXT, gone_since INTEGER)",
    )
    .execute(&st.db)
    .await?;
    sqlx::query(
        "INSERT INTO library_movie_ids (stream_id, tmdb_id)
         SELECT lm.stream_id, m.tmdb_id FROM library_movies lm JOIN movies m USING (stream_id)
         WHERE m.tmdb_id IS NOT NULL AND m.tmdb_id != ''
         ON CONFLICT (stream_id) DO UPDATE SET
           tmdb_id = excluded.tmdb_id, gone_since = NULL",
    )
    .execute(&st.db)
    .await?;
    sqlx::query(
        "UPDATE library_movie_ids SET gone_since = NULL
         WHERE gone_since IS NOT NULL AND stream_id IN (SELECT stream_id FROM movies)",
    )
    .execute(&st.db)
    .await?;
    let in_catalog: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM movies")
        .fetch_one(&st.db)
        .await?;
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM library_movies")
        .fetch_one(&st.db)
        .await?;
    let gone: Vec<(i64, String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT lm.stream_id, lm.folder, i.tmdb_id, i.gone_since FROM library_movies lm
         LEFT JOIN library_movie_ids i USING (stream_id)
         WHERE NOT EXISTS (SELECT 1 FROM movies m WHERE m.stream_id = lm.stream_id)",
    )
    .fetch_all(&st.db)
    .await?;
    if gone.is_empty() {
        return Ok(0);
    }
    // An empty or half catalog (provider hiccup) is no reason to rewrite files.
    if in_catalog == 0 || (gone.len() > 5 && gone.len() as i64 * 5 > total) {
        tracing::warn!(
            "movie check: {} of {total} library movies are missing from the catalog; skipping, the catalog looks incomplete",
            gone.len()
        );
        return Ok(0);
    }
    let x = xtream(st).await?;
    let catalog: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT stream_id, name, tmdb_id FROM movies")
            .fetch_all(&st.db)
            .await?;
    let mut taken: HashSet<i64> = sqlx::query_scalar("SELECT stream_id FROM library_movies")
        .fetch_all(&st.db)
        .await?
        .into_iter()
        .collect();
    let mut written = 0;
    for (old_id, folder, tmdb, gone_since) in gone {
        let dir = base.join(&folder);
        if !dir.is_dir() {
            continue; // deleted outside M3Usort; the folder check elsewhere handles that
        }
        let (fbare, fyear) = strip_year(&folder);
        let fwords: HashSet<String> = title_words(&fbare).into_iter().collect();
        let pick = |m: &&(i64, String, Option<String>)| !taken.contains(&m.0);
        // 1. Same TMDB id. 2. Same title words and the same year.
        let found = tmdb
            .filter(|t| !t.is_empty())
            .and_then(|t| {
                catalog
                    .iter()
                    .filter(pick)
                    .filter(|m| m.2.as_deref() == Some(t.as_str()))
                    .max_by_key(|m| m.0)
            })
            .or_else(|| {
                if fwords.is_empty() || fyear.is_none() {
                    return None;
                }
                catalog
                    .iter()
                    .filter(pick)
                    .filter(|m| {
                        let (b, y) = strip_year(&m.1);
                        y == fyear && title_words(&b).into_iter().collect::<HashSet<_>>() == fwords
                    })
                    .max_by_key(|m| m.0)
            });
        let found = found.map(|(id, name, _)| (*id, name.clone()));
        let Some((new_id, new_name)) = found else {
            log.movies_gone += 1;
            if gone_since.is_none() {
                tracing::warn!("{folder}: gone at the provider, no replacement found (yet)");
                sqlx::query(
                    "INSERT INTO library_movie_ids (stream_id, gone_since) VALUES (?, ?)
                     ON CONFLICT (stream_id) DO UPDATE SET gone_since = excluded.gone_since",
                )
                .bind(old_id)
                .bind(now_secs())
                .execute(&st.db)
                .await?;
            }
            continue;
        };
        // The .strm that is there (adopted folders may use another file name).
        let file = std::fs::read_dir(&dir)
            .ok()
            .and_then(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .find(|n| n.to_lowercase().ends_with(".strm"))
            })
            .unwrap_or_else(|| format!("{folder}.strm"));
        taken.insert(new_id);
        write_strm(&dir.join(&file), &movie_url(&x, new_id)).await?;
        sqlx::query("UPDATE library_movies SET stream_id = ? WHERE stream_id = ?")
            .bind(new_id)
            .bind(old_id)
            .execute(&st.db)
            .await?;
        sqlx::query("DELETE FROM library_movie_ids WHERE stream_id = ?")
            .bind(old_id)
            .execute(&st.db)
            .await?;
        tracing::info!(
            "Repaired: {folder}/{file} now plays '{new_name}' (provider id {old_id} → {new_id})"
        );
        log.movies_repaired.push(folder.clone());
        written += 1;
    }
    Ok(written)
}

async fn adopt_folders(st: &AppState, log: &mut RunLog) -> anyhow::Result<usize> {
    let d = dirs(st).await?;
    let mut written = 0;

    if let Some(base) = &d.movies {
        let known: HashSet<String> = sqlx::query_scalar("SELECT folder FROM library_movies")
            .fetch_all(&st.db)
            .await?
            .into_iter()
            .collect();
        let catalog: Vec<(i64, String, Option<i64>)> =
            sqlx::query_as("SELECT stream_id, name, added FROM movies")
                .fetch_all(&st.db)
                .await?;
        let index = NameIndex::new(&catalog);
        let x = catalog::load_xtream(st).await?;
        for folder in subfolders(base)
            .await
            .into_iter()
            .filter(|f| !known.contains(f))
        {
            let dir = base.join(&folder);
            let Some(id) = index.find(&folder) else {
                continue;
            };
            match folder_content(&dir).await? {
                Content::VideoOnly | Content::Mixed => continue,
                Content::Empty | Content::StrmOnly => {}
            }
            let file = dir.join(format!("{folder}.strm"));
            if let Some(x) = &x
                && (!file.exists() || d.overwrite_movies)
            {
                let existed = file.exists();
                write_strm(&file, &movie_url(x, id)).await?;
                log_file(existed, false, &folder, &format!("{folder}.strm"));
                written += 1;
            }
            record_movie(st, id, &folder, "adopted").await?;
            tracing::info!("adopted movie folder '{folder}'");
            log.adopted_movies += 1;
        }
    }

    if let Some(base) = &d.series {
        let known: HashSet<String> = sqlx::query_scalar("SELECT folder FROM library_series")
            .fetch_all(&st.db)
            .await?
            .into_iter()
            .collect();
        let catalog: Vec<(i64, String, Option<i64>)> =
            sqlx::query_as("SELECT series_id, name, added FROM series")
                .fetch_all(&st.db)
                .await?;
        let index = NameIndex::new(&catalog);
        for folder in subfolders(base)
            .await
            .into_iter()
            .filter(|f| !known.contains(f))
        {
            let Some(id) = index.find(&folder) else {
                continue;
            };
            match folder_content(&base.join(&folder)).await? {
                Content::VideoOnly | Content::Mixed => continue,
                Content::Empty | Content::StrmOnly => {}
            }
            // synced_version NULL: the next series sync fetches its episodes.
            let res = sqlx::query(
                "INSERT INTO library_series (series_id, folder, added_at, via) VALUES (?, ?, ?, 'adopted')
                 ON CONFLICT DO NOTHING",
            )
            .bind(id)
            .bind(&folder)
            .bind(now_secs())
            .execute(&st.db)
            .await?;
            if res.rows_affected() > 0 {
                tracing::info!("adopted series folder '{folder}'");
                log.adopted_series += 1;
            }
        }
    }
    Ok(written)
}

/// Name → ids lookup: exact, then case-insensitive, then normalized (Python rules).
/// A title can be in the catalog more than once (e.g. an NL and an EN category, or
/// a stale entry); all candidates are kept, most recently changed first.
struct NameIndex {
    exact: HashMap<String, Vec<(i64, i64)>>,
    lower: HashMap<String, Vec<(i64, i64)>>,
    normalized: HashMap<String, Vec<(i64, i64)>>,
}

impl NameIndex {
    /// items: (id, name, added/last_modified)
    fn new(items: &[(i64, String, Option<i64>)]) -> Self {
        let mut idx = Self {
            exact: HashMap::new(),
            lower: HashMap::new(),
            normalized: HashMap::new(),
        };
        for (id, name, added) in items {
            let e = (*id, added.unwrap_or(0));
            idx.exact.entry(name.clone()).or_default().push(e);
            if let Some(safe) = safe_name(name).filter(|s| s != name) {
                idx.exact.entry(safe).or_default().push(e);
            }
            idx.lower.entry(name.to_lowercase()).or_default().push(e);
            idx.normalized
                .entry(normalize_title(name))
                .or_default()
                .push(e);
        }
        for map in [&mut idx.exact, &mut idx.lower, &mut idx.normalized] {
            for v in map.values_mut() {
                v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                v.dedup_by_key(|e| e.0);
            }
        }
        idx
    }

    /// All candidate ids for a folder name, best first. Empty when nothing matches.
    fn find_all(&self, folder: &str) -> Vec<i64> {
        self.exact
            .get(folder)
            .or_else(|| self.lower.get(&folder.to_lowercase()))
            .or_else(|| self.normalized.get(&normalize_title(folder)))
            .map(|v| v.iter().map(|e| e.0).collect())
            .unwrap_or_default()
    }

    fn find(&self, folder: &str) -> Option<i64> {
        self.find_all(folder).first().copied()
    }
}

// ------------------------------------------------------------------ wanted terms

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// How a new wanted term relates to one already on the list.
#[derive(Debug, PartialEq, Eq)]
pub enum Likeness {
    /// Same words ("Dune" / "dune", "Grey's Anatomy" / "Greys Anatomy").
    Same,
    /// One contains all words of the other ("Dune" / "Dune Part Three"), or
    /// nearly the same spelling ("Interstellar" / "Interstelar").
    Similar,
    Different,
}

/// Words that don't make a title: "The Batman" and "Batman" are the same film,
/// and "The" alone is no reason to call two titles similar.
const FILLER: &[&str] = &[
    "the", "a", "an", "of", "and", "part", "chapter", "de", "het", "een", "en", "deel",
];

/// Title words for comparing: lowercase, no accents (Amélie = Amelie), numbers
/// as digits (Three = III = 3), filler words dropped.
fn title_words(s: &str) -> Vec<String> {
    canon_words(s, false)
}

/// Same as [`title_words`]; `keep_filler` keeps "the", "part" … (for scoring and
/// for "string" matching, where they are part of the text).
fn canon_words(s: &str, keep_filler: bool) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    let folded: String = s
        .nfd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect();
    crate::tmdbmatch::norm(&folded)
        .split(' ')
        .filter(|w| !w.is_empty() && (keep_filler || !FILLER.contains(w)))
        .map(|w| {
            let n = match w {
                "one" | "een" => "1",
                "two" | "twee" | "ii" => "2",
                "three" | "drie" | "iii" => "3",
                "four" | "vier" | "iv" => "4",
                "five" | "vijf" => "5",
                "six" | "zes" | "vi" => "6",
                "seven" | "zeven" | "vii" => "7",
                "eight" | "acht" | "viii" => "8",
                "nine" | "negen" | "ix" => "9",
                "ten" | "tien" => "10",
                other => other,
            };
            n.to_string()
        })
        .collect()
}

pub fn likeness(new: &str, old: &str) -> Likeness {
    let (wa, wb) = (title_words(new), title_words(old));
    if wa.is_empty() || wb.is_empty() {
        return Likeness::Different;
    }
    let (sa, sb) = (wa.join(" "), wb.join(" "));
    if sa == sb {
        return Likeness::Same;
    }
    let (ha, hb): (HashSet<&String>, HashSet<&String>) = (wa.iter().collect(), wb.iter().collect());
    if ha.is_subset(&hb) || hb.is_subset(&ha) || token_sort_ratio(&sa, &sb) >= 80.0 {
        Likeness::Similar
    } else {
        Likeness::Different
    }
}

/// fuzzywuzzy's token_sort_ratio, approximated with normalized Levenshtein (0..100).
pub fn token_sort_ratio(a: &str, b: &str) -> f64 {
    let sorted = |s: &str| {
        let mut w = words(s);
        w.sort();
        w.join(" ")
    };
    strsim::normalized_levenshtein(&sorted(a), &sorted(b)) * 100.0
}

/// A catalog title prepared once per run for [`match_term`].
pub struct Prepared {
    pub id: i64,
    pub name: String,
    /// Whole name, comparable text ("dune part 3 2026"), for "string".
    text: String,
    /// Name without "(year)", with filler words (for the score).
    bare: String,
    /// Words of `bare` without filler words (for "all words present").
    words: HashSet<String>,
    year: Option<i32>,
}

pub fn prepare(catalog: &[(i64, String)]) -> Vec<Prepared> {
    catalog
        .iter()
        .map(|(id, name)| {
            let (bare, year) = strip_year(name);
            Prepared {
                id: *id,
                name: name.clone(),
                text: canon_words(name, true).join(" "),
                bare: canon_words(&bare, true).join(" "),
                words: title_words(&bare).into_iter().collect(),
                year,
            }
        })
        .collect()
}

/// Matching a wanted term against the catalog. Both ways ignore case,
/// punctuation and accents, and see "Three", "III" and "3" as the same.
/// "string" = every title containing the term; "fuzzy" = the single best title
/// that has all words of the term (filler words like "the" or "part" don't count)
/// and scores ≥ 75, ties → most recent year, never a year in the future. A term
/// with "(year)" only matches that year in fuzzy mode.
pub fn match_term(term: &str, catalog: &[Prepared], fuzzy: bool) -> Vec<(i64, String)> {
    if !fuzzy {
        // "Title (2002)": the title as text; the year only rules out a title
        // with another year (many provider names have no year at all).
        let (tbare, tyear) = strip_year(term);
        let t = canon_words(&tbare, true).join(" ");
        if t.is_empty() {
            return Vec::new();
        }
        return catalog
            .iter()
            .filter(|p| p.text.contains(&t))
            .filter(|p| tyear.is_none() || p.year.is_none() || p.year == tyear)
            .map(|p| (p.id, p.name.clone()))
            .collect();
    }
    let this_year = 1970 + (now_secs() / 31_556_952) as i32;
    let (tbare, tyear) = strip_year(term);
    let want: HashSet<String> = title_words(&tbare).into_iter().collect();
    if want.is_empty() {
        return Vec::new();
    }
    let tscore = canon_words(&tbare, true).join(" ");
    let mut best: Option<(f64, i32, &Prepared)> = None;
    for p in catalog {
        if p.year.is_some_and(|y| y > this_year) {
            continue;
        }
        // A year in the term rules out titles with another year, not titles
        // without one.
        if tyear.is_some() && p.year.is_some() && p.year != tyear {
            continue;
        }
        if !want.is_subset(&p.words) {
            continue;
        }
        let score = token_sort_ratio(&tscore, &p.bare);
        if score < FUZZY_THRESHOLD {
            continue;
        }
        let y = p.year.unwrap_or(0);
        if best.is_none_or(|(bs, by, _)| score > bs || (score == bs && y > by)) {
            best = Some((score, y, p));
        }
    }
    best.map(|(_, _, p)| vec![(p.id, p.name.clone())])
        .unwrap_or_default()
}

async fn process_wanted(st: &AppState, log: &mut RunLog) -> anyhow::Result<usize> {
    let fuzzy = s::get(&st.db, s::MATCH_TYPE).await?.as_deref() == Some("fuzzy");
    let pending: Vec<(i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, term, tmdb_id FROM wanted WHERE found_at IS NULL ORDER BY id",
    )
    .fetch_all(&st.db)
    .await?;
    if pending.is_empty() {
        return Ok(0);
    }
    log.wanted_checked = pending.len();
    let movies: Vec<(i64, String)> = sqlx::query_as("SELECT stream_id, name FROM movies")
        .fetch_all(&st.db)
        .await?;
    let series: Vec<(i64, String)> = sqlx::query_as("SELECT series_id, name FROM series")
        .fetch_all(&st.db)
        .await?;
    let (movies, series) = (prepare(&movies), prepare(&series));
    let mut written = 0;
    for (id, kind, term, tmdb) in pending {
        let is_movie = kind == "movie";
        // Picked from TMDB: the catalog entry with the same TMDB id is the one
        // (newest entry when the provider has several). Otherwise, or when no entry
        // has that id yet, the title as text.
        let by_tmdb: Option<(i64, String)> = match tmdb.as_deref().filter(|t| !t.is_empty()) {
            Some(t) => sqlx::query_as(if is_movie {
                "SELECT stream_id, name FROM movies WHERE tmdb_id = ? ORDER BY stream_id DESC LIMIT 1"
            } else {
                "SELECT series_id, name FROM series WHERE tmdb_id = ? ORDER BY series_id DESC LIMIT 1"
            })
            .bind(t)
            .fetch_optional(&st.db)
            .await?,
            None => None,
        };
        let matches = match by_tmdb {
            Some(m) => vec![m],
            // Picked from TMDB, but no catalog entry has that id yet (new entries
            // get theirs from the TMDB lookup a little later): the title without
            // its year (TMDB's year and the provider's often differ by one), and
            // never an entry that has another TMDB id (that is another title).
            None if tmdb.as_deref().is_some_and(|t| !t.is_empty()) => {
                let (bare, _) = strip_year(&term);
                let mut keep = Vec::new();
                for (cid, name) in
                    match_term(&bare, if is_movie { &movies } else { &series }, fuzzy)
                {
                    let other: Option<String> = sqlx::query_scalar(if is_movie {
                        "SELECT tmdb_id FROM movies WHERE stream_id = ? AND tmdb_id IS NOT NULL AND tmdb_id != ''"
                    } else {
                        "SELECT tmdb_id FROM series WHERE series_id = ? AND tmdb_id IS NOT NULL AND tmdb_id != ''"
                    })
                    .bind(cid)
                    .fetch_optional(&st.db)
                    .await?;
                    if other.is_none() {
                        keep.push((cid, name));
                    }
                }
                keep
            }
            None => match_term(&term, if is_movie { &movies } else { &series }, fuzzy),
        };
        let mut note = None;
        if matches.len() > MAX_STRING_MATCHES {
            note = Some(format!(
                "{} matches: too many, make the term more specific",
                matches.len()
            ));
        } else if !matches.is_empty() {
            let mut names = Vec::new();
            let mut ids = Vec::new();
            for (item_id, name) in &matches {
                let r = if is_movie {
                    add_movie(st, *item_id, "wanted").await.map(|_| 1)
                } else {
                    let r = add_series(st, *item_id, "wanted").await.map(|(_, n)| n);
                    tokio::time::sleep(SERIES_CALL_DELAY).await;
                    r
                };
                match r {
                    Ok(n) => {
                        written += n;
                        names.push(name.clone());
                        ids.push(*item_id);
                    }
                    Err(e) => tracing::warn!("wanted '{term}' → '{name}': {e:#}"),
                }
            }
            if !names.is_empty() {
                sqlx::query(
                    "UPDATE wanted SET found_at = ?, found_names = ?, last_check = ? WHERE id = ?",
                )
                .bind(now_secs())
                .bind(names.join(" | "))
                .bind(now_secs())
                .bind(id)
                .execute(&st.db)
                .await?;
                tracing::info!("Wanted found: {} (wanted: '{term}')", names.join(", "));
                crate::notify::wanted_found(st, &term, is_movie, &ids, &names).await;
                log.wanted_found.push(term.clone());
                continue;
            }
        }
        sqlx::query("UPDATE wanted SET last_check = ?, found_names = ? WHERE id = ?")
            .bind(now_secs())
            .bind(note)
            .bind(id)
            .execute(&st.db)
            .await?;
    }
    Ok(written)
}

// ------------------------------------------------------------------ the VOD job

/// One VOD run: adopt folders → wanted terms → new episodes → Jellyfin refresh.
/// Only the wanted list, right after a catalog refresh started by hand: new
/// titles at the provider shouldn't wait for the next VOD run. Skipped while a
/// VOD job runs (that one checks the wanted list itself).
pub async fn check_wanted_now(st: &AppState) {
    if st.vod_running.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut log = RunLog::default();
    let result = async {
        let written = process_wanted(st, &mut log).await?;
        if written > 0 {
            refresh_jellyfin(st, &mut log).await;
        }
        anyhow::Ok(written)
    }
    .await;
    st.vod_running.store(false, Ordering::SeqCst);
    match result {
        Ok(n) => tracing::info!(
            "Wanted check after the catalog refresh: {n} file(s) written; {}",
            log.summary()
        ),
        Err(e) => tracing::error!("Wanted check after the catalog refresh failed: {e:#}"),
    }
}

pub async fn run_vod_job(st: &AppState, manual: bool) -> anyhow::Result<String> {
    let who = if manual { " (started by hand)" } else { "" };
    if st.vod_running.swap(true, Ordering::SeqCst) {
        anyhow::bail!("the VOD job is already running");
    }
    let started = now_secs();
    let run_id: i64 = sqlx::query_scalar("INSERT INTO vod_runs (started) VALUES (?) RETURNING id")
        .bind(started)
        .fetch_one(&st.db)
        .await?;
    let mut log = RunLog::default();
    let result = async {
        let mut written = adopt_folders(st, &mut log).await?;
        written += repair_movies(st, &mut log).await?;
        match crate::tmdbfeat::sync_watchlist(st).await {
            Ok(n) => log.watchlist_added = n,
            Err(e) => tracing::warn!("TMDB watchlist: {e}"),
        }
        written += process_wanted(st, &mut log).await?;
        written += sync_series(st, &mut log).await?;
        if written > 0 {
            refresh_jellyfin(st, &mut log).await;
        }
        anyhow::Ok(written)
    }
    .await;
    st.vod_running.store(false, Ordering::SeqCst);

    let (ok, written, msg) = match &result {
        Ok(n) => (true, *n as i64, log.summary()),
        Err(e) => (false, 0, format!("{e:#}")),
    };
    sqlx::query("UPDATE vod_runs SET finished = ?, ok = ?, written = ?, message = ? WHERE id = ?")
        .bind(now_secs())
        .bind(i64::from(ok))
        .bind(written)
        .bind(&msg)
        .bind(run_id)
        .execute(&st.db)
        .await?;
    sqlx::query("DELETE FROM vod_runs WHERE id <= (SELECT MAX(id) - 100 FROM vod_runs)")
        .execute(&st.db)
        .await?;
    if ok {
        tracing::info!("VOD job{who}: {written} file(s) written; {msg}");
        Ok(format!("{written} file(s) written; {msg}"))
    } else {
        tracing::error!("VOD job{who} failed: {msg}");
        crate::notify::problem(st, "vod", &format!("Library run failed: {msg}")).await;
        anyhow::bail!(msg)
    }
}

pub async fn refresh_jellyfin(st: &AppState, log: &mut RunLog) {
    let enabled = s::get(&st.db, s::JELLYFIN_ENABLED)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some("1");
    let url = s::get(&st.db, s::JELLYFIN_URL)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let key = s::get_secret(&st.db, &st.key, s::SECRET_JELLYFIN_API_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if !enabled || url.is_empty() || key.is_empty() {
        return;
    }
    match integrations::jellyfin_refresh(&st.http, &url, &key).await {
        Ok(()) => log.jellyfin = Some("Jellyfin refreshed".into()),
        Err(e) => {
            tracing::warn!("Jellyfin refresh: {e}");
            log.jellyfin = Some(format!("Jellyfin refresh failed: {e}"));
        }
    }
}

/// Run the VOD job when it is enabled and the last run is older than the interval.
pub async fn maybe_run_vod(st: &AppState) -> anyhow::Result<()> {
    if !st.is_setup_done()
        || st.vod_running.load(Ordering::SeqCst)
        || st.catalog_running.load(Ordering::SeqCst)
    {
        return Ok(());
    }
    if s::get(&st.db, s::VOD_SCHEDULER_ENABLED).await?.as_deref() != Some("1") {
        return Ok(());
    }
    let have_catalog: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catalog_runs WHERE ok = 1")
        .fetch_one(&st.db)
        .await?;
    if have_catalog == 0 {
        return Ok(()); // nothing to match against yet
    }
    let hours: i64 = s::get(&st.db, s::VOD_SCAN_HOURS)
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let last: Option<i64> = sqlx::query_scalar("SELECT MAX(started) FROM vod_runs")
        .fetch_one(&st.db)
        .await?;
    if last.is_none_or(|t| now_secs() - t >= hours * 3600) {
        let _ = run_vod_job(st, false).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn wanted_likeness() {
        use super::Likeness::*;
        assert_eq!(likeness("Dune", "dune"), Same);
        assert_eq!(likeness("Grey's Anatomy", "Greys Anatomy"), Same);
        assert_eq!(likeness("Dune", "Dune Part Three"), Similar);
        assert_eq!(
            likeness("Dune: Part Three", "dune part three (2026)"),
            Similar
        );
        assert_eq!(likeness("Interstelar", "Interstellar"), Similar);
        assert_eq!(likeness("The Batman", "Batman Begins"), Similar); // asked: "The" is filler, one word in common
        assert_eq!(likeness("Alien", "Aliens"), Similar);
        assert_eq!(likeness("Dune", "Dark"), Different);
        assert_eq!(likeness("Dune part 3", "Dune: Part Three"), Same);
        assert_eq!(likeness("Rocky II", "Rocky 2"), Same);
        assert_eq!(likeness("Amélie", "Amelie"), Same);
        assert_eq!(likeness("The Batman", "Batman"), Same);
        assert_eq!(likeness("The Thing", "The Office"), Different);
        assert_eq!(likeness("Dune (2021)", "Dune (1984)"), Different);
        assert_eq!(likeness("Toy Story 3", "Toy Story"), Similar);
    }

    use super::*;

    #[test]
    fn safe_names() {
        assert_eq!(
            safe_name("Inception (2010)").as_deref(),
            Some("Inception (2010)")
        );
        assert_eq!(safe_name("AC/DC: Live").as_deref(), Some("AC DC: Live"));
        assert_eq!(safe_name("../../etc").as_deref(), Some(".. .. etc"));
        assert_eq!(safe_name(".."), None);
        assert_eq!(safe_name("  "), None);
        assert!(safe_name(&"x".repeat(400)).unwrap().len() <= 200);
    }

    #[test]
    fn python_compatible_urls_and_names() {
        let x = Xtream {
            server: "http://iptvproxy.local:8080".into(),
            username: "user".into(),
            password: "pass".into(),
        };
        assert_eq!(
            movie_url(&x, 123),
            "http://iptvproxy.local:8080/movie/user/pass/123.mkv"
        );
        assert_eq!(
            episode_url(&x, "4567"),
            "http://iptvproxy.local:8080/series/user/pass/4567.mkv"
        );
        let e = Episode {
            id: "1".into(),
            season: 1,
            episode: 2,
        };
        assert_eq!(episode_file("Bitterzoet", &e), "Bitterzoet S01E02.strm");
        let e = Episode {
            id: "1".into(),
            season: 3,
            episode: 104,
        };
        assert_eq!(episode_file("Show", &e), "Show S03E104.strm");
        let odd = Xtream {
            password: "a/b c".into(),
            ..x
        };
        assert_eq!(
            movie_url(&odd, 1),
            "http://iptvproxy.local:8080/movie/user/a%2Fb%20c/1.mkv"
        );
    }

    #[test]
    fn normalization_like_python() {
        assert_eq!(normalize_title("Inception (2010)"), "inception");
        assert_eq!(normalize_title("Dune Part Two 4K HDR"), "dune part two");
        assert_eq!(
            normalize_title("The Batman (2022) WEB-DL x265"),
            "the batman"
        );
        assert_eq!(strip_year("Title (2010)"), ("Title".into(), Some(2010)));
        assert_eq!(strip_year("No year"), ("No year".into(), None));
    }

    #[test]
    fn episode_parsing_both_shapes() {
        let obj = serde_json::json!({"info": {"name": "X"}, "episodes": {
            "1": [{"id": "11", "episode_num": "1", "season": 1}, {"id": 12, "episode_num": 2}],
            "2": [{"id": "21", "episode_num": 1.0}]}});
        let mut e = parse_episodes(&obj);
        e.sort_by_key(|e| (e.season, e.episode));
        assert_eq!(
            e.iter()
                .map(|e| (e.season, e.episode, e.id.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, 1, "11"), (1, 2, "12"), (2, 1, "21")]
        );
        let arr = serde_json::json!({"episodes": [[{"id": "5", "episode_num": 1, "season": 3}]]});
        assert_eq!(parse_episodes(&arr)[0].season, 3);
    }

    #[test]
    fn matching_like_python() {
        let cat: Vec<(i64, String)> = vec![
            (1, "The Batman (2022)".into()),
            (2, "Batman Begins (2005)".into()),
            (3, "The Batman (1989)".into()),
            (4, "Batman (2099)".into()),
            (5, "Inception (2010)".into()),
        ];
        // string: every title containing the term
        let cat = prepare(&cat);
        assert_eq!(match_term("batman", &cat, false).len(), 4);
        // fuzzy: best single match, newest year on a tie, no future years
        assert_eq!(
            match_term("the batman", &cat, true),
            vec![(1, "The Batman (2022)".to_string())]
        );
        assert!(
            match_term("batman", &cat, true)
                .iter()
                .all(|(id, _)| *id != 4)
        );
        assert!(
            match_term("incep", &cat, true).is_empty(),
            "words must be complete in fuzzy mode"
        );
        assert!(token_sort_ratio("batman the", "The Batman") > 99.0);
    }

    #[test]
    fn matching_ignores_numbers_accents_punctuation() {
        let cat = prepare(&[
            (1, "Dune: Part Three (2026)".to_string()),
            (2, "Amélie (2001)".to_string()),
            (3, "Rocky II (1979)".to_string()),
            (4, "Dune (2021)".to_string()),
            (5, "Dune (1984)".to_string()),
        ]);
        for fuzzy in [false, true] {
            for (term, id) in [
                ("Dune Part 3", 1),
                ("dune part three", 1),
                ("Dune: Part III", 1),
                ("Amelie", 2),
                ("Rocky 2", 3),
            ] {
                let m = match_term(term, &cat, fuzzy);
                assert!(
                    m.iter().any(|(i, _)| *i == id),
                    "{term} fuzzy={fuzzy}: {m:?}"
                );
            }
        }
        assert_eq!(
            match_term("Dune (1984)", &cat, true),
            vec![(5, "Dune (1984)".to_string())]
        );
        // A year in the term still finds a provider name without a year, in
        // both modes; another year is still no match.
        let nl = prepare(&[(7, "NL | Keuringsdienst van Waarde".to_string())]);
        for fuzzy in [false, true] {
            assert_eq!(
                match_term("Keuringsdienst van Waarde (2002)", &nl, fuzzy).len(),
                1,
                "fuzzy={fuzzy}"
            );
            assert!(
                match_term("Dune (1999)", &cat, fuzzy).is_empty(),
                "fuzzy={fuzzy}"
            );
        }
        assert!(
            match_term("the", &cat, true).is_empty() && match_term("!!", &cat, false).is_empty()
        );
    }
}
