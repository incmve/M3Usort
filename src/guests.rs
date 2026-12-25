//! What guests can do (Admin → Users → "What guests can do").
//!
//! Guests are everyone without the admin password: on your own networks without
//! login, users logged in from outside, and everyone the reverse proxy logged in.
//! Each right hides its menu item AND blocks its pages and actions.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use sqlx::SqlitePool;

use crate::settings as s;
use crate::web::AppState;

/// Setting: comma-separated rights guests have ("dashboard,refresh,browse,add,wanted,live").
const KEY: &str = "guest_rights";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights {
    pub dashboard: bool,
    /// "Refresh catalog now" on the dashboard (needs dashboard).
    pub refresh: bool,
    pub browse: bool,
    pub add: bool,
    pub wanted: bool,
    pub live: bool,
}

impl Rights {
    pub const ALL: Rights = Rights {
        dashboard: true,
        refresh: true,
        browse: true,
        add: true,
        wanted: true,
        live: true,
    };

    fn parse(v: &str) -> Rights {
        let has = |k: &str| v.split(',').any(|p| p.trim() == k);
        let browse = has("browse");
        let dashboard = has("dashboard");
        Rights {
            dashboard,
            refresh: dashboard && has("refresh"),
            browse,
            add: browse && has("add"),
            wanted: has("wanted"),
            live: has("live"),
        }
    }

    fn encode(self) -> String {
        [
            (self.dashboard, "dashboard"),
            (self.refresh, "refresh"),
            (self.browse, "browse"),
            (self.add, "add"),
            (self.wanted, "wanted"),
            (self.live, "live"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, k)| *k)
        .collect::<Vec<_>>()
        .join(",")
    }

    /// Where a guest lands: the first page they may see.
    fn home(self) -> Option<&'static str> {
        if self.dashboard {
            Some("/")
        } else if self.browse {
            Some("/movies")
        } else if self.wanted {
            Some("/wanted")
        } else if self.live {
            Some("/live")
        } else {
            None
        }
    }
}

impl Rights {
    /// For guests until the admin saves: everything except refreshing the catalog.
    pub const DEFAULT: Rights = Rights {
        refresh: false,
        ..Rights::ALL
    };
}

static RIGHTS: std::sync::RwLock<Rights> = std::sync::RwLock::new(Rights::DEFAULT);

/// The guests' rights (cached; read on every page).
pub fn rights() -> Rights {
    RIGHTS.read().map(|g| *g).unwrap_or(Rights::DEFAULT)
}

/// Load at startup. The old "Live TV for guests" switch carries over once.
pub async fn load(db: &SqlitePool) {
    let r = match s::get(db, KEY).await.ok().flatten() {
        Some(v) => Rights::parse(&v),
        None => {
            let live_off = s::get(db, s::LIVE_GUESTS).await.ok().flatten().as_deref() == Some("0");
            Rights {
                live: !live_off,
                ..Rights::DEFAULT
            }
        }
    };
    if let Ok(mut g) = RIGHTS.write() {
        *g = r;
    }
}

pub async fn save(db: &SqlitePool, r: Rights) -> anyhow::Result<()> {
    let r = Rights {
        add: r.browse && r.add,
        refresh: r.dashboard && r.refresh,
        ..r
    };
    s::set(db, KEY, &r.encode()).await?;
    if let Ok(mut g) = RIGHTS.write() {
        *g = r;
    }
    tracing::info!(
        "guest rights: {}",
        if r.encode().is_empty() {
            "none".into()
        } else {
            r.encode()
        }
    );
    Ok(())
}

/// The right a guest needs for this path; None = not a guest page (login,
/// setup, playlist download, admin pages: those have their own checks).
fn needed(method: &Method, path: &str) -> Option<Need> {
    let p = path;
    let under = |base: &str| p == base || p.starts_with(&format!("{base}/"));
    if p == "/" || p == "/api/account" {
        Some(|r| r.dashboard)
    } else if p == "/catalog/refresh" {
        Some(|r| r.refresh)
    } else if (p.starts_with("/library/movie/") || p.starts_with("/library/series/"))
        && method == Method::POST
    {
        Some(|r| r.add)
    } else if under("/movies")
        || under("/series")
        || p == "/new"
        || under("/actor")
        || p == "/discover"
    {
        Some(|r| r.browse)
    } else if under("/wanted") {
        Some(|r| r.wanted)
    } else if under("/live") || p == "/api/live/status" || p == "/static/mpegts.js" {
        Some(|r| r.live)
    } else if p.starts_with("/img/live/") {
        Some(|r| r.live)
    } else if p.starts_with("/img/") {
        Some(|r| r.browse || r.wanted)
    } else {
        None
    }
}

type Need = fn(Rights) -> bool;

#[derive(askama::Template)]
#[template(path = "guest_none.html")]
struct NoneTpl {
    page: crate::web::Page,
}

/// Blocks what guests may not do. Runs after the login checks.
pub async fn gate(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let Some(need) = needed(req.method(), req.uri().path()) else {
        return next.run(req).await;
    };
    if st.is_admin(req.headers()).await {
        return next.run(req).await;
    }
    let r = rights();
    if need(r) {
        return next.run(req).await;
    }
    if req.method() != Method::GET {
        return (StatusCode::FORBIDDEN, "Not allowed for guests").into_response();
    }
    match r.home() {
        Some(home) if home != req.uri().path() => Redirect::to(home).into_response(),
        _ => {
            let mut resp = crate::web::render_page(NoneTpl {
                page: crate::web::Page::nav("M3Usort", false),
            });
            *resp.status_mut() = StatusCode::FORBIDDEN;
            resp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_encode() {
        assert_eq!(Rights::parse(&Rights::ALL.encode()), Rights::ALL);
        let r = Rights::parse("add,live");
        assert!(!r.browse && !r.add && r.live, "add needs browse");
        assert_eq!(Rights::parse("").home(), None);
        assert_eq!(Rights::parse("wanted,live").home(), Some("/wanted"));
    }

    #[test]
    fn paths_map_to_rights() {
        let get = Method::GET;
        let post = Method::POST;
        let check = |m: &Method, p: &str, r: Rights| needed(m, p).map(|f| f(r));
        let none = Rights::parse("");
        for p in [
            "/",
            "/movies",
            "/movies/5",
            "/series/2",
            "/new",
            "/actor/9",
            "/wanted",
            "/live",
            "/live/stream/3",
            "/img/movie/1",
        ] {
            assert_eq!(check(&get, p, none), Some(false), "{p}");
            assert_eq!(check(&get, p, Rights::ALL), Some(true), "{p}");
        }
        assert_eq!(
            check(&post, "/library/movie/1", Rights::parse("browse")),
            Some(false)
        );
        assert_eq!(
            check(&post, "/library/movie/1", Rights::parse("browse,add")),
            Some(true)
        );
        assert_eq!(
            check(&post, "/wanted/3/delete", Rights::parse("wanted")),
            Some(true)
        );
        assert_eq!(
            check(&post, "/catalog/refresh", Rights::DEFAULT),
            Some(false)
        );
        assert_eq!(
            check(
                &post,
                "/catalog/refresh",
                Rights::parse("dashboard,refresh")
            ),
            Some(true)
        );
        assert!(!Rights::parse("refresh").refresh, "refresh needs dashboard");
        assert_eq!(
            check(&get, "/img/live/4", Rights::parse("browse")),
            Some(false)
        );
        for p in [
            "/login",
            "/m3u/x.m3u",
            "/setup",
            "/healthcheck",
            "/admin",
            "/library",
            "/playlist",
        ] {
            assert_eq!(check(&get, p, none), None, "{p}");
        }
    }
}
