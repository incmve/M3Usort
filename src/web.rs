//! HTTP layer: routing, guards, guest/admin pages, and the "blocked" pages shown
//! when the key is missing or wrong.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use askama::Template;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::auth::{self, ADMIN_COOKIE, LoginLimiter, SESSION_TTL, SessionSigner};
use crate::catalog;
use crate::crypto::MasterKey;
use crate::enrich;
use crate::library;
use crate::playlist;
use crate::settings as s;
use crate::setup::{self, Draft};
use crate::version::{self, SharedStatus, UpdateStatus};

// ------------------------------------------------------------------ state

#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    pub key: Arc<MasterKey>,
    pub update: SharedStatus,
    pub http: reqwest::Client,
    pub signer: Arc<SessionSigner>,
    pub limiter: Arc<LoginLimiter>,
    /// A fresh install accepts the setup wizard until this moment.
    pub setup_until: std::time::Instant,
    pub draft: Arc<Mutex<Option<(String, Draft)>>>,
    pub catalog_running: Arc<AtomicBool>,
    pub vod_running: Arc<AtomicBool>,
    pub playlist_running: Arc<AtomicBool>,
    pub enrich_provider_running: Arc<AtomicBool>,
    pub enrich_tmdb_running: Arc<AtomicBool>,
    /// Cached Jellyfin library snapshot (5 minutes).
    pub jellyfin: Arc<tokio::sync::Mutex<Option<Arc<crate::jellyfin::Snapshot>>>>,
    /// Last Gluetun answer (1 minute).
    pub gluetun: crate::gluetun::Cache,
    setup_done: Arc<AtomicBool>,
}

impl AppState {
    pub async fn new(db: SqlitePool, key: MasterKey, update: SharedStatus) -> anyhow::Result<Self> {
        let setup_done = s::setup_completed(&db).await?;
        let limiter = Arc::new(LoginLimiter::new(db.clone()));
        let setup_until = std::time::Instant::now() + crate::setup::SETUP_WINDOW;
        if !setup_done {
            let until = crate::localtime::now()
                .checked_add(jiff::SignedDuration::from_secs(
                    crate::setup::SETUP_WINDOW.as_secs() as i64,
                ))
                .map(|z| z.strftime("%H:%M").to_string())
                .unwrap_or_default();
            tracing::warn!(
                "Setup not finished. The setup page is open until {until} ({} minutes); missed it? Restart the container.",
                crate::setup::SETUP_WINDOW.as_secs() / 60
            );
        }
        Ok(Self {
            signer: Arc::new(SessionSigner::new(*key.session_key())),
            key: Arc::new(key),
            db,
            update,
            http: crate::integrations::http_client()?,
            limiter,
            setup_until,
            draft: Arc::new(Mutex::new(None)),
            catalog_running: Arc::new(AtomicBool::new(false)),
            vod_running: Arc::new(AtomicBool::new(false)),
            playlist_running: Arc::new(AtomicBool::new(false)),
            enrich_provider_running: Arc::new(AtomicBool::new(false)),
            enrich_tmdb_running: Arc::new(AtomicBool::new(false)),
            jellyfin: Arc::new(tokio::sync::Mutex::new(None)),
            gluetun: Arc::new(tokio::sync::Mutex::new(None)),
            setup_done: Arc::new(AtomicBool::new(setup_done)),
        })
    }

    pub fn is_setup_done(&self) -> bool {
        self.setup_done.load(Ordering::SeqCst)
    }

    pub fn mark_setup_done(&self) {
        self.setup_done.store(true, Ordering::SeqCst);
    }

    /// A valid admin session. From outside only one made with a code.
    pub async fn is_admin(&self, headers: &HeaderMap) -> bool {
        let Some(cookie) = auth::read_cookie(headers, ADMIN_COOKIE) else {
            return false;
        };
        let generation = s::session_generation(&self.db).await.unwrap_or(-1);
        match self.signer.verify(cookie, generation) {
            Some(with_code) => with_code || !crate::access::is_outside(headers),
            None => false,
        }
    }
}

/// Data every page's layout needs.
#[derive(Clone)]
pub struct Page {
    pub title: String,
    pub version: String,
    pub is_admin: bool,
    pub show_nav: bool,
    /// Login pages from outside: only the name and "Log in" in the header.
    pub minimal_nav: bool,
    /// User logged in from outside ("" otherwise): "Log out" in the header.
    pub user: String,
    /// That user came through the reverse proxy's login (no local logout).
    pub user_via_proxy: bool,
    /// The Discover page is switched on (menu item).
    pub discover: bool,
    /// What this visitor may open (everything for the admin).
    pub rights: crate::guests::Rights,
}

impl Page {
    pub fn new(title: &str) -> Self {
        Self {
            title: title.into(),
            version: version::version_line(),
            is_admin: false,
            show_nav: false,
            minimal_nav: false,
            user: crate::users::viewer().name,
            user_via_proxy: crate::users::viewer().proxy,
            rights: crate::guests::rights(),
            discover: crate::tmdbfeat::discover(),
        }
    }
    /// Login steps from outside: no menu, no version.
    pub fn login(title: &str) -> Self {
        let mut page = Self {
            show_nav: true,
            minimal_nav: true,
            ..Self::new(title)
        };
        page.version.clear();
        page
    }
    pub fn admin(title: &str) -> Self {
        Self::nav(title, true)
    }
    pub fn nav(title: &str, is_admin: bool) -> Self {
        let mut page = Self {
            is_admin,
            show_nav: true,
            ..Self::new(title)
        };
        if is_admin {
            page.rights = crate::guests::Rights::ALL;
        }
        page
    }
}

pub fn render_page(t: impl Template) -> Response {
    render(t)
}

fn render(t: impl Template) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("template error: {e}"),
        )
            .into_response(),
    }
}

// ------------------------------------------------------------------ routers

pub fn app_router(state: AppState) -> Router {
    let admin = Router::new()
        .route("/", get(admin_page))
        .route("/password", post(change_admin_password))
        .route("/playlist-password", post(change_playlist_password))
        .route("/credentials", post(show_credentials))
        .route("/notifications", get(notify_page).post(notify_save))
        .route("/api/secret", post(reveal_secret))
        .route(
            "/settings/{step}",
            get(setup::admin_section).post(setup::admin_section_save),
        )
        .route("/playlist/groups", get(groups_page).post(groups_save))
        .route("/playlist/custom", get(custom_page).post(custom_save))
        .route("/playlist/custom/add-group", post(custom_add_group))
        .route("/playlist/custom/add", post(custom_add_one))
        .route("/logout", post(logout))
        .route("/api/gluetun", get(gluetun_status))
        .route("/account/check", post(account_check))
        .route("/import/preview", post(import_preview))
        .route("/import/apply", post(import_apply))
        .route("/backups", get(backups_page))
        .route("/users", get(crate::users::users_page))
        .route("/users/new", post(crate::users::user_new))
        .route("/users/mode", post(crate::users::mode_save))
        .route("/tmdb/connect", post(tmdb_connect))
        .route("/tmdb/disconnect", post(tmdb_disconnect))
        .route("/users/guests", post(crate::users::guest_rights_save))
        .route(
            "/users/admin-code",
            get(crate::users::admin_code_page).post(crate::users::admin_code_save),
        )
        .route("/users/{id}/{action}", post(crate::users::user_action))
        .route("/backups/run", post(backups_run))
        .route("/backups/download/{name}", get(backups_download))
        .route("/backups/delete/{name}", post(backups_delete))
        .route(
            "/backups/restore",
            post(backups_restore).layer(axum::extract::DefaultBodyLimit::max(RESTORE_MAX_BYTES)),
        )
        .route("/files", get(files_page))
        .route("/files/delete", post(files_delete))
        .route("/logs", get(logs_page))
        .route("/logs/download", get(logs_download))
        .route("/jellyfin", get(jellyfin_page))
        .route("/jellyfin/img/{id}", get(jellyfin_img))
        .route("/jellyfin/seasons/{id}", get(jellyfin_seasons))
        .route("/jellyfin/remove/{id}", post(jellyfin_remove))
        .route("/jellyfin/read/{id}", post(jellyfin_read))
        .route("/jellyfin/collections", get(collections_page))
        .route("/jellyfin/collections/new", post(collection_new))
        .route(
            "/jellyfin/collections/{id}/remove",
            post(collection_remove_item),
        )
        .route("/jellyfin/collections/{id}/delete", post(collection_delete))
        .route("/collections/movie/{sid}", post(collection_add_movie))
        .route(
            "/collections/movie/{sid}/remove",
            post(collection_remove_movie),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin));
    // Admin-only pages that keep their short paths (not under /admin).
    let admin_top = Router::new()
        .route("/library", get(library_page))
        .route("/vod/run", post(vod_run))
        .route("/enrich/{job}", post(enrich_run))
        .route("/enrich/search-mode", post(tmdb_search_mode))
        .route("/library/probe", post(probe_toggle))
        .route("/enrich/clear-title-ids", post(clear_title_ids))
        .route("/api/enrich-status", get(enrich_status))
        .route("/playlist", get(playlist_page))
        .route("/playlist/refresh", post(playlist_refresh))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin));

    Router::new()
        .route("/healthcheck", get(|| async { "ok" }))
        .route("/favicon.png", get(favicon))
        .route("/favicon.ico", get(favicon))
        .route("/api/version", get(api_version))
        .route("/api/version/check", post(api_version_check))
        .route("/", get(home))
        .route("/api/account", get(api_account))
        .route("/live", get(live_page))
        .route("/live/stream/{pos}", get(live_stream))
        .route("/api/live/status", get(api_live_status))
        .route("/static/mpegts.js", get(mpegts_js))
        .route("/movies", get(movies_page))
        .route("/series", get(series_page))
        .route("/new", get(new_page))
        .route("/catalog/refresh", post(catalog_refresh))
        .route("/library/movie/{id}", post(add_movie))
        .route("/library/series/{id}", post(add_series))
        .route("/wanted", get(wanted_page).post(wanted_add))
        .route("/discover", get(discover_page))
        .route("/tmdb/callback", get(tmdb_callback))
        .route("/wanted/{id}/delete", post(wanted_delete))
        .route("/movies/{id}", get(movie_detail))
        .route("/series/{id}", get(series_detail))
        .route("/actor/{id}", get(actor_page))
        .route("/m3u/{file}", get(m3u_download))
        .route("/setup", get(setup::start))
        .route(
            "/setup/restore",
            post(setup::restore).layer(axum::extract::DefaultBodyLimit::max(RESTORE_MAX_BYTES)),
        )
        .route("/setup/summary", get(setup::summary))
        .route("/setup/import", post(setup::import_python))
        .route("/setup/finish", post(setup::finish))
        .route(
            "/setup/{step}",
            get(setup::show_step).post(setup::submit_step),
        )
        .route("/img/{kind}/{id}", get(crate::imgproxy::serve))
        .route("/login", get(login_page).post(login))
        .route(
            "/login/password",
            get(crate::users::password_page).post(crate::users::password_save),
        )
        .route(
            "/login/setup",
            get(crate::users::setup_page).post(crate::users::setup_save),
        )
        .route(
            "/login/code",
            get(crate::users::code_page).post(crate::users::code_check),
        )
        .route("/logout", post(crate::users::logout))
        .nest("/admin", admin)
        .merge(admin_top)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::guests::gate,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::access::guest_gate,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), require_setup))
        .layer(middleware::from_fn(crate::access::real_ip))
        .with_state(state)
}

/// Until setup is finished, everything except the wizard redirects to it.
async fn require_setup(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let p = req.uri().path();
    let open =
        p == "/healthcheck" || p == "/api/version" || p == "/setup" || p.starts_with("/setup/");
    if !st.is_setup_done() && !open {
        return Redirect::to("/setup").into_response();
    }
    if !st.is_setup_done() && (p == "/setup" || p.starts_with("/setup/")) {
        let client = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|c| c.0.ip())
            .unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
        if let Some(closed) = crate::setup::gate(&st, client, req.headers()).await {
            return closed;
        }
    }
    next.run(req).await
}

/// Admin pages need a valid admin session. Guests need nothing (trusted).
async fn require_admin(State(st): State<AppState>, req: Request, next: Next) -> Response {
    if st.is_admin(req.headers()).await {
        next.run(req).await
    } else {
        Redirect::to("/login").into_response()
    }
}

// ------------------------------------------------------------------ guest pages

#[derive(Template)]
#[template(path = "home.html")]
struct HomeTpl {
    page: Page,
    update_banner: Option<(String, String, String)>,
    stats: catalog::Stats,
    running: bool,
    message: String,
    account: Option<crate::account::View>,
    /// Gluetun URL set and admin: the VPN card loads after the page.
    gluetun: bool,
}

#[derive(Template)]
#[template(path = "_account_tile.html")]
struct AccountTileTpl {
    account: Option<crate::account::View>,
}

/// The subscription tile, with connections fresh from the provider (≤ 30 s old).
async fn api_account(State(st): State<AppState>) -> Response {
    crate::account::fresh(&st).await;
    let mut r = render(AccountTileTpl {
        account: crate::account::view(&st.db).await,
    });
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    r
}

#[derive(Deserialize)]
struct HomeQuery {
    refreshed: Option<String>,
}

async fn home(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HomeQuery>,
) -> Response {
    let u = st.update.read().await.clone();
    let update_banner = match (u.latest, u.release_url) {
        (Some(latest), Some(url)) if u.update_available => Some((u.channel.clone(), latest, url)),
        _ => None,
    };
    let stats = match catalog::stats(&st.db).await {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("database error: {e}"),
            )
                .into_response();
        }
    };
    let is_admin = st.is_admin(&headers).await;
    let running = st.catalog_running.load(Ordering::SeqCst);
    let message = if q.refreshed.is_some() && running {
        "Catalog refresh started. This page shows the result when you reload it.".into()
    } else {
        String::new()
    };
    render(HomeTpl {
        page: Page::nav("M3Usort", is_admin),
        update_banner,
        stats,
        running,
        message,
        account: crate::account::view(&st.db).await,
        gluetun: is_admin
            && s::get(&st.db, s::GLUETUN_URL)
                .await
                .ok()
                .flatten()
                .is_some_and(|u| !u.trim().is_empty()),
    })
}

/// The dashboard's VPN card (admin only; the URL and IP are not for guests).
async fn gluetun_status(State(st): State<AppState>) -> Response {
    match crate::gluetun::status(&st).await {
        Some(v) => axum::Json(v).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// Start a catalog refresh in the background (guests may do this, as in Python).
async fn catalog_refresh(State(st): State<AppState>) -> Response {
    if !st.catalog_running.load(Ordering::SeqCst) {
        let st2 = st.clone();
        tokio::spawn(async move {
            // Started by hand: check the wanted list straight after.
            if catalog::refresh(&st2).await.is_ok() {
                library::check_wanted_now(&st2).await;
            }
        });
        // Give the task a moment to set the running flag before the redirect renders.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Redirect::to("/?refreshed=1").into_response()
}

// ------------------------------------------------------------------ library (guests may use all of this, as in Python)

#[derive(Serialize)]
struct AddResult {
    ok: bool,
    message: String,
}

/// Answer JSON to the page's fetch() call, or redirect back for plain form posts.
fn add_response(headers: &HeaderMap, r: anyhow::Result<String>) -> Response {
    let (ok, message) = match r {
        Ok(m) => (true, m),
        Err(e) => (false, format!("{e:#}")),
    };
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"));
    if wants_json {
        return Json(AddResult { ok, message }).into_response();
    }
    let back = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| reqwest::Url::parse(r).ok())
        .map(|u| u.path().to_string())
        .filter(|p| p.starts_with('/') && !p.starts_with("//"))
        .unwrap_or_else(|| "/".into());
    Redirect::to(&back).into_response()
}

/// Who is asking, for the log: "admin (ip)", "'name' (ip)",
/// "'name' via reverse proxy (ip)" or "guest (ip)".
async fn actor(st: &AppState, headers: &HeaderMap, ip: std::net::IpAddr) -> String {
    let who = if st.is_admin(headers).await {
        "admin".to_string()
    } else {
        let v = crate::users::viewer();
        match (v.name.is_empty(), v.proxy) {
            (true, _) => "guest".to_string(),
            (false, true) => format!("'{}' via reverse proxy", v.name),
            (false, false) => format!("'{}'", v.name),
        }
    };
    format!("{who} ({ip})")
}

async fn add_movie(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    let by = actor(&st, &headers, addr.ip()).await;
    let r = library::BY
        .scope(by, library::add_movie(&st, id, "add"))
        .await;
    if r.is_ok() {
        let mut log = library::RunLog::default();
        library::refresh_jellyfin(&st, &mut log).await;
    }
    add_response(&headers, r)
}

async fn add_series(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    let by = actor(&st, &headers, addr.ip()).await;
    let r = library::BY
        .scope(by, library::add_series(&st, id, "add"))
        .await;
    if matches!(r, Ok((_, n)) if n > 0) {
        let mut log = library::RunLog::default();
        library::refresh_jellyfin(&st, &mut log).await;
    }
    add_response(&headers, r.map(|(m, _)| m))
}

#[derive(Template)]
#[template(path = "library.html")]
struct LibraryTpl {
    page: Page,
    message: String,
    wanted_count: usize,
    movies: Vec<MovieRow>,
    series: Vec<SeriesRow>,
    ids: enrich::IdCounts,
    last_run: String,
    last_run_failed: bool,
    running: bool,
    scheduler_on: bool,
    folders_missing: Vec<&'static str>,
    enrich_provider: enrich::JobStatus,
    enrich_tmdb: enrich::JobStatus,
    has_tmdb_key: bool,
    tmdb_parallel: usize,
    /// off | year | year_title
    tmdb_search: String,
    /// Jellyfin probing: on, (new waiting, existing waiting, done), Jellyfin set up
    probe_on: bool,
    probe_status: crate::probe::Status,
    has_jellyfin: bool,
}

/// (id, kind, term, created_at, last_check, found_at, found_names)
type WantedDbRow = (
    i64,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Clone)]
pub struct WantedRow {
    pub id: i64,
    pub kind: String,
    pub term: String,
    pub created: String,
    pub last_check: String,
    /// A VOD run looked for it at least once.
    pub checked: bool,
    pub note: String,
    /// TMDB poster (small) when picked from TMDB.
    pub poster: String,
    /// "comes out 2026-12-18" or "".
    pub coming: String,
}

/// (series_id, in_catalog, folder, episodes, last_sync, last_error)
type SeriesDbRow = (i64, bool, String, i64, Option<i64>, Option<String>);

pub struct MovieRow {
    pub id: i64,
    pub folder: String,
    pub added: String,
    pub via: String,
    pub in_catalog: bool,
}

pub struct SeriesRow {
    pub id: i64,
    pub in_catalog: bool,
    pub folder: String,
    pub episodes: i64,
    pub last_sync: String,
    pub error: String,
}

#[derive(Deserialize)]
struct MsgQuery {
    msg: Option<String>,
}

async fn library_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MsgQuery>,
) -> Response {
    let r = async {
        let date = crate::localtime::date;
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wanted WHERE found_at IS NULL")
            .fetch_one(&st.db)
            .await?;
        let movies: Vec<(i64, String, i64, String, bool)> = sqlx::query_as(
            "SELECT l.stream_id, l.folder, l.added_at, l.via, m.stream_id IS NOT NULL
             FROM library_movies l LEFT JOIN movies m ON m.stream_id = l.stream_id
             ORDER BY l.folder COLLATE NOCASE",
        )
        .fetch_all(&st.db)
        .await?;
        let movies = movies
            .into_iter()
            .map(|(id, folder, added, via, in_catalog)| MovieRow {
                id,
                folder,
                added: date(added),
                via: match via.as_str() {
                    "adopted" => "existing folder".into(),
                    "wanted" => "wanted".into(),
                    _ => "added".into(),
                },
                in_catalog,
            })
            .collect();
        let series: Vec<SeriesDbRow> = sqlx::query_as(
            "SELECT l.series_id, s.series_id IS NOT NULL, l.folder, l.episodes, l.last_sync, l.last_error
             FROM library_series l LEFT JOIN series s ON s.series_id = l.series_id
             ORDER BY l.last_error IS NULL, l.folder COLLATE NOCASE",
        )
        .fetch_all(&st.db)
        .await?;
        let series = series
            .into_iter()
            .map(|(id, in_catalog, folder, episodes, sync, err)| SeriesRow {
                id,
                in_catalog,
                folder,
                episodes,
                last_sync: sync.map(catalog::ago).unwrap_or_else(|| "pending".into()),
                error: err.unwrap_or_default(),
            })
            .collect();
        let last: Option<(i64, i64, Option<String>)> =
            sqlx::query_as("SELECT started, ok, message FROM vod_runs WHERE finished IS NOT NULL ORDER BY id DESC LIMIT 1")
                .fetch_optional(&st.db)
                .await?;
        let mut folders_missing = Vec::new();
        if s::get(&st.db, s::MOVIES_DIR).await?.unwrap_or_default().is_empty() {
            folders_missing.push("movies");
        }
        if s::get(&st.db, s::SERIES_DIR).await?.unwrap_or_default().is_empty() {
            folders_missing.push("series");
        }
        let scheduler_on = s::get(&st.db, s::VOD_SCHEDULER_ENABLED).await?.as_deref() == Some("1");
        anyhow::Ok((pending, movies, series, last, folders_missing, scheduler_on))
    }
    .await;
    let (pending, movies, series, last, folders_missing, scheduler_on) = match r {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("database error: {e}"),
            )
                .into_response();
        }
    };
    render(LibraryTpl {
        page: Page::nav("Library", st.is_admin(&headers).await),
        message: q.msg.unwrap_or_default(),
        wanted_count: usize::try_from(pending).unwrap_or(0),
        movies,
        series,
        ids: enrich::id_counts(&st.db).await.unwrap_or_default(),
        last_run: last
            .as_ref()
            .map(|(t, _, m)| {
                format!(
                    "{} — {}",
                    catalog::ago(*t),
                    short(&m.clone().unwrap_or_default(), 300)
                )
            })
            .unwrap_or_else(|| "never".into()),
        last_run_failed: last.is_some_and(|l| l.1 == 0),
        running: st.vod_running.load(Ordering::SeqCst),
        scheduler_on,
        folders_missing,
        enrich_provider: enrich::job_status(&st, enrich::JOB_PROVIDER).await,
        enrich_tmdb: enrich::job_status(&st, enrich::JOB_TMDB).await,
        probe_on: crate::probe::enabled(&st.db).await,
        probe_status: crate::probe::status(&st.db).await,
        has_jellyfin: crate::jellyfin::conn(&st).await.is_some(),
        tmdb_parallel: enrich::TMDB_PARALLEL,
        tmdb_search: crate::tmdbmatch::mode(&st.db).await,
        has_tmdb_key: s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY)
            .await
            .ok()
            .flatten()
            .is_some(),
    })
}

#[derive(Template)]
#[template(path = "wanted.html")]
struct WantedTpl {
    page: Page,
    message: String,
    wanted_movies: Vec<WantedRow>,
    wanted_series: Vec<WantedRow>,
    found: Vec<WantedRow>,
    /// A new term looks like one already on the list: ask first.
    confirm: Option<WantedConfirm>,
    pick: Option<WantedPick>,
    /// Searching TMDB is on (the input says so).
    tmdb_search: bool,
}

pub struct WantedConfirm {
    kind: String,
    term: String,
    /// (term on the list, "on the wanted list" / "found on 12-12-2026")
    similar: Vec<(String, String)>,
    /// Carried along when the title was picked from TMDB.
    tmdb: String,
    poster: String,
    release: String,
    /// Where "Add anyway" / "Cancel" go (the Discover page or /wanted).
    back: String,
}

/// "Which one do you mean?" after a TMDB search.
pub struct WantedPick {
    kind: String,
    term: String,
    hits: Vec<crate::tmdbfeat::Hit>,
}

/// Wanted list: for guests too (the Library page is admin-only).
async fn wanted_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MsgQuery>,
) -> Response {
    wanted_render(&st, &headers, q.msg.unwrap_or_default(), None).await
}

async fn wanted_render(
    st: &AppState,
    headers: &HeaderMap,
    message: String,
    confirm: Option<WantedConfirm>,
) -> Response {
    wanted_render_with(st, headers, message, confirm, None).await
}

async fn wanted_render_with(
    st: &AppState,
    headers: &HeaderMap,
    message: String,
    confirm: Option<WantedConfirm>,
    pick: Option<WantedPick>,
) -> Response {
    let rows: Vec<WantedDbRow> = match sqlx::query_as(
        "SELECT id, kind, term, created_at, last_check, found_at, found_names, poster, release FROM wanted ORDER BY id DESC LIMIT 300",
    )
    .fetch_all(&st.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("database error: {e}"),
            )
                .into_response();
        }
    };
    let date = crate::localtime::date;
    let (mut movies, mut series, mut found) = (Vec::new(), Vec::new(), Vec::new());
    for (id, kind, term, created, check, found_at, names, poster, release) in rows {
        let row = WantedRow {
            id,
            kind,
            term,
            created: date(created),
            checked: check.is_some(),
            last_check: check.map(catalog::ago).unwrap_or_else(|| "not yet".into()),
            note: names.unwrap_or_default(),
            poster: poster.unwrap_or_default(),
            coming: crate::tmdbfeat::coming(release.as_deref().unwrap_or("")),
        };
        if let Some(f) = found_at {
            found.push(WantedRow {
                last_check: date(f),
                ..row
            });
        } else if row.kind == "movie" {
            movies.push(row);
        } else {
            series.push(row);
        }
    }
    render(WantedTpl {
        page: Page::nav("Wanted", st.is_admin(headers).await),
        message,
        wanted_movies: movies,
        wanted_series: series,
        found,
        confirm,
        pick,
        tmdb_search: crate::tmdbfeat::wanted_search(),
    })
}

#[derive(Deserialize)]
struct WantedForm {
    kind: String,
    term: String,
    /// "Add anyway" after the similar-titles question.
    #[serde(default)]
    confirm: String,
    /// Picked from the TMDB search.
    #[serde(default)]
    tmdb: String,
    #[serde(default)]
    poster: String,
    #[serde(default)]
    release: String,
    /// "Add my text as it is" (skip the TMDB search).
    #[serde(default)]
    text: String,
    /// Where to go afterwards (the Discover page), else /wanted.
    #[serde(default)]
    back: String,
}

async fn wanted_add(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(f): Form<WantedForm>,
) -> Response {
    let term: String = f.term.trim().chars().take(200).collect();
    let kind = if f.kind == "series" {
        "series"
    } else {
        "movie"
    };
    let long_enough = term.chars().filter(|c| c.is_alphanumeric()).count() >= 2;
    let tmdb: String = f
        .tmdb
        .trim()
        .chars()
        .filter(char::is_ascii_digit)
        .take(12)
        .collect();
    // TMDB images only; anything else is dropped.
    let poster = Some(f.poster.trim())
        .filter(|p| p.starts_with("https://image.tmdb.org/") && p.len() < 200)
        .unwrap_or("")
        .to_string();
    let release: String = f.release.trim().chars().take(10).collect();
    let back = if f.back.starts_with("/discover") && !f.back.contains("//") {
        f.back.clone()
    } else {
        "/wanted".to_string()
    };
    // Search TMDB first: pick the right title.
    if long_enough
        && crate::tmdbfeat::wanted_search()
        && tmdb.is_empty()
        && f.text != "1"
        && f.confirm != "1"
    {
        match crate::tmdbfeat::search(&st, kind == "movie", &term).await {
            Ok(hits) if !hits.is_empty() => {
                return wanted_render_with(
                    &st,
                    &headers,
                    String::new(),
                    None,
                    Some(WantedPick {
                        kind: kind.to_string(),
                        term,
                        hits,
                    }),
                )
                .await;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("TMDB search for the wanted list failed: {e}"),
        }
    }
    if long_enough {
        let rows: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT term, found_at, tmdb_id FROM wanted WHERE kind = ? ORDER BY id DESC",
        )
        .bind(kind)
        .fetch_all(&st.db)
        .await
        .unwrap_or_default();
        use crate::library::{Likeness, likeness};
        // Same TMDB title still being searched for: nothing to ask.
        if !tmdb.is_empty()
            && let Some((t, _, _)) = rows
                .iter()
                .find(|(_, f, id)| f.is_none() && id.as_deref() == Some(tmdb.as_str()))
        {
            return redirect_with_msg(&back, &format!("'{t}' is already on the wanted list."));
        }
        // The same title still being searched for: nothing to ask.
        if let Some((t, _, _)) = rows
            .iter()
            .find(|(t, f, _)| f.is_none() && likeness(&term, t) == Likeness::Same)
        {
            return redirect_with_msg(&back, &format!("'{t}' is already on the wanted list."));
        }
        if f.confirm != "1" {
            let similar: Vec<(String, String)> = rows
                .iter()
                .filter(|(t, _, _)| likeness(&term, t) != Likeness::Different)
                .take(10)
                .map(|(t, found, _)| {
                    let state = match found {
                        Some(at) => format!("found on {}", crate::localtime::date(*at)),
                        None => "on the wanted list".to_string(),
                    };
                    (t.clone(), state)
                })
                .collect();
            if !similar.is_empty() {
                let confirm = WantedConfirm {
                    kind: kind.to_string(),
                    term,
                    similar,
                    tmdb,
                    poster,
                    release,
                    back: back.clone(),
                };
                return wanted_render(&st, &headers, String::new(), Some(confirm)).await;
            }
        }
    }
    let msg = if !long_enough {
        "Type at least 2 letters or digits.".to_string()
    } else {
        match sqlx::query(
            "INSERT INTO wanted (kind, term, created_at, tmdb_id, poster, release)
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(kind)
        .bind(&term)
        .bind(catalog::now_secs())
        .bind(Some(&tmdb).filter(|t| !t.is_empty()))
        .bind(Some(&poster).filter(|t| !t.is_empty()))
        .bind(Some(&release).filter(|t| !t.is_empty()))
        .execute(&st.db)
        .await
        {
            Ok(r) if r.rows_affected() == 0 => format!("'{term}' is already on the wanted list."),
            Ok(_) => {
                let by = actor(&st, &headers, addr.ip()).await;
                tracing::info!("Wanted added: {term} ({kind}) — by {by}");
                format!("'{term}' added. It is searched on the next VOD run.")
            }
            Err(e) => format!("Saving failed: {e}"),
        }
    };
    redirect_with_msg(&back, &msg)
}

#[derive(Deserialize)]
struct DiscoverQuery {
    #[serde(default)]
    list: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    msg: Option<String>,
}

pub struct DiscoverItem {
    hit: crate::tmdbfeat::Hit,
    /// "library" | "provider" | "wanted" | "none"
    state: &'static str,
    /// Catalog id for the Add button (state "provider").
    item_id: i64,
    coming: String,
}

#[derive(Template)]
#[template(path = "discover.html")]
struct DiscoverTpl {
    page: Page,
    message: String,
    list: String,
    kind: String,
    items: Vec<DiscoverItem>,
    error: String,
    pageno: u32,
    pages: u32,
    /// Path + query of this page, for coming back after "+ Wanted".
    here: String,
}

async fn discover_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    if !crate::tmdbfeat::discover() {
        return (StatusCode::NOT_FOUND, "Discover is switched off").into_response();
    }
    let is_movie = q.kind != "series";
    let list = match q.list.as_str() {
        "popular" | "soon" => q.list.clone(),
        _ => "trending".to_string(),
    };
    let pageno = q.page.unwrap_or(1).clamp(1, 20);
    let kind = if is_movie { "movie" } else { "series" };
    let (hits, pages, error) =
        match crate::tmdbfeat::discover_list(&st, &list, is_movie, pageno).await {
            Ok((h, p)) => (h, p, String::new()),
            Err(e) => (Vec::new(), 1, format!("TMDB didn't answer: {e}")),
        };
    let mut items = Vec::new();
    for hit in hits {
        let (cat_sql, lib_sql) = if is_movie {
            (
                "SELECT stream_id FROM movies WHERE tmdb_id = ? ORDER BY stream_id DESC LIMIT 1",
                "SELECT 1 FROM library_movies lm JOIN movies m USING (stream_id) WHERE m.tmdb_id = ? LIMIT 1",
            )
        } else {
            (
                "SELECT series_id FROM series WHERE tmdb_id = ? ORDER BY series_id DESC LIMIT 1",
                "SELECT 1 FROM library_series ls JOIN series x USING (series_id) WHERE x.tmdb_id = ? LIMIT 1",
            )
        };
        let in_lib: Option<i64> = sqlx::query_scalar(lib_sql)
            .bind(&hit.tmdb_id)
            .fetch_optional(&st.db)
            .await
            .ok()
            .flatten();
        let at_provider: Option<i64> = sqlx::query_scalar(cat_sql)
            .bind(&hit.tmdb_id)
            .fetch_optional(&st.db)
            .await
            .ok()
            .flatten();
        let wanted: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM wanted WHERE kind = ? AND tmdb_id = ? AND found_at IS NULL LIMIT 1",
        )
        .bind(kind)
        .bind(&hit.tmdb_id)
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten();
        let (state, item_id) = if in_lib.is_some() {
            ("library", at_provider.unwrap_or(0))
        } else if let Some(id) = at_provider {
            ("provider", id)
        } else if wanted.is_some() {
            ("wanted", 0)
        } else {
            ("none", 0)
        };
        let coming = crate::tmdbfeat::coming(&hit.release);
        items.push(DiscoverItem {
            hit,
            state,
            item_id,
            coming,
        });
    }
    let here = format!("/discover?list={list}&kind={kind}&page={pageno}");
    render(DiscoverTpl {
        page: Page::nav("Discover", st.is_admin(&headers).await),
        message: q.msg.unwrap_or_default(),
        list,
        kind: kind.to_string(),
        items,
        error,
        pageno,
        pages,
        here,
    })
}

/// Admin → Settings → TMDB → "Connect TMDB account": off to TMDB to approve.
async fn tmdb_connect(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|h| !h.is_empty() && !h.contains('/'))
        .unwrap_or("localhost");
    let scheme = if crate::access::is_https(&headers) {
        "https"
    } else {
        "http"
    };
    let back = format!("{scheme}://{host}/tmdb/callback");
    match crate::tmdbfeat::connect_url(&st, &back).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => redirect_with_msg("/admin/settings/5", &format!("Connecting failed: {e}")),
    }
}

async fn tmdb_disconnect(State(st): State<AppState>) -> Response {
    crate::tmdbfeat::disconnect(&st).await;
    Redirect::to("/admin/settings/5").into_response()
}

#[derive(Deserialize)]
struct TmdbCallback {
    #[serde(default)]
    request_token: String,
    #[serde(default)]
    approved: String,
    #[serde(default)]
    denied: String,
}

/// TMDB sends the browser back here after approving (or denying).
async fn tmdb_callback(State(st): State<AppState>, Query(q): Query<TmdbCallback>) -> Response {
    let text = if q.denied == "true" || q.approved != "true" || q.request_token.is_empty() {
        "Not connected: the request was not approved on TMDB.".to_string()
    } else {
        match crate::tmdbfeat::finish_connect(&st, &q.request_token).await {
            Ok(name) => format!("Connected to TMDB as {name}."),
            Err(e) => format!("Not connected: {e}"),
        }
    };
    // A plain page with a link: the admin cookie isn't sent on this cross-site
    // return, but it is when the user clicks on.
    let body = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\"><title>TMDB</title>\
         <body style=\"font-family:system-ui;background:#16181d;color:#ddd;padding:2rem\"><p>{}</p>\
         <p><a style=\"color:#7cc4ff\" href=\"/admin/settings/5\">Back to Settings → TMDB</a></p>",
        html_escape(&text)
    );
    axum::response::Html(body).into_response()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn wanted_delete(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let term: Option<String> = sqlx::query_scalar("SELECT term FROM wanted WHERE id = ?")
        .bind(id)
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten();
    let _ = sqlx::query("DELETE FROM wanted WHERE id = ?")
        .bind(id)
        .execute(&st.db)
        .await;
    if let Some(t) = term {
        let by = actor(&st, &headers, addr.ip()).await;
        tracing::info!("Wanted removed: {t} — by {by}");
    }
    redirect_with_msg("/wanted", "Removed from the wanted list.")
}

/// "Start download now" on the Library page (admin only). Refused while a run is busy
/// or within 5 minutes of the last one (Python had a 300 s cooldown in the browser).
async fn vod_run(State(st): State<AppState>) -> Response {
    let last: Option<i64> = sqlx::query_scalar("SELECT MAX(started) FROM vod_runs")
        .fetch_one(&st.db)
        .await
        .unwrap_or(None);
    let wait = last
        .map(|t| 300 - (catalog::now_secs() - t))
        .filter(|w| *w > 0);
    if st.vod_running.load(Ordering::SeqCst) {
        return redirect_with_msg("/library", "A VOD run is already busy.");
    }
    if let Some(w) = wait {
        return redirect_with_msg(
            "/library",
            &format!(
                "Last run was less than 5 minutes ago. Try again in {} s.",
                w
            ),
        );
    }
    let st2 = st.clone();
    tokio::spawn(async move {
        let _ = library::run_vod_job(&st2, true).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    redirect_with_msg(
        "/library",
        "VOD run started. Reload this page to see the result.",
    )
}

/// Cap a stored run message for display (details are in the container log).
fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}… (full details in the container log)",
            s.chars().take(max).collect::<String>()
        )
    }
}

fn redirect_with_err(path: &str, err: &str) -> Response {
    let q: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("err", err)
        .finish();
    let sep = if path.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{path}{sep}{q}")).into_response()
}

fn redirect_with_msg(path: &str, msg: &str) -> Response {
    let q: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("msg", msg)
        .finish();
    let sep = if path.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{path}{sep}{q}")).into_response()
}

// ------------------------------------------------------------------ detail pages

#[derive(Template)]
#[template(path = "detail.html")]
struct DetailTpl {
    page: Page,
    is_movie: bool,
    id: i64,
    name: String,
    image: String,
    fallback: String,
    category: String,
    rating: String,
    added: String,
    plot: String,
    tmdb_id: String,
    imdb_id: String,
    seasons: Option<i64>,
    status: String,
    cast: Vec<(i64, String, String)>,
    in_library: bool,
    library_note: String,
    has_tmdb_key: bool,
    message: String,
    error: String,
    /// Admin, movie in the library, Jellyfin set up: the Collections box.
    collections: Option<CollBox>,
}

/// The Collections box on a movie's page.
struct CollBox {
    /// (collection id, name, waiting for Jellyfin)
    member: Vec<(String, String, bool)>,
    /// Collections it can still be added to: (id, name).
    choices: Vec<(String, String)>,
    waiting_any: bool,
    error: String,
}

#[derive(Deserialize, Default)]
struct DetailQuery {
    msg: Option<String>,
    err: Option<String>,
}

async fn coll_box(st: &AppState, folder: &str) -> CollBox {
    let all = match crate::jfcollections::list(st, false).await {
        Ok(v) => v,
        Err(e) => {
            return CollBox {
                member: Vec::new(),
                choices: Vec::new(),
                waiting_any: false,
                error: e,
            };
        }
    };
    let jf_id = crate::jfcollections::movie_id(st, folder)
        .await
        .ok()
        .flatten();
    let pending = crate::jfcollections::pending_for(&st.db, folder).await;
    let mut member: Vec<(String, String, bool)> = Vec::new();
    for c in all.iter() {
        if jf_id
            .as_deref()
            .is_some_and(|id| c.movies.iter().any(|m| m.id == id))
        {
            member.push((c.id.clone(), c.name.clone(), false));
        } else if pending.iter().any(|p| p.0 == c.id) {
            member.push((c.id.clone(), c.name.clone(), true));
        }
    }
    let choices = all
        .iter()
        .filter(|c| !member.iter().any(|m| m.0 == c.id))
        .map(|c| (c.id.clone(), c.name.clone()))
        .collect();
    CollBox {
        waiting_any: member.iter().any(|m| m.2),
        member,
        choices,
        error: String::new(),
    }
}

/// (name, image, poster, category, rating, added, plot, tmdb_id, imdb_id, seasons, status)
type DetailRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<f64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

async fn detail(
    st: AppState,
    headers: HeaderMap,
    kind: catalog::Kind,
    id: i64,
    q: DetailQuery,
) -> Response {
    enrich::ensure_details(&st, kind, id).await;
    let is_movie = kind == catalog::Kind::Movie;
    let r = async {
        let row: Option<DetailRow> = if is_movie {
            sqlx::query_as(
                "SELECT t.name, t.icon, t.poster, c.name, t.rating, t.added, t.plot, t.tmdb_id, t.imdb_id, NULL, NULL
                 FROM movies t LEFT JOIN categories c ON c.kind = 'movie' AND c.id = t.category_id WHERE t.stream_id = ?",
            )
        } else {
            sqlx::query_as(
                "SELECT t.name, t.cover, t.poster, c.name, t.rating, t.added, t.plot, t.tmdb_id, t.imdb_id, t.seasons, t.status
                 FROM series t LEFT JOIN categories c ON c.kind = 'series' AND c.id = t.category_id WHERE t.series_id = ?",
            )
        }
        .bind(id)
        .fetch_optional(&st.db)
        .await?;
        let cast: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT person_id, name, COALESCE(character, '') FROM cast_members WHERE kind = ? AND item_id = ? ORDER BY ord",
        )
        .bind(kind.as_str())
        .bind(id)
        .fetch_all(&st.db)
        .await?;
        let lib: Option<(String, Option<i64>)> = if is_movie {
            sqlx::query_as("SELECT folder, NULL FROM library_movies WHERE stream_id = ?")
        } else {
            sqlx::query_as("SELECT folder, episodes FROM library_series WHERE series_id = ?")
        }
        .bind(id)
        .fetch_optional(&st.db)
        .await?;
        let has_key = s::get_secret(&st.db, &st.key, s::SECRET_TMDB_API_KEY).await?.is_some();
        anyhow::Ok((row, cast, lib, has_key))
    }
    .await;
    let (row, cast, lib, has_tmdb_key) = match r {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("database error: {e}"),
            )
                .into_response();
        }
    };
    let Some((
        name,
        icon,
        poster,
        category,
        rating,
        added,
        plot,
        tmdb_id,
        imdb_id,
        seasons,
        status,
    )) = row
    else {
        return (StatusCode::NOT_FOUND, "Not in the catalog (anymore).").into_response();
    };
    let icon = icon.filter(|i| !i.is_empty());
    let poster = poster.filter(|p| !p.is_empty());
    // Detail page: prefer the TMDB poster (sharper, never a dead provider URL).
    let image = poster.clone().or_else(|| icon.clone()).unwrap_or_default();
    let fallback = if poster.is_some() {
        icon.unwrap_or_default()
    } else {
        String::new()
    };
    let ikind = if is_movie {
        catalog::Kind::Movie
    } else {
        catalog::Kind::Series
    };
    let image = crate::imgproxy::shown(ikind, id, &image, false);
    let fallback = crate::imgproxy::shown(ikind, id, &fallback, true);
    let is_admin = st.is_admin(&headers).await;
    let collections = match (&lib, is_movie && is_admin) {
        (Some((folder, _)), true) if crate::jellyfin::conn(&st).await.is_some() => {
            Some(coll_box(&st, folder).await)
        }
        _ => None,
    };
    render(DetailTpl {
        page: Page::nav(&name, is_admin),
        message: q.msg.unwrap_or_default(),
        error: q.err.unwrap_or_default(),
        collections,
        is_movie,
        id,
        name,
        image,
        fallback,
        category: category.unwrap_or_default(),
        rating: rating
            .filter(|r| *r > 0.0)
            .map(|r| format!("{r:.1}"))
            .unwrap_or_default(),
        added: added
            .filter(|a| *a > 0)
            .map(crate::localtime::date)
            .unwrap_or_default(),
        plot: plot.unwrap_or_default(),
        tmdb_id: tmdb_id.unwrap_or_default(),
        imdb_id: imdb_id.unwrap_or_default(),
        seasons,
        status: status.unwrap_or_default(),
        cast,
        in_library: lib.is_some(),
        library_note: match lib {
            Some((folder, Some(n))) => format!("In library as '{folder}' ({n} episodes)"),
            Some((folder, None)) => format!("In library as '{folder}'"),
            None => String::new(),
        },
        has_tmdb_key,
    })
}

async fn movie_detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<DetailQuery>,
) -> Response {
    detail(st, headers, catalog::Kind::Movie, id, q).await
}

async fn series_detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<DetailQuery>,
) -> Response {
    detail(st, headers, catalog::Kind::Series, id, q).await
}

#[derive(Template)]
#[template(path = "actor.html")]
struct ActorTpl {
    page: Page,
    name: String,
    person_id: i64,
    movies: Vec<catalog::Item>,
    series: Vec<catalog::Item>,
}

/// Everything in your catalog an actor appears in (from enriched cast lists).
async fn actor_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(pid): Path<i64>,
) -> Response {
    let r = async {
        let name: Option<String> =
            sqlx::query_scalar("SELECT name FROM cast_members WHERE person_id = ? LIMIT 1")
                .bind(pid)
                .fetch_optional(&st.db)
                .await?;
        let movies = catalog::by_person(&st.db, catalog::Kind::Movie, pid).await?;
        let series = catalog::by_person(&st.db, catalog::Kind::Series, pid).await?;
        anyhow::Ok((name, movies, series))
    }
    .await;
    match r {
        Ok((Some(name), movies, series)) => render(ActorTpl {
            page: Page::nav(&name, st.is_admin(&headers).await),
            name,
            person_id: pid,
            movies,
            series,
        }),
        Ok((None, _, _)) => (StatusCode::NOT_FOUND, "Unknown actor").into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("database error: {e}"),
        )
            .into_response(),
    }
}

/// "Run now" for an enrichment job (guests may, as in Python).
async fn enrich_run(State(st): State<AppState>, Path(job): Path<String>) -> Response {
    let job: &'static str = match job.as_str() {
        "provider" => enrich::JOB_PROVIDER,
        "tmdb" => enrich::JOB_TMDB,
        _ => return redirect_with_msg("/library", "Unknown job."),
    };
    let st2 = st.clone();
    tokio::spawn(async move {
        if let Err(e) = enrich::run_job(&st2, job).await {
            tracing::warn!("enrichment '{job}': {e:#}");
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    redirect_with_msg("/library", "Enrichment started. Progress is shown below.")
}

#[derive(Deserialize)]
struct SearchModeForm {
    mode: String,
}

async fn tmdb_search_mode(State(st): State<AppState>, Form(f): Form<SearchModeForm>) -> Response {
    use crate::tmdbmatch::{MODE_OFF, MODE_YEAR, MODE_YEAR_TITLE};
    if ![MODE_OFF, MODE_YEAR, MODE_YEAR_TITLE].contains(&f.mode.as_str()) {
        return redirect_with_msg("/library", "Unknown setting.");
    }
    match s::set(&st.db, s::TMDB_SEARCH, &f.mode).await {
        Ok(()) => redirect_with_msg(
            "/library",
            "TMDB search setting saved. It applies from the next TMDB ID run.",
        ),
        Err(e) => redirect_with_msg("/library", &format!("Saving failed: {e}")),
    }
}

async fn probe_toggle(State(st): State<AppState>, body: String) -> Response {
    let on = form_value(&body, "on") == "1";
    if let Err(e) = s::set(&st.db, crate::probe::ENABLED, if on { "1" } else { "0" }).await {
        return redirect_with_msg("/library#probe", &format!("Saving failed: {e}"));
    }
    if on {
        crate::probe::start_fill(&st);
    } else {
        crate::probe::clear_auto(&st.db).await;
    }
    redirect_with_msg(
        "/library",
        if on {
            "Reading tracks is on: new items once Jellyfin has them, then all existing items (5 a minute), whenever nothing has been playing for 10 minutes."
        } else {
            "Reading tracks is off; the automatic list is cleared (Read tracks presses still go ahead)."
        },
    )
}

async fn jellyfin_read(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    if !crate::jellyfin::valid_id(&id) {
        return Json(serde_json::json!({"ok": false, "message": "invalid id"})).into_response();
    }
    match crate::probe::add_item(&st, &id).await {
        Ok(m) => Json(serde_json::json!({"ok": true, "message": m})).into_response(),
        Err(e) => Json(serde_json::json!({"ok": false, "message": e})).into_response(),
    }
}

async fn clear_title_ids(State(st): State<AppState>) -> Response {
    match crate::tmdbmatch::clear_title_ids(&st.db).await {
        Ok(n) => {
            tracing::info!("cleared {n} TMDB id(s) matched by title only");
            redirect_with_msg(
                "/library",
                &format!(
                    "Cleared {n} id(s) matched by title only. They are not matched by title again."
                ),
            )
        }
        Err(e) => redirect_with_msg("/library", &format!("Clearing failed: {e}")),
    }
}

#[derive(Serialize)]
struct EnrichStatus {
    provider: enrich::JobStatus,
    tmdb: enrich::JobStatus,
}

async fn enrich_status(State(st): State<AppState>) -> Json<EnrichStatus> {
    Json(EnrichStatus {
        provider: enrich::job_status(&st, enrich::JOB_PROVIDER).await,
        tmdb: enrich::job_status(&st, enrich::JOB_TMDB).await,
    })
}

// ------------------------------------------------------------------ live TV playlist

/// Repeated form keys (order=…&order=…) in their original order.
fn form_list(body: &str, key: &str) -> Vec<String> {
    url::form_urlencoded::parse(body.as_bytes())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

fn form_value(body: &str, key: &str) -> String {
    form_list(body, key).into_iter().next().unwrap_or_default()
}

#[derive(Template)]
#[template(path = "playlist.html")]
struct PlaylistTpl {
    page: Page,
    message: String,
    status: playlist::Status,
    running: bool,
    url: String,
    password_set: bool,
}

async fn playlist_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MsgQuery>,
) -> Response {
    let r = async {
        let status = playlist::status(&st.db).await?;
        let output = s::get(&st.db, s::PLAYLIST_OUTPUT)
            .await?
            .unwrap_or_else(|| "sorted.m3u".into());
        let pw = s::get(&st.db, s::PLAYLIST_PASSWORD_HASH)
            .await?
            .is_some_and(|h| !h.is_empty());
        anyhow::Ok((status, output, pw))
    }
    .await;
    let (status, output, password_set) = match r {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("database error: {e}"),
            )
                .into_response();
        }
    };
    // Address as the player should use it: HOST_IP when set, else the Host the browser used.
    let host = std::env::var("HOST_IP")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| {
            let port = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .and_then(|h| h.rsplit_once(':'))
                .map(|(_, p)| p.to_string());
            match port {
                Some(p) if !h.contains(':') => format!("{h}:{p}"),
                _ => h,
            }
        })
        .or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        })
        .unwrap_or_else(|| "SERVER:5050".into());
    render(PlaylistTpl {
        page: Page::nav("Playlist", st.is_admin(&headers).await),
        message: q.msg.unwrap_or_default(),
        status,
        running: st.playlist_running.load(Ordering::SeqCst),
        url: format!("http://{host}/m3u/{output}?password=YOUR_PLAYLIST_PASSWORD"),
        password_set,
    })
}

// ------------------------------------------------------------------ Live TV

async fn live_guests_allowed(_st: &AppState) -> bool {
    crate::guests::rights().live
}

#[derive(Template)]
#[template(path = "live.html")]
struct LiveTpl {
    page: Page,
    allowed: bool,
    groups: Vec<playlist::LiveGroup>,
    total: usize,
}

async fn live_page(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let is_admin = st.is_admin(&headers).await;
    let allowed = is_admin || live_guests_allowed(&st).await;
    let groups = if allowed {
        playlist::live_channels(&st.db).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    render(LiveTpl {
        page: Page::nav("Live TV", is_admin),
        allowed,
        total: groups.iter().map(|g| g.channels.len()).sum(),
        groups,
    })
}

/// Client for streams: no overall time limit (a stream runs for hours), but
/// give up when the provider sends nothing for 30 s.
fn live_client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(30))
            .user_agent(crate::integrations::provider_user_agent())
            .build()
            .expect("http client")
    })
}

/// The provider's stream, passed through. The browser never sees the provider
/// URL (it holds your login). Closing the tab, Stop or another channel drops this
/// connection, and with it the provider connection.
async fn live_stream(
    State(st): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(pos): Path<i64>,
) -> Response {
    if !(st.is_admin(&headers).await || live_guests_allowed(&st).await) {
        return (StatusCode::FORBIDDEN, "Live TV is only for the admin.").into_response();
    }
    let (name, url) = match playlist::live_stream_url(&st.db, pos).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                "Channel not in the playlist (reload the page).",
            )
                .into_response();
        }
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    if url.to_ascii_lowercase().contains(".m3u8") {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "This channel is an HLS stream; the browser player only plays MPEG-TS.",
        )
            .into_response();
    }
    let resp = match live_client().get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                "Live TV: {name}: {}",
                crate::logfile::redact(&e.to_string())
            );
            return (StatusCode::BAD_GATEWAY, "The provider did not answer.").into_response();
        }
    };
    if !resp.status().is_success() {
        let code = resp.status();
        tracing::warn!("Live TV: {name}: provider answered {code}");
        let text = if code.as_u16() == 403 || code.as_u16() == 458 || code.as_u16() == 509 {
            format!("The provider refused ({code}). Maybe all connections are in use.")
        } else {
            format!("The provider answered {code}.")
        };
        return (StatusCode::BAD_GATEWAY, text).into_response();
    }
    tracing::info!("Live TV: {name} started for {}", addr.ip());
    // Counted while it streams, so Jellyfin probing waits (crate::probe).
    let guard = crate::probe::LiveGuard::new();
    use futures_util::StreamExt;
    let body = resp.bytes_stream().map(move |chunk| {
        let _keep = &guard;
        chunk
    });
    let mut r = axum::body::Body::from_stream(body).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, "video/mp2t".parse().expect("header"));
    h.insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    r
}

/// Connections in use for the Live TV page (fresh from the provider, ≤ 30 s old).
async fn api_live_status(State(st): State<AppState>) -> Response {
    crate::account::fresh(&st).await;
    let (in_use, max) = crate::account::connections(&st.db).await;
    let mut r = Json(serde_json::json!({ "in_use": in_use, "max": max })).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    r
}

/// mpegts.js 1.8.2 (Apache-2.0, github.com/xqq/mpegts.js), built into the binary.
async fn mpegts_js() -> Response {
    const JS: &[u8] = include_bytes!("../static/mpegts.js");
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        JS,
    )
        .into_response()
}

async fn playlist_refresh(State(st): State<AppState>) -> Response {
    if !st.playlist_running.load(Ordering::SeqCst) {
        let st2 = st.clone();
        tokio::spawn(async move {
            let _ = playlist::refresh(&st2).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    redirect_with_msg(
        "/playlist",
        "Download started. Reload this page to see the result.",
    )
}

#[derive(Deserialize)]
struct M3uQuery {
    password: Option<String>,
}

/// What IPTV players fetch: /m3u/<file name>?password=<playlist password>.
/// Same per-IP lockout as the admin login (5 wrong → 30 minutes).
async fn m3u_download(
    State(st): State<AppState>,
    Path(file): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<M3uQuery>,
) -> Response {
    let ip = addr.ip();
    let hash = s::get(&st.db, s::PLAYLIST_PASSWORD_HASH)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if hash.is_empty() {
        return (
            StatusCode::FORBIDDEN,
            "Playlist downloads are off: no playlist password is set.",
        )
            .into_response();
    }
    let output = s::get(&st.db, s::PLAYLIST_OUTPUT)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "sorted.m3u".into());
    if file != output {
        return (StatusCode::NOT_FOUND, "Unknown playlist").into_response();
    }
    if let Err(min) = st.limiter.check(ip).await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            format!("Locked out for {min} more minutes."),
        )
            .into_response();
    }
    let pw = q.password.unwrap_or_default();
    let ok = verify_and_upgrade(&st, s::PLAYLIST_PASSWORD_HASH, hash, pw).await;
    if !ok {
        st.limiter.fail(ip).await;
        tracing::warn!("wrong playlist password from {ip}");
        return (StatusCode::UNAUTHORIZED, "Invalid password").into_response();
    }
    st.limiter.reset(ip).await;
    match playlist::build(&st.db).await {
        Ok((m3u, n)) => {
            tracing::info!("playlist '{file}' sent to {ip} ({n} channels)");
            (
                [
                    (
                        header::CONTENT_TYPE,
                        "audio/x-mpegurl; charset=utf-8".to_string(),
                    ),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{file}\""),
                    ),
                ],
                m3u,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not build the playlist: {e}"),
        )
            .into_response(),
    }
}

#[derive(Template)]
#[template(path = "playlist_groups.html")]
struct GroupsTpl {
    page: Page,
    message: String,
    chosen: Vec<(String, i64)>,
    all: Vec<playlist::Group>,
}

async fn groups_page(State(st): State<AppState>, Query(q): Query<MsgQuery>) -> Response {
    let r = async {
        anyhow::Ok((
            playlist::chosen_groups(&st.db).await?,
            playlist::groups(&st.db).await?,
        ))
    }
    .await;
    match r {
        Ok((chosen, all)) => render(GroupsTpl {
            page: Page::admin("Playlist groups"),
            message: q.msg.unwrap_or_default(),
            chosen,
            all,
        }),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("database error: {e}"),
        )
            .into_response(),
    }
}

async fn groups_save(State(st): State<AppState>, body: String) -> Response {
    let order = form_list(&body, "order");
    let msg = match playlist::save_groups(&st.db, &order).await {
        Ok(()) => format!(
            "Saved: {} group(s). Players get the new order on their next refresh.",
            order.len()
        ),
        Err(e) => format!("Saving failed: {e}"),
    };
    redirect_with_msg("/admin/playlist/groups", &msg)
}

#[derive(Template)]
#[template(path = "playlist_custom.html")]
struct CustomTpl {
    page: Page,
    message: String,
    title: String,
    channels: Vec<(String, String)>,
    groups: Vec<playlist::Group>,
    q: String,
    results: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct CustomQuery {
    msg: Option<String>,
    q: Option<String>,
}

async fn custom_page(State(st): State<AppState>, Query(q): Query<CustomQuery>) -> Response {
    let search =
        q.q.unwrap_or_default()
            .trim()
            .chars()
            .take(100)
            .collect::<String>();
    let r = async {
        let channels = playlist::custom_channels(&st.db).await?;
        let groups = playlist::groups(&st.db)
            .await?
            .into_iter()
            .filter(|g| g.kind == "live")
            .collect();
        let results = if search.is_empty() {
            Vec::new()
        } else {
            playlist::search_channels(&st.db, &search).await?
        };
        let title = s::get(&st.db, s::CUSTOM_GROUP_TITLE)
            .await?
            .unwrap_or_else(|| "Custom".into());
        anyhow::Ok((channels, groups, results, title))
    }
    .await;
    match r {
        Ok((channels, groups, results, title)) => render(CustomTpl {
            page: Page::admin("Custom group"),
            message: q.msg.unwrap_or_default(),
            title,
            channels,
            groups,
            q: search,
            results,
        }),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("database error: {e}"),
        )
            .into_response(),
    }
}

async fn custom_save(State(st): State<AppState>, body: String) -> Response {
    let names = form_list(&body, "order");
    let msg = match playlist::save_custom(&st.db, &names).await {
        Ok(()) => format!("Saved: {} channel(s) in the custom group.", names.len()),
        Err(e) => format!("Saving failed: {e}"),
    };
    redirect_with_msg("/admin/playlist/custom", &msg)
}

async fn custom_add_group(State(st): State<AppState>, body: String) -> Response {
    let group = form_value(&body, "group");
    let msg = match playlist::add_group_to_custom(&st.db, &group).await {
        Ok(n) => format!("Added {n} channel(s) from '{group}' to the end of the custom group."),
        Err(e) => format!("Failed: {e}"),
    };
    redirect_with_msg("/admin/playlist/custom", &msg)
}

async fn custom_add_one(State(st): State<AppState>, body: String) -> Response {
    let name = form_value(&body, "name");
    let r = async {
        let mut names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM playlist_custom ORDER BY position")
                .fetch_all(&st.db)
                .await?;
        if names.contains(&name) {
            return anyhow::Ok(format!("'{name}' is already in the custom group."));
        }
        names.push(name.clone());
        playlist::save_custom(&st.db, &names).await?;
        anyhow::Ok(format!("Added '{name}' to the end of the custom group."))
    }
    .await;
    redirect_with_msg(
        "/admin/playlist/custom",
        &r.unwrap_or_else(|e| format!("Failed: {e}")),
    )
}

// ------------------------------------------------------------------ catalog pages

#[derive(Template)]
#[template(path = "catalog.html")]
struct CatalogTpl {
    page: Page,
    kind: &'static str,
    path: &'static str,
    items: Vec<catalog::Item>,
    total: i64,
    q: String,
    category: String,
    sort: String,
    nsfw: bool,
    page_no: i64,
    pages: i64,
    categories: Vec<(String, String)>,
    empty_catalog: bool,
}

impl CatalogTpl {
    /// Link to another page with the same filters.
    fn page_link(&self, p: i64) -> String {
        let mut u = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in [
            ("q", self.q.as_str()),
            ("category", self.category.as_str()),
            ("sort", self.sort.as_str()),
        ] {
            if !v.is_empty() {
                u.append_pair(k, v);
            }
        }
        if self.nsfw {
            u.append_pair("nsfw", "1");
        }
        u.append_pair("page", &p.to_string());
        format!("{}?{}", self.path, u.finish())
    }
}

#[derive(Deserialize, Default)]
struct ListParams {
    q: Option<String>,
    category: Option<String>,
    sort: Option<String>,
    page: Option<i64>,
    nsfw: Option<String>,
}

async fn catalog_page(
    st: AppState,
    headers: HeaderMap,
    kind: catalog::Kind,
    p: ListParams,
) -> Response {
    let lq = catalog::ListQuery {
        q: p.q.unwrap_or_default().trim().chars().take(100).collect(),
        category: p.category.unwrap_or_default(),
        sort: p.sort.unwrap_or_default(),
        page: (p.page.unwrap_or(1) - 1).max(0),
        nsfw: p.nsfw.is_some_and(|v| v == "1" || v == "on"),
    };
    let result = async {
        let (items, total) = catalog::list(&st.db, kind, &lq).await?;
        let categories = catalog::categories(&st.db, kind, lq.nsfw).await?;
        let any: i64 = sqlx::query_scalar(match kind {
            catalog::Kind::Movie => "SELECT COUNT(*) FROM movies",
            catalog::Kind::Series => "SELECT COUNT(*) FROM series",
        })
        .fetch_one(&st.db)
        .await?;
        anyhow::Ok((items, total, categories, any == 0))
    }
    .await;
    let (items, total, categories, empty_catalog) = match result {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("database error: {e}"),
            )
                .into_response();
        }
    };
    let (title, path) = match kind {
        catalog::Kind::Movie => ("Movies", "/movies"),
        catalog::Kind::Series => ("Series", "/series"),
    };
    render(CatalogTpl {
        page: Page::nav(title, st.is_admin(&headers).await),
        kind: title,
        path,
        items,
        total,
        pages: ((total + catalog::PAGE_SIZE - 1) / catalog::PAGE_SIZE).max(1),
        page_no: lq.page + 1,
        q: lq.q,
        category: lq.category,
        sort: lq.sort,
        nsfw: lq.nsfw,
        categories,
        empty_catalog,
    })
}

async fn movies_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(p): Query<ListParams>,
) -> Response {
    catalog_page(st, headers, catalog::Kind::Movie, p).await
}

async fn series_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(p): Query<ListParams>,
) -> Response {
    catalog_page(st, headers, catalog::Kind::Series, p).await
}

#[derive(Template)]
#[template(path = "new.html")]
struct NewTpl {
    page: Page,
    movies: Vec<catalog::Item>,
    series: Vec<catalog::Item>,
}

async fn new_page(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let r = async {
        anyhow::Ok((
            catalog::new_items(&st.db, catalog::Kind::Movie).await?,
            catalog::new_items(&st.db, catalog::Kind::Series).await?,
        ))
    }
    .await;
    match r {
        Ok((movies, series)) => render(NewTpl {
            page: Page::nav("New this week", st.is_admin(&headers).await),
            movies,
            series,
        }),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("database error: {e}"),
        )
            .into_response(),
    }
}

#[derive(Serialize)]
struct VersionInfo {
    version: &'static str,
    commit: &'static str,
    #[serde(flatten)]
    update: UpdateStatus,
}

async fn api_version(State(st): State<AppState>) -> Json<VersionInfo> {
    Json(VersionInfo {
        version: version::VERSION,
        commit: version::COMMIT,
        update: st.update.read().await.clone(),
    })
}

/// The footer's "check for updates": at most one GitHub call per minute.
async fn api_version_check(State(st): State<AppState>) -> Response {
    let u = version::check_now(&st.update).await;
    let state = if !u.enabled {
        "off"
    } else if u.error.is_some() {
        "failed"
    } else if u.update_available {
        "new"
    } else if u.latest.is_some() {
        "ok"
    } else {
        "none"
    };
    let mut r = Json(serde_json::json!({
        "state": state,
        "beta": u.beta,
        "channel": u.channel,
        "latest": u.latest,
        "url": u.release_url,
        "error": u.error,
    }))
    .into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    r
}

// ------------------------------------------------------------------ login

#[derive(Template)]
#[template(path = "login.html")]
struct LoginTpl {
    page: Page,
    error: String,
    /// Came from outside the guest networks: log in to use any page.
    outside: bool,
}

/// Outside the guest networks the menu is hidden: every link would lead back here.
/// Login pages never show the version: only logged-in visitors (and guests
/// on the home network) see which version runs.
fn login_page_frame(outside: bool) -> Page {
    let mut page = if outside {
        Page::new("Login")
    } else {
        Page::nav("Admin login", false)
    };
    page.version.clear();
    page
}

#[derive(Deserialize)]
struct LoginQuery {
    outside: Option<String>,
}

async fn login_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LoginQuery>,
) -> Response {
    if crate::access::is_outside(&headers) && crate::users::proxy_mode().is_some() {
        if st.is_admin(&headers).await && crate::users::proxy_user(&headers).is_some() {
            return Redirect::to("/admin").into_response();
        }
        return crate::users::proxy_admin_login(
            &st,
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            &headers,
            None,
        )
        .await;
    }
    if crate::access::is_outside(&headers) {
        if st.is_admin(&headers).await || crate::users::session_user(&st, &headers).await.is_some()
        {
            return Redirect::to("/").into_response();
        }
        return crate::users::outside_login_page(String::new(), String::new());
    }
    if st.is_admin(&headers).await {
        return Redirect::to("/admin").into_response();
    }
    let outside = q.outside.is_some();
    render(LoginTpl {
        page: login_page_frame(outside),
        error: String::new(),
        outside,
    })
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    name: Option<String>,
    password: String,
    #[serde(default)]
    outside: Option<String>,
}

/// Checks the admin password with the per-IP limiter. `Err` carries the message to show.
async fn check_admin_password(
    st: &AppState,
    addr: SocketAddr,
    password: String,
) -> Result<(), String> {
    let ip = addr.ip();
    if let Err(min) = st.limiter.check(ip).await {
        return Err(format!(
            "Too many wrong passwords. Try again in {min} minutes."
        ));
    }
    let hash = s::get(&st.db, s::ADMIN_PASSWORD_HASH)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let ok = verify_and_upgrade(st, s::ADMIN_PASSWORD_HASH, hash, password).await;
    if ok {
        st.limiter.reset(ip).await;
        Ok(())
    } else {
        st.limiter.fail(ip).await;
        tracing::warn!("Login failed: wrong admin password ({ip})");
        Err("Wrong password.".into())
    }
}

/// Check a password off the async threads. A correct password with a hash
/// imported from the Python version is stored again as Argon2.
async fn verify_and_upgrade(
    st: &AppState,
    setting: &'static str,
    hash: String,
    password: String,
) -> bool {
    let rehash = auth::needs_rehash(&hash);
    let (ok, new_hash) = tokio::task::spawn_blocking(move || {
        let ok = auth::verify_password(&password, &hash);
        (ok, (ok && rehash).then(|| auth::hash_password(&password)))
    })
    .await
    .unwrap_or((false, None));
    if let Some(h) = new_hash {
        match s::set(&st.db, setting, &h).await {
            Ok(()) => {
                tracing::info!("{setting}: password from the Python version converted to Argon2")
            }
            Err(e) => tracing::warn!("{setting}: converting the Python password hash failed: {e}"),
        }
    }
    ok
}

async fn login(
    State(st): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(form): Form<LoginForm>,
) -> Response {
    if crate::access::is_outside(&headers) && crate::users::proxy_mode().is_some() {
        return crate::users::proxy_admin_login(&st, addr.ip(), &headers, Some(form.password))
            .await;
    }
    if crate::access::is_outside(&headers) {
        let name = form.name.unwrap_or_default();
        return crate::users::login_outside(&st, addr.ip(), &headers, &name, form.password).await;
    }
    let outside = form.outside.is_some();
    match check_admin_password(&st, addr, form.password).await {
        Err(error) => render(LoginTpl {
            page: login_page_frame(outside),
            error,
            outside,
        }),
        Ok(()) => {
            tracing::info!("Login: admin ({})", addr.ip());
            let generation = s::session_generation(&st.db).await.unwrap_or(0);
            with_admin_cookie(
                Redirect::to(if outside { "/" } else { "/admin" }).into_response(),
                &st.signer.issue(generation, false),
            )
        }
    }
}

fn with_admin_cookie(mut resp: Response, cookie: &str) -> Response {
    resp.headers_mut().append(
        header::SET_COOKIE,
        auth::set_cookie_header(ADMIN_COOKIE, cookie, SESSION_TTL)
            .parse()
            .expect("valid header"),
    );
    resp
}

async fn logout() -> Response {
    let mut resp = Redirect::to("/").into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        auth::clear_cookie_header(ADMIN_COOKIE)
            .parse()
            .expect("valid header"),
    );
    resp
}

// ------------------------------------------------------------------ admin

/// (wizard step, title, rows) for one settings card on the admin page.
type Section = (u8, &'static str, Vec<(String, String)>);

#[derive(Template)]
#[template(path = "admin.html")]
struct AdminTpl {
    page: Page,
    message: String,
    error: String,
    sections: Vec<Section>,
    notify: Vec<(String, String)>,
    credentials: Vec<(String, String)>,
    playlist_password_set: bool,
    account: Option<crate::account::View>,
    warn_days: i64,
    tab: &'static str,
    /// (guest networks, trusted proxies, your address, guest network?)
    access: (String, String, String, bool),
}

async fn admin_render(
    st: &AppState,
    client: std::net::IpAddr,
    message: String,
    error: String,
    credentials: Vec<(String, String)>,
) -> Response {
    let all: std::collections::HashMap<String, String> = s::get_all(&st.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let has_secret = |name: &str| {
        let db = st.db.clone();
        let name = name.to_string();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM secrets WHERE name = ?")
                .bind(name)
                .fetch_one(&db)
                .await
                .unwrap_or(0)
                > 0
        }
    };
    let v = |k: &str| {
        let x = all.get(k).cloned().unwrap_or_default();
        if x.is_empty() {
            "Not set".to_string()
        } else {
            x
        }
    };
    let yn = |k: &str| {
        if all.get(k).map(String::as_str) == Some("1") {
            "Yes"
        } else {
            "No"
        }
        .to_string()
    };
    let set_or_not = |b: bool| if b { "Set (encrypted)" } else { "Not set" }.to_string();
    let sections = vec![
        (
            2,
            setup::step_info(2).title,
            vec![
                ("Server".to_string(), v(s::PROVIDER_SERVER)),
                (
                    "Username".into(),
                    set_or_not(has_secret(s::SECRET_PROVIDER_USERNAME).await),
                ),
                (
                    "Password".into(),
                    set_or_not(has_secret(s::SECRET_PROVIDER_PASSWORD).await),
                ),
            ],
        ),
        (
            3,
            setup::step_info(3).title,
            vec![
                ("Movies".into(), v(s::MOVIES_DIR)),
                ("Series".into(), v(s::SERIES_DIR)),
            ],
        ),
        (
            4,
            setup::step_info(4).title,
            vec![
                ("Enabled".into(), yn(s::JELLYFIN_ENABLED)),
                ("URL".into(), v(s::JELLYFIN_URL)),
                (
                    "API key".into(),
                    set_or_not(has_secret(s::SECRET_JELLYFIN_API_KEY).await),
                ),
            ],
        ),
        (
            5,
            setup::step_info(5).title,
            vec![(
                "API key".into(),
                set_or_not(has_secret(s::SECRET_TMDB_API_KEY).await),
            )],
        ),
        (
            6,
            setup::step_info(6).title,
            vec![
                (
                    "Playlist".into(),
                    format!(
                        "every {} h → {}",
                        v(s::PLAYLIST_REFRESH_HOURS),
                        v(s::PLAYLIST_OUTPUT)
                    ),
                ),
                ("Custom group".into(), v(s::CUSTOM_GROUP_TITLE)),
                (
                    "VOD scheduler".into(),
                    format!(
                        "{} (every {} h)",
                        yn(s::VOD_SCHEDULER_ENABLED),
                        v(s::VOD_SCAN_HOURS)
                    ),
                ),
                (
                    "Overwrite movies / episodes".into(),
                    format!("{} / {}", yn(s::OVERWRITE_MOVIES), yn(s::OVERWRITE_SERIES)),
                ),
                ("Matching".into(), v(s::MATCH_TYPE)),
                (
                    "TMDB enrichment".into(),
                    format!(
                        "{} ({})",
                        yn(s::TMDB_ENRICH_ENABLED),
                        v(s::TMDB_ENRICH_TIME)
                    ),
                ),
                (
                    "Cast enrichment".into(),
                    format!(
                        "{} ({})",
                        yn(s::CAST_ENRICH_ENABLED),
                        v(s::CAST_ENRICH_TIME)
                    ),
                ),
            ],
        ),
        (
            8,
            setup::step_info(8).title,
            vec![
                (
                    "URL".into(),
                    all.get(s::GLUETUN_URL)
                        .filter(|u| !u.is_empty())
                        .cloned()
                        .unwrap_or_else(|| "Not set (no VPN card)".into()),
                ),
                (
                    "API key".into(),
                    if has_secret(s::SECRET_GLUETUN_API_KEY).await {
                        "Set (encrypted)".into()
                    } else {
                        "Not set".into()
                    },
                ),
            ],
        ),
    ];
    let playlist_password_set = all
        .get(s::PLAYLIST_PASSWORD_HASH)
        .is_some_and(|h| !h.is_empty());
    render(AdminTpl {
        page: Page::admin("Admin"),
        message,
        error,
        sections,
        notify: notify_rows(st).await,
        credentials,
        playlist_password_set,
        account: crate::account::view(&st.db).await,
        warn_days: crate::account::WARN_DAYS,
        tab: "settings",
        access: {
            let (g, p, ok) = crate::access::describe(client);
            (g, p, client.to_string(), ok)
        },
    })
}

// ------------------------------------------------------------------ notifications

fn onoff(b: bool) -> &'static str {
    if b { "On" } else { "Off" }
}

async fn notify_rows(st: &AppState) -> Vec<(String, String)> {
    let c = crate::notify::config(st).await;
    let tg = if c.telegram() {
        if c.tg_chat_name.is_empty() {
            format!("On · chat {}", c.tg_chat)
        } else {
            format!("On · chat “{}”", c.tg_chat_name)
        }
    } else if !c.tg_token.is_empty() {
        "Token set, no chat yet".into()
    } else {
        "Not used".into()
    };
    let ha = if c.ha_url.is_empty() {
        "Not used".into()
    } else {
        format!("On · {}", short_url(&c.ha_url))
    };
    vec![
        ("Telegram".into(), tg),
        ("Home Assistant".into(), ha),
        ("Wanted found".into(), onoff(c.ev_wanted).into()),
        (
            "Daily summary".into(),
            if c.ev_summary {
                let parts: Vec<&str> = [
                    (c.sum_movies, "movies"),
                    (c.sum_series, "series"),
                    (c.sum_episodes, "episodes"),
                    (c.sum_wanted, "wanted found"),
                    (c.sum_provider, "new at provider"),
                ]
                .into_iter()
                .filter_map(|(on, p)| on.then_some(p))
                .collect();
                if parts.is_empty() {
                    "On, but no parts ticked".into()
                } else {
                    format!(
                        "On at {}: {} · only when something is new",
                        c.summary_time,
                        parts.join(", ")
                    )
                }
            } else {
                "Off".into()
            },
        ),
        ("Update available".into(), onoff(c.ev_update).into()),
        (
            "Subscription expires soon".into(),
            onoff(c.ev_expiry).into(),
        ),
        ("Something failed".into(), onoff(c.ev_fail).into()),
    ]
}

/// The webhook id is a secret of sorts: show only its start.
fn short_url(u: &str) -> String {
    match u.rsplit_once('/') {
        Some((head, id)) if id.len() > 6 => format!(
            "{head}/{}…",
            &id[..id.char_indices().nth(4).map_or(id.len(), |(i, _)| i)]
        ),
        _ => u.to_string(),
    }
}

#[derive(Template)]
#[template(path = "notifications.html")]
struct NotifyTpl {
    page: Page,
    message: String,
    error: String,
    token_set: bool,
    chat: String,
    chat_name: String,
    ha_url: String,
    ev_wanted: bool,
    ev_summary: bool,
    sum_movies: bool,
    sum_series: bool,
    sum_episodes: bool,
    sum_wanted: bool,
    sum_provider: bool,
    summary_time: String,
    ev_update: bool,
    ev_expiry: bool,
    ev_fail: bool,
    times: Vec<String>,
}

#[derive(Deserialize)]
struct NotifyQuery {
    msg: Option<String>,
    err: Option<String>,
}

async fn notify_page(State(st): State<AppState>, Query(q): Query<NotifyQuery>) -> Response {
    let c = crate::notify::config(&st).await;
    render(NotifyTpl {
        page: Page::admin("Notifications"),
        message: q.msg.unwrap_or_default(),
        error: q.err.unwrap_or_default(),
        token_set: !c.tg_token.is_empty(),
        chat: c.tg_chat,
        chat_name: c.tg_chat_name,
        ha_url: c.ha_url,
        ev_wanted: c.ev_wanted,
        ev_summary: c.ev_summary,
        sum_movies: c.sum_movies,
        sum_series: c.sum_series,
        sum_episodes: c.sum_episodes,
        sum_wanted: c.sum_wanted,
        sum_provider: c.sum_provider,
        summary_time: c.summary_time,
        ev_update: c.ev_update,
        ev_expiry: c.ev_expiry,
        ev_fail: c.ev_fail,
        times: (0..24).map(|h| format!("{h:02}:00")).collect(),
    })
}

const NOTIFY_PAGE: &str = "/admin/notifications";

/// Save, and run the button that was pressed: save | find | test.
async fn notify_save(State(st): State<AppState>, body: String) -> Response {
    use crate::notify as n;
    let action = form_value(&body, "action");
    let token = form_value(&body, "telegram_token").trim().to_string();
    if !token.is_empty()
        && let Err(e) = s::set_secret(&st.db, &st.key, s::SECRET_TELEGRAM_TOKEN, &token).await
    {
        return redirect_with_err(NOTIFY_PAGE, &format!("Could not save: {e}"));
    }
    if form_value(&body, "tg_remove") == "1" {
        let _ = s::delete_secret(&st.db, s::SECRET_TELEGRAM_TOKEN).await;
        let _ = s::set(&st.db, n::TG_CHAT, "").await;
        let _ = s::set(&st.db, n::TG_CHAT_NAME, "").await;
    }
    // Chat id typed by hand (Find my chat below may overwrite it).
    let chat = form_value(&body, "tg_chat").trim().to_string();
    if !chat.is_empty() && !n::valid_chat(&chat) {
        return redirect_with_err(
            NOTIFY_PAGE,
            "The chat id is a number (groups start with -), or @channelname.",
        );
    }
    if form_value(&body, "tg_remove") != "1" {
        let old = s::get(&st.db, n::TG_CHAT)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if chat != old {
            let _ = s::set(&st.db, n::TG_CHAT, &chat).await;
            let _ = s::set(&st.db, n::TG_CHAT_NAME, "").await;
        }
    }
    let ha = form_value(&body, "ha_url").trim().to_string();
    if !ha.is_empty() && !(ha.starts_with("http://") || ha.starts_with("https://")) {
        return redirect_with_err(
            NOTIFY_PAGE,
            "The webhook URL must start with http:// or https://",
        );
    }
    let time = form_value(&body, "summary_time");
    let time = if time.len() == 5 {
        time
    } else {
        n::DEFAULT_SUMMARY_TIME.to_string()
    };
    let flag = |k: &str| {
        if form_value(&body, k) == "1" {
            "1"
        } else {
            "0"
        }
    };
    for (k, v) in [
        (n::HA_URL, ha.as_str()),
        (n::EV_WANTED, flag("ev_wanted")),
        (n::EV_SUMMARY, flag("ev_summary")),
        (n::SUM_MOVIES, flag("sum_movies")),
        (n::SUM_SERIES, flag("sum_series")),
        (n::SUM_EPISODES, flag("sum_episodes")),
        (n::SUM_WANTED, flag("sum_wanted")),
        (n::SUM_PROVIDER, flag("sum_provider")),
        (n::SUMMARY_TIME, time.as_str()),
        (n::EV_UPDATE, flag("ev_update")),
        (n::EV_EXPIRY, flag("ev_expiry")),
        (n::EV_FAIL, flag("ev_fail")),
    ] {
        if let Err(e) = s::set(&st.db, k, v).await {
            return redirect_with_err(NOTIFY_PAGE, &format!("Could not save: {e}"));
        }
    }
    let cfg = n::config(&st).await;
    match action.as_str() {
        "find" => {
            if cfg.tg_token.is_empty() {
                return redirect_with_err(NOTIFY_PAGE, "Fill in the bot token first.");
            }
            match n::find_chat(&cfg.tg_token).await {
                Ok((id, name)) => {
                    let _ = s::set(&st.db, n::TG_CHAT, &id).await;
                    let _ = s::set(&st.db, n::TG_CHAT_NAME, &name).await;
                    redirect_with_msg(
                        NOTIFY_PAGE,
                        &format!("Chat found: {name}. Press “Save & send test” to check."),
                    )
                }
                Err(e) => redirect_with_err(NOTIFY_PAGE, &e),
            }
        }
        "test" => {
            if !cfg.any_channel() {
                return redirect_with_err(
                    NOTIFY_PAGE,
                    "Nothing to test: set up Telegram (token and chat) or a Home Assistant webhook.",
                );
            }
            let results = n::send(&cfg, &n::test_note()).await;
            let (ok, bad): (Vec<_>, Vec<_>) = results.into_iter().partition(|r| r.is_ok());
            let ok: Vec<String> = ok.into_iter().filter_map(Result::ok).collect();
            let bad: Vec<String> = bad.into_iter().filter_map(Result::err).collect();
            if bad.is_empty() {
                redirect_with_msg(NOTIFY_PAGE, &ok.join(" · "))
            } else {
                redirect_with_err(
                    NOTIFY_PAGE,
                    &ok.into_iter().chain(bad).collect::<Vec<_>>().join(" · "),
                )
            }
        }
        _ => redirect_with_msg(NOTIFY_PAGE, "Saved."),
    }
}

async fn account_check(State(st): State<AppState>) -> Response {
    match crate::account::check(&st).await {
        Ok(()) => match crate::account::view(&st.db).await {
            Some(v) if !v.error.is_empty() => {
                redirect_with_err("/admin", &format!("Account check failed: {}", v.error))
            }
            _ => redirect_with_msg("/admin", "Provider account checked."),
        },
        Err(e) => redirect_with_err("/admin", &format!("Account check failed: {e:#}")),
    }
}

#[derive(Deserialize)]
struct AdminQuery {
    welcome: Option<String>,
    msg: Option<String>,
    err: Option<String>,
}

async fn admin_page(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<AdminQuery>,
) -> Response {
    let msg = if q.welcome.is_some() {
        "Setup finished. You are logged in as admin.".into()
    } else {
        q.msg.unwrap_or_default()
    };
    admin_render(&st, addr.ip(), msg, q.err.unwrap_or_default(), Vec::new()).await
}

#[derive(Deserialize)]
struct PasswordChange {
    current: String,
    new: String,
    new2: String,
}

async fn change_admin_password(
    State(st): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(f): Form<PasswordChange>,
) -> Response {
    if let Err(e) = check_admin_password(&st, addr, f.current).await {
        return admin_render(&st, addr.ip(), String::new(), e, Vec::new()).await;
    }
    if f.new.is_empty() || f.new != f.new2 {
        return admin_render(
            &st,
            addr.ip(),
            String::new(),
            "New passwords are empty or don't match.".into(),
            Vec::new(),
        )
        .await;
    }
    let hash = setup::hash_off_thread(f.new).await;
    let saved = async {
        let mut tx = st.db.begin().await?;
        s::set(&mut *tx, s::ADMIN_PASSWORD_HASH, &hash).await?;
        s::bump_session_generation(&mut *tx).await?;
        tx.commit().await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = saved {
        return admin_render(
            &st,
            addr.ip(),
            String::new(),
            format!("Saving failed: {e}"),
            Vec::new(),
        )
        .await;
    }
    tracing::info!("admin password changed; other admin sessions logged out");
    // This browser gets a fresh session; every other session is now invalid.
    let generation = s::session_generation(&st.db).await.unwrap_or(0);
    let resp = admin_render(
        &st,
        addr.ip(),
        "Admin password changed. Other admin sessions were logged out.".into(),
        String::new(),
        Vec::new(),
    )
    .await;
    with_admin_cookie(
        resp,
        &st.signer
            .issue(generation, crate::access::is_outside(&headers)),
    )
}

async fn change_playlist_password(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(f): Form<PasswordChange>,
) -> Response {
    if let Err(e) = check_admin_password(&st, addr, f.current).await {
        return admin_render(&st, addr.ip(), String::new(), e, Vec::new()).await;
    }
    if f.new.is_empty() || f.new != f.new2 {
        return admin_render(
            &st,
            addr.ip(),
            String::new(),
            "New passwords are empty or don't match.".into(),
            Vec::new(),
        )
        .await;
    }
    let hash = setup::hash_off_thread(f.new).await;
    match s::set(&st.db, s::PLAYLIST_PASSWORD_HASH, &hash).await {
        Ok(()) => {
            admin_render(
                &st,
                addr.ip(),
                "Playlist password changed. Update it in your IPTV players.".into(),
                String::new(),
                Vec::new(),
            )
            .await
        }
        Err(e) => {
            admin_render(
                &st,
                addr.ip(),
                String::new(),
                format!("Saving failed: {e}"),
                Vec::new(),
            )
            .await
        }
    }
}

#[derive(Deserialize)]
struct Reauth {
    password: String,
}

/// Decrypt and show stored credentials, after re-entering the admin password.
async fn show_credentials(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(f): Form<Reauth>,
) -> Response {
    if let Err(e) = check_admin_password(&st, addr, f.password).await {
        return admin_render(&st, addr.ip(), String::new(), e, Vec::new()).await;
    }
    let mut creds = Vec::new();
    for (name, label) in s::ALL_SECRETS {
        let value = match s::get_secret(&st.db, &st.key, name).await {
            Ok(Some(v)) => v,
            Ok(None) => "(not set)".into(),
            Err(e) => format!("(error: {e})"),
        };
        creds.push(((*label).to_string(), value));
    }
    tracing::info!("stored credentials were shown to admin at {}", addr.ip());
    let mut resp = admin_render(
        &st,
        addr.ip(),
        "Credentials are shown below. Reload the page to hide them.".into(),
        String::new(),
        creds,
    )
    .await;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
    resp
}

#[derive(Deserialize)]
struct RevealForm {
    name: String,
    password: String,
}

/// One stored secret for the eye button on a settings page, after re-entering
/// the admin password (same rule and lockout as "Show credentials").
async fn reveal_secret(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(f): Form<RevealForm>,
) -> Response {
    let reply = |ok: bool, text: String| {
        let mut r = Json(serde_json::json!({ "ok": ok, "value": text })).into_response();
        r.headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().expect("header"));
        r
    };
    let Some((name, label)) = s::ALL_SECRETS.iter().find(|(n, _)| *n == f.name) else {
        return reply(false, "Unknown field.".into());
    };
    if let Err(e) = check_admin_password(&st, addr, f.password).await {
        return reply(false, e);
    }
    match s::get_secret(&st.db, &st.key, name).await {
        Ok(Some(v)) => {
            tracing::info!("{label} was shown to admin at {}", addr.ip());
            reply(true, v)
        }
        Ok(None) => reply(false, "Nothing stored.".into()),
        Err(e) => reply(false, format!("Cannot read it: {e}")),
    }
}

/// The original M3Usort icon, built into the binary.
pub async fn favicon() -> Response {
    const ICON: &[u8] = include_bytes!("../static/favicon.png");
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        ICON,
    )
        .into_response()
}

// ------------------------------------------------------------------ blocked pages

/// Why the app can't start normally. Shown as a page instead of crash-looping,
/// so it's visible in the browser and the container doesn't restart endlessly.
#[derive(Clone)]
pub enum Blocked {
    /// Fresh install without M3USORT_KEY. Carries a freshly generated key to use.
    NeedKey { suggested: String },
    /// A database exists but M3USORT_KEY is not set.
    KeyMissingForExistingDb,
    /// M3USORT_KEY does not match the key this database was set up with.
    KeyMismatch,
    /// Started with the compose of the Python version.
    PythonSetup,
}

pub fn blocked_router(reason: Blocked) -> Router {
    let page = Html(render_blocked(&reason));
    Router::new()
        .route(
            "/healthcheck",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "blocked") }),
        )
        .route("/favicon.png", get(favicon))
        .route("/favicon.ico", get(favicon))
        .fallback(move || {
            let page = page.clone();
            async move { (StatusCode::SERVICE_UNAVAILABLE, page).into_response() }
        })
}

fn render_blocked(reason: &Blocked) -> String {
    let body = match reason {
        Blocked::NeedKey { suggested } => format!(
            r#"<h1>Step 1 of setup: encryption key</h1>
<p>M3Usort encrypts your credentials with a key that lives in your <code>.env</code> file, not in the database.
A key has been generated for you:</p>
<pre class="key">M3USORT_KEY={suggested}</pre>
<ol>
<li>Copy this line into the <code>.env</code> file next to your <code>docker-compose.yml</code>.</li>
<li><strong>Also store it in your password manager.</strong> Without it, a backup's credentials cannot be restored.</li>
<li>Recreate the container so it picks up the new <code>.env</code>: <code>docker compose up -d</code> (or <em>Redeploy</em> in Arcane).
A plain restart is not enough: environment variables are only read when the container is created.</li>
</ol>
<p>The setup wizard continues after that. A new key is shown on every start until one is set; any of them is fine to use.</p>
<p>Prefer your own passphrase? That works too: put it in <code>M3USORT_KEY</code> instead. It is stretched with Argon2id.
A long random key like the one above is stronger; a short passphrase can be brute-forced if someone gets hold of the database or a backup.</p>"#
        ),
        Blocked::KeyMissingForExistingDb => r#"<h1>M3USORT_KEY is missing</h1>
<p>A database already exists, but <code>M3USORT_KEY</code> is not set. Put the key you saved during setup back in <code>.env</code> and recreate the container.</p>
<p>A new key is deliberately <strong>not</strong> generated here: it could not decrypt the credentials already stored.</p>"#
            .to_string(),
        Blocked::KeyMismatch => r#"<h1>M3USORT_KEY does not match this database</h1>
<p>The key in <code>.env</code> is not the key this database was set up with. Nothing was changed.</p>
<p>Use the key from your password manager. If you just rotated the key, use the new key that <code>rotate-key</code> printed.</p>
<p>Then recreate the container so it picks up the changed <code>.env</code>: <code>docker compose up -d</code> (or <em>Redeploy</em> in Arcane).
A plain restart is not enough: environment variables are only read when the container is created.</p>"#
            .to_string(),
        Blocked::PythonSetup => r#"<h1>This is a Python M3Usort setup</h1>
<p>This container was started with the settings of the <strong>Python</strong> M3Usort (its <code>config.py</code> is in
<code>/data/M3Usort</code>), but with the image of the new Rust version. Nothing was changed.</p>
<p><strong>Keep using the Python version:</strong> set the image back to <code>incmve/m3usort:alpha</code> and recreate the container.</p>
<p><strong>Move to the new version:</strong> install it next to the Python one with its own compose and <code>.env</code>, then take over
your settings in its setup wizard (“Coming from the Python version?”). See
<a href="https://github.com/incmve/M3Usort/blob/main/docs/MOVING-FROM-PYTHON.md">MOVING-FROM-PYTHON.md</a>.</p>"#
            .to_string(),
    };
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>M3Usort – action needed</title><link rel="icon" type="image/png" href="/favicon.png"><style>
body{{font-family:system-ui,sans-serif;background:#16181d;color:#e6e6e6;max-width:46rem;margin:3rem auto;padding:0 1rem;line-height:1.5}}
code,pre{{background:#23262e;border-radius:4px;padding:.1rem .3rem}} pre.key{{padding:1rem;user-select:all;overflow-x:auto}}
h1{{color:#7cc4ff;font-size:1.4rem}} footer{{margin-top:3rem;color:#777;font-size:.8rem}}
</style></head><body>{body}<footer>{}</footer></body></html>"#,
        version::version_line()
    )
}

// ------------------------------------------------------------------ Jellyfin (admin)

#[derive(Template)]
#[template(path = "jellyfin.html")]
struct JellyfinTpl {
    page: Page,
    error: String,
    users: Vec<String>,
    items: Vec<crate::jellyfin::Item>,
    movies: usize,
    series: usize,
    from_m3usort: usize,
    by_all: usize,
    fetched: String,
}

#[derive(Deserialize)]
struct RefreshQuery {
    refresh: Option<String>,
}

async fn jellyfin_page(State(st): State<AppState>, Query(q): Query<RefreshQuery>) -> Response {
    let page = Page::nav("Jellyfin", true);
    let empty = |error: String| JellyfinTpl {
        page: page.clone(),
        error,
        users: Vec::new(),
        items: Vec::new(),
        movies: 0,
        series: 0,
        from_m3usort: 0,
        by_all: 0,
        fetched: String::new(),
    };
    match crate::jellyfin::snapshot(&st, q.refresh.is_some()).await {
        Err(e) => render(empty(e)),
        Ok(snap) => {
            if q.refresh.is_some() {
                return Redirect::to("/admin/jellyfin").into_response();
            }
            // Fresh from the database, not from the cached Jellyfin list.
            let known = crate::probe::known(&st.db).await;
            let mut items = snap.items.clone();
            for i in &mut items {
                i.unread = i.strm_keys.iter().any(|k| !known.contains(k));
            }
            render(JellyfinTpl {
                page,
                error: String::new(),
                users: snap.users.clone(),
                movies: items.iter().filter(|i| i.is_movie).count(),
                series: items.iter().filter(|i| !i.is_movie).count(),
                from_m3usort: items
                    .iter()
                    .filter(|i| i.source == crate::jellyfin::Source::M3usort)
                    .count(),
                by_all: items.iter().filter(|i| i.by_all).count(),
                fetched: catalog::ago(snap.fetched),
                items,
            })
        }
    }
}

// ------------------------------------------------------------------ collections

#[derive(Template)]
#[template(path = "collections.html")]
struct CollectionsTpl {
    page: Page,
    message: String,
    error: String,
    list: Vec<crate::jfcollections::Collection>,
    open: Option<crate::jfcollections::Collection>,
    /// (movie folder, collection name) still waiting for Jellyfin, for the open one.
    waiting: Vec<String>,
}

#[derive(Deserialize)]
struct CollectionsQuery {
    open: Option<String>,
    msg: Option<String>,
    err: Option<String>,
}

const COLL_PAGE: &str = "/admin/jellyfin/collections";

async fn collections_page(
    State(st): State<AppState>,
    Query(q): Query<CollectionsQuery>,
) -> Response {
    let (list, error) = match crate::jfcollections::list(&st, false).await {
        Ok(v) => ((*v).clone(), q.err.unwrap_or_default()),
        Err(e) => (Vec::new(), e),
    };
    let open = q
        .open
        .as_deref()
        .and_then(|o| list.iter().find(|c| c.id == o).cloned())
        .or_else(|| list.iter().find(|c| c.mine).cloned());
    let waiting = match &open {
        Some(c) => crate::jfcollections::pending_all(&st.db)
            .await
            .into_iter()
            .filter(|p| p.0 == c.id)
            .map(|p| p.2)
            .collect(),
        None => Vec::new(),
    };
    render(CollectionsTpl {
        page: Page::nav("Collections", true),
        message: q.msg.unwrap_or_default(),
        error,
        list,
        open,
        waiting,
    })
}

async fn collection_new(State(st): State<AppState>, body: String) -> Response {
    match crate::jfcollections::create(&st, &form_value(&body, "name")).await {
        Ok(id) => redirect_with_msg(
            &format!("{COLL_PAGE}?open={id}"),
            "Collection made. Add movies from a movie's page.",
        ),
        Err(e) => redirect_with_err(COLL_PAGE, &e),
    }
}

async fn collection_remove_item(
    State(st): State<AppState>,
    Path(id): Path<String>,
    body: String,
) -> Response {
    let item = form_value(&body, "item");
    let back = format!("{COLL_PAGE}?open={id}");
    if !crate::jellyfin::valid_id(&id) {
        return redirect_with_err(COLL_PAGE, "Unknown collection.");
    }
    // A waiting movie (not in Jellyfin yet) is named by its folder.
    if let Some(folder) = item.strip_prefix("folder:") {
        crate::jfcollections::drop_pending(&st.db, &id, folder).await;
        return redirect_with_msg(&back, "No longer waiting for that movie.");
    }
    if !crate::jellyfin::valid_id(&item) {
        return redirect_with_err(&back, "Unknown movie.");
    }
    match crate::jfcollections::remove_item(&st, &id, &item).await {
        Ok(()) => redirect_with_msg(
            &back,
            "Removed from the collection (the movie itself stays).",
        ),
        Err(e) => redirect_with_err(&back, &e),
    }
}

async fn collection_delete(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    if !crate::jellyfin::valid_id(&id) {
        return redirect_with_err(COLL_PAGE, "Unknown collection.");
    }
    match crate::jfcollections::delete(&st, &id).await {
        Ok(name) => redirect_with_msg(
            COLL_PAGE,
            &format!("Collection '{name}' deleted. The movies stay in your library."),
        ),
        Err(e) => redirect_with_err(&format!("{COLL_PAGE}?open={id}"), &e),
    }
}

async fn library_folder(st: &AppState, sid: i64) -> Option<String> {
    sqlx::query_scalar("SELECT folder FROM library_movies WHERE stream_id = ?")
        .bind(sid)
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten()
}

async fn collection_add_movie(
    State(st): State<AppState>,
    Path(sid): Path<i64>,
    body: String,
) -> Response {
    let back = format!("/movies/{sid}");
    let Some(folder) = library_folder(&st, sid).await else {
        return redirect_with_err(&back, "Add the movie to your library first.");
    };
    let mut coll = form_value(&body, "coll");
    if coll == "new" {
        match crate::jfcollections::create(&st, &form_value(&body, "name")).await {
            Ok(id) => coll = id,
            Err(e) => return redirect_with_err(&back, &e),
        }
    }
    if !crate::jellyfin::valid_id(&coll) {
        return redirect_with_err(&back, "Choose a collection.");
    }
    match crate::jfcollections::add_movie(&st, &coll, &folder, sid).await {
        Ok(m) => redirect_with_msg(&back, &m),
        Err(e) => redirect_with_err(&back, &e),
    }
}

async fn collection_remove_movie(
    State(st): State<AppState>,
    Path(sid): Path<i64>,
    body: String,
) -> Response {
    let back = format!("/movies/{sid}");
    let coll = form_value(&body, "coll");
    let Some(folder) = library_folder(&st, sid).await else {
        return redirect_with_err(&back, "Not in your library.");
    };
    if !crate::jellyfin::valid_id(&coll) {
        return redirect_with_err(&back, "Unknown collection.");
    }
    crate::jfcollections::drop_pending(&st.db, &coll, &folder).await;
    match crate::jfcollections::movie_id(&st, &folder).await {
        Ok(Some(id)) => match crate::jfcollections::remove_item(&st, &coll, &id).await {
            Ok(()) => redirect_with_msg(&back, "Removed from the collection."),
            Err(e) => redirect_with_err(&back, &e),
        },
        Ok(None) => redirect_with_msg(&back, "No longer waiting to add it."),
        Err(e) => redirect_with_err(&back, &e),
    }
}

async fn jellyfin_img(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    if !crate::jellyfin::valid_id(&id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match crate::jellyfin::poster(&st, &id).await {
        Some((ct, bytes)) => (
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn jellyfin_seasons(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    match crate::jellyfin::seasons(&st, &id).await {
        Ok(seasons) => Json(serde_json::json!({"ok": true, "seasons": seasons})).into_response(),
        Err(e) => Json(serde_json::json!({"ok": false, "message": e})).into_response(),
    }
}

async fn jellyfin_remove(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    if !crate::jellyfin::valid_id(&id) {
        return Json(serde_json::json!({"ok": false, "message": "invalid id"})).into_response();
    }
    match crate::jellyfin::remove(&st, &id).await {
        Ok(m) => Json(serde_json::json!({"ok": true, "message": m})).into_response(),
        Err(e) => Json(serde_json::json!({"ok": false, "message": e})).into_response(),
    }
}

// ------------------------------------------------------------------ log viewer (admin)

const LOG_LINES_PER_PAGE: usize = 300;

#[derive(Template)]
#[template(path = "logs.html")]
struct LogsTpl {
    page: Page,
    tab: &'static str,
    dates: Vec<String>,
    date: String,
    level: String,
    q: String,
    live: bool,
    lines: Vec<crate::logfile::Line>,
    total: usize,
    page_no: usize,
    pages: usize,
    base_url: String,
    note: String,
    keep_days: i64,
}

#[derive(Deserialize)]
struct LogsQuery {
    date: Option<String>,
    level: Option<String>,
    q: Option<String>,
    page: Option<usize>,
    live: Option<String>,
}

async fn logs_page(Query(q): Query<LogsQuery>) -> Response {
    let mut dates = crate::logfile::dates();
    let today = crate::localtime::today();
    if !dates.contains(&today) {
        dates.insert(0, today.clone());
    }
    let date = q.date.filter(|d| dates.contains(d)).unwrap_or(today);
    let level = match q.level.as_deref() {
        Some(l @ ("DEBUG" | "INFO" | "WARN" | "ERROR")) => l.to_string(),
        _ => "INFO".to_string(),
    };
    let search = q.q.unwrap_or_default();
    let note = if crate::logfile::dir().is_none() {
        "Log files are off (the data folder isn't writable); only docker logs has the output."
            .to_string()
    } else {
        String::new()
    };
    let (d2, l2, s2) = (date.clone(), level.clone(), search.clone());
    let all = tokio::task::spawn_blocking(move || crate::logfile::read(&d2, &l2, &s2))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let total = all.len();
    let pages = total.div_ceil(LOG_LINES_PER_PAGE).max(1);
    let page_no = q.page.unwrap_or(1).clamp(1, pages);
    let lines: Vec<_> = all
        .into_iter()
        .skip((page_no - 1) * LOG_LINES_PER_PAGE)
        .take(LOG_LINES_PER_PAGE)
        .collect();
    let base_url = format!(
        "/admin/logs?{}",
        url::form_urlencoded::Serializer::new(String::new())
            .append_pair("date", &date)
            .append_pair("level", &level)
            .append_pair("q", &search)
            .finish()
    );
    render(LogsTpl {
        page: Page::admin("Logs"),
        tab: "logs",
        dates,
        date,
        level,
        q: search,
        live: q.live.is_some(),
        lines,
        total,
        page_no,
        pages,
        base_url,
        note,
        keep_days: crate::logfile::LOG_DAYS,
    })
}

#[derive(Deserialize)]
struct DateQuery {
    date: Option<String>,
}

async fn logs_download(Query(q): Query<DateQuery>) -> Response {
    let date = q.date.unwrap_or_else(crate::localtime::today);
    let Some(path) = crate::logfile::file_for(&date) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    "text/plain; charset=utf-8".to_string(),
                ),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"m3usort-{date}.log\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ------------------------------------------------------------------ file browser (admin)

#[derive(Template)]
#[template(path = "files.html")]
struct FilesTpl {
    page: Page,
    tab: &'static str,
    message: String,
    error: String,
    /// "movies" or "series" while browsing; "" while searching.
    root: &'static str,
    q: String,
    groups: Vec<FileGroup>,
}

/// One table on the files page: a folder being browsed, or one root's search hits.
struct FileGroup {
    root: &'static str,
    /// Heading while searching ("Movies"); empty while browsing.
    label: &'static str,
    root_dir: String,
    root_link: String,
    path: String,
    crumbs: Vec<(String, String)>,
    up_link: String,
    self_link: String,
    entries: Vec<crate::files::Entry>,
}

#[derive(Deserialize)]
struct FilesQuery {
    root: Option<String>,
    path: Option<String>,
    q: Option<String>,
    msg: Option<String>,
    err: Option<String>,
}

fn files_link(root: &str, path: &str) -> String {
    format!(
        "/admin/files?{}",
        url::form_urlencoded::Serializer::new(String::new())
            .append_pair("root", root)
            .append_pair("path", path)
            .finish()
    )
}

/// Shortest search text; one letter would list nearly everything.
const FILES_SEARCH_MIN: usize = 2;

/// List one folder of a root, or (with `needle`) the matching items in its top folder.
async fn files_group(
    st: &AppState,
    root: crate::files::Root,
    rel: std::path::PathBuf,
    needle: &str,
) -> Result<FileGroup, String> {
    use crate::files::{Root, list_matching, root_dir};
    let (label, table) = if root == Root::Movies {
        ("Movies", "library_movies")
    } else {
        ("Series", "library_series")
    };
    let Some(base) = root_dir(st, root).await else {
        return Err(format!(
            "No {} folder set (Admin → Settings → Folders).",
            label.to_lowercase()
        ));
    };
    let lib: std::collections::HashSet<String> =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT folder FROM {table}")))
            .fetch_all(&st.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let (b, r, n) = (base.clone(), rel.clone(), needle.to_string());
    let entries = tokio::task::spawn_blocking(move || list_matching(&b, &r, &lib, &n))
        .await
        .map_err(|e| e.to_string())??;
    let path = rel.to_string_lossy().to_string();
    let mut crumbs = Vec::new();
    let mut acc = std::path::PathBuf::new();
    for c in rel.components() {
        acc.push(c);
        crumbs.push((
            c.as_os_str().to_string_lossy().to_string(),
            files_link(root.as_str(), &acc.to_string_lossy()),
        ));
    }
    let up = rel
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    Ok(FileGroup {
        root: root.as_str(),
        label: if needle.is_empty() { "" } else { label },
        root_dir: base.display().to_string(),
        root_link: files_link(root.as_str(), ""),
        crumbs,
        up_link: files_link(root.as_str(), &up),
        self_link: format!(
            "{}{}",
            files_link(root.as_str(), ""),
            url::form_urlencoded::byte_serialize(prefix.as_bytes()).collect::<String>()
        ),
        path,
        entries,
    })
}

async fn files_page(State(st): State<AppState>, Query(q): Query<FilesQuery>) -> Response {
    use crate::files::{Root, clean_rel};
    let search = q.q.as_deref().unwrap_or("").trim().to_lowercase();
    let mut errors: Vec<String> = q.err.into_iter().filter(|e| !e.is_empty()).collect();
    let mut groups = Vec::new();
    let mut root = "";
    if search.chars().count() >= FILES_SEARCH_MIN {
        // Search the top folders of both roots: movie or show doesn't matter.
        for r in [Root::Movies, Root::Series] {
            if crate::files::root_dir(&st, r).await.is_none() {
                continue; // a root that isn't set up has nothing to find
            }
            match files_group(&st, r, std::path::PathBuf::new(), &search).await {
                Ok(g) => groups.push(g),
                Err(e) => errors.push(e),
            }
        }
    } else {
        let r = q
            .root
            .as_deref()
            .and_then(Root::parse)
            .unwrap_or(Root::Movies);
        root = r.as_str();
        let rel = q.path.as_deref().and_then(clean_rel).unwrap_or_default();
        match files_group(&st, r, rel, "").await {
            Ok(g) => groups.push(g),
            Err(e) => errors.push(e),
        }
    }
    render(FilesTpl {
        page: Page::admin("Files"),
        tab: "files",
        message: q.msg.unwrap_or_default(),
        error: errors.join(" "),
        root,
        q: q.q.unwrap_or_default().trim().to_string(),
        groups,
    })
}

async fn files_delete(State(st): State<AppState>, body: String) -> Response {
    use crate::files::{Root, clean_rel, delete, root_dir};
    let root = Root::parse(&form_value(&body, "root")).unwrap_or(Root::Movies);
    let rel_s = form_value(&body, "path");
    let search = form_value(&body, "q");
    let back = |key: &str, text: &str| {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        if search.trim().is_empty() {
            ser.append_pair("root", root.as_str())
                .append_pair("path", &rel_s);
        } else {
            ser.append_pair("q", search.trim());
        }
        let q: String = ser.append_pair(key, text).finish();
        Redirect::to(&format!("/admin/files?{q}")).into_response()
    };
    let Some(rel) = clean_rel(&rel_s) else {
        return back("err", "invalid path");
    };
    let Some(base) = root_dir(&st, root).await else {
        return back("err", "folder not set");
    };
    let names = form_list(&body, "name");
    if names.is_empty() {
        return back("err", "nothing selected");
    }
    let (b, r, n) = (base.clone(), rel.clone(), names.clone());
    let Ok((done, refused, top)) = tokio::task::spawn_blocking(move || delete(&b, &r, &n)).await
    else {
        return back("err", "delete failed");
    };
    // Deleted title folders leave M3Usort's library, so the VOD run doesn't re-add them.
    let table = if root == Root::Movies {
        "library_movies"
    } else {
        "library_series"
    };
    let mut unlisted = 0;
    for f in &top {
        unlisted += sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE folder = ?"
        )))
        .bind(f)
        .execute(&st.db)
        .await
        .map(|r| r.rows_affected())
        .unwrap_or(0);
    }
    tracing::info!(
        "file browser: deleted {done} item(s) in {}/{}{}",
        base.display(),
        rel.display(),
        if refused.is_empty() {
            String::new()
        } else {
            format!("; refused: {}", refused.join("; "))
        }
    );
    if done > 0 {
        *st.jellyfin.lock().await = None;
        let st2 = st.clone();
        tokio::spawn(async move {
            let mut log = crate::library::RunLog::default();
            crate::library::refresh_jellyfin(&st2, &mut log).await;
        });
    }
    let mut msg = format!("Deleted {done} item(s).");
    if unlisted > 0 {
        msg.push_str(&format!(" {unlisted} taken off the library list."));
    }
    if refused.is_empty() {
        back("msg", &msg)
    } else {
        back("err", &format!("{msg} Not deleted: {}", refused.join("; ")))
    }
}

// ------------------------------------------------------------------ backups (admin)

/// Largest backup accepted for restore (the database compresses well; this is
/// far above any real one).
const RESTORE_MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;

#[derive(Template)]
#[template(path = "backups.html")]
struct BackupsTpl {
    page: Page,
    tab: &'static str,
    message: String,
    error: String,
    last: Option<crate::backup::Last>,
    last_when: String,
    schedule: String,
    backups: Vec<crate::backup::Local>,
    restore_url: &'static str,
}

#[derive(Deserialize)]
struct MsgErrQuery {
    msg: Option<String>,
    err: Option<String>,
}

async fn backups_page(State(st): State<AppState>, Query(q): Query<MsgErrQuery>) -> Response {
    let last = crate::backup::last(&st.db).await;
    let all: std::collections::HashMap<String, String> = s::get_all(&st.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let enabled = all.get(s::BACKUP_ENABLED).is_none_or(|v| v == "1");
    let mut schedule = if enabled {
        format!(
            "Daily at {}, keeping the newest {}",
            all.get(s::BACKUP_TIME)
                .cloned()
                .unwrap_or_else(|| crate::backup::DEFAULT_TIME.into()),
            all.get(s::BACKUP_KEEP)
                .cloned()
                .unwrap_or_else(|| crate::backup::DEFAULT_KEEP.to_string())
        )
    } else {
        "Daily backup is off".to_string()
    };
    if all.get(s::SMB_ENABLED).map(String::as_str) == Some("1") {
        schedule.push_str(&format!(
            ", also copied to \\\\{}\\{}",
            all.get(s::SMB_HOST).cloned().unwrap_or_default(),
            all.get(s::SMB_SHARE).cloned().unwrap_or_default()
        ));
    }
    let backups = tokio::task::spawn_blocking(crate::backup::list)
        .await
        .unwrap_or_default();
    render(BackupsTpl {
        page: Page::admin("Backups"),
        tab: "backups",
        message: q.msg.unwrap_or_default(),
        error: q.err.unwrap_or_default(),
        last_when: last
            .as_ref()
            .map(|l| catalog::ago(l.at))
            .unwrap_or_default(),
        last,
        schedule,
        backups,
        restore_url: "/admin/backups/restore",
    })
}

async fn backups_run(State(st): State<AppState>) -> Response {
    let last = crate::backup::run(&st, "manual").await;
    let text = if last.smb.is_empty() {
        last.message.clone()
    } else {
        format!("{} — SMB: {}", last.message, last.smb)
    };
    if last.ok {
        redirect_with_msg("/admin/backups", &text)
    } else {
        redirect_with_err("/admin/backups", &text)
    }
}

async fn backups_download(Path(name): Path<String>) -> Response {
    let Some(path) = crate::backup::local_path(&name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/gzip".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn backups_delete(Path(name): Path<String>) -> Response {
    match crate::backup::delete_local(&name) {
        Ok(()) => redirect_with_msg("/admin/backups", "Backup deleted."),
        Err(e) => redirect_with_err("/admin/backups", &format!("Delete failed: {e}")),
    }
}

async fn backups_restore(headers: HeaderMap, body: axum::body::Bytes) -> Response {
    restore_and_restart(body.to_vec(), without_credentials(&headers)).await
}

/// The restore form's "made with another key" box.
pub fn without_credentials(headers: &HeaderMap) -> bool {
    headers
        .get("x-without-credentials")
        .and_then(|v| v.to_str().ok())
        == Some("1")
}

/// Check and stage a backup, answer, then exit so Docker (restart policy)
/// starts M3Usort again; at that start the backup replaces the database.
pub async fn restore_and_restart(data: Vec<u8>, without_credentials: bool) -> Response {
    let size = data.len();
    match crate::backup::stage_restore(data, without_credentials).await {
        Ok(info) => {
            tracing::warn!(
                "restore: backup accepted ({}), restarting to put it in place",
                crate::files::human(size as u64)
            );
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                std::process::exit(0);
            });
            let creds = if info.without_credentials {
                "made with another key: restored without its credentials; enter the provider (and other) passwords again under Admin → Settings".to_string()
            } else {
                format!("{} credential(s)", info.secrets)
            };
            Json(serde_json::json!({
                "ok": true,
                "message": format!(
                    "Backup OK ({creds}; {} movie(s) and {} series in the library, {} catalog titles).",
                    info.library_movies, info.library_series, info.catalog
                )
            }))
            .into_response()
        }
        Err(e) => {
            tracing::warn!("restore refused: {e:#}");
            Json(serde_json::json!({"ok": false, "message": format!("Not restored: {e:#}")}))
                .into_response()
        }
    }
}

// ------------------------------------------------------------------ import from the Python version (admin)

fn not_text() -> Response {
    Json(serde_json::json!({"ok": false, "message": "This is not a text file (config.py)."}))
        .into_response()
}

async fn import_preview(State(st): State<AppState>, body: axum::body::Bytes) -> Response {
    let Ok(src) = String::from_utf8(body.to_vec()) else {
        return not_text();
    };
    match crate::pyimport::preview(&st.db, &src).await {
        Ok(p) => Json(serde_json::json!({"ok": true, "preview": p})).into_response(),
        Err(e) => Json(serde_json::json!({"ok": false, "message": e})).into_response(),
    }
}

async fn import_apply(State(st): State<AppState>, body: axum::body::Bytes) -> Response {
    let Ok(src) = String::from_utf8(body.to_vec()) else {
        return not_text();
    };
    match crate::pyimport::apply(&st.db, &src).await {
        Ok(m) => {
            tracing::info!("import from the Python config.py: {m}");
            Json(serde_json::json!({"ok": true, "message": m})).into_response()
        }
        Err(e) => Json(serde_json::json!({"ok": false, "message": e})).into_response(),
    }
}
