//! Images the browser can't load itself, passed through M3Usort.
//!
//! Provider images often point to a LAN address: an IPTV proxy rewrites them
//! to e.g. `http://192.168.0.58:8080/resource/…`. From outside, a browser
//! can't reach a LAN address at all and waits for a timeout. Such images are
//! shown as `/img/<kind>/<id>`:
//! M3Usort looks the address up in its own catalog (so this is no open
//! proxy), fetches it once and keeps it in `imgcache/` (about 200 MB, oldest
//! removed first).
//!
//! Only LAN addresses: M3Usort never fetches from an internet host here, so
//! provider traffic keeps going through whatever the LAN proxy routes it over
//! (e.g. a VPN), never straight from M3Usort.

use std::net::IpAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::catalog::Kind;
use crate::web::AppState;

const MAX_CACHE: u64 = 200 * 1024 * 1024;
const MAX_IMAGE: usize = 5 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Called once at startup with the data folder.
pub fn init(data_dir: &FsPath) {
    let _ = DIR.set(data_dir.join("imgcache"));
}

/// An address a browser elsewhere can't load: a host on a private network
/// (LAN IP, loopback, link-local, `localhost`, `*.local`, `*.lan`, `*.home`,
/// `*.internal`). Internet hosts are never fetched by M3Usort.
pub fn needs_proxy(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    match u.host() {
        Some(url::Host::Ipv4(ip)) => private(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => private(IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => {
            let d = d.to_ascii_lowercase();
            d == "localhost"
                || [".local", ".lan", ".home", ".internal", ".localhost"]
                    .iter()
                    .any(|s| d.ends_with(s))
        }
        None => false,
    }
}

fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => {
            v.is_loopback()
                || (v.segments()[0] & 0xfe00) == 0xfc00 // unique local
                || (v.segments()[0] & 0xffc0) == 0xfe80 // link local
        }
    }
}

/// What a tile or detail page shows for this image: the address itself, or
/// `/img/<kind>/<id>` (`?f=1` for the fallback image) when the browser may
/// not reach it.
pub fn shown(kind: Kind, id: i64, url: &str, fallback: bool) -> String {
    if url.is_empty() || !needs_proxy(url) {
        return url.to_string();
    }
    format!(
        "/img/{}/{id}{}",
        kind.as_str(),
        if fallback { "?f=1" } else { "" }
    )
}

#[derive(Deserialize)]
pub struct ImgQuery {
    #[serde(default)]
    f: Option<String>,
}

/// GET /img/{kind}/{id}: the image of a catalog title (same order as the tiles:
/// TMDB poster first, provider image as fallback), or `/img/live/<pos>`: a
/// channel logo from the playlist.
pub async fn serve(
    State(st): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
    Query(q): Query<ImgQuery>,
) -> Response {
    let url = match kind.as_str() {
        "live" => match crate::playlist::logo_of(&st.db, id).await {
            Some(u) => u,
            None => return StatusCode::NOT_FOUND.into_response(),
        },
        k => {
            let kind = match k {
                "movie" => Kind::Movie,
                "series" => Kind::Series,
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            let Some((image, fallback)) = crate::catalog::images(&st.db, kind, id).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if q.f.is_some() { fallback } else { image }
        }
    };
    if url.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !needs_proxy(&url) {
        return Redirect::temporary(&url).into_response();
    }
    match cached_or_fetch(&st, &url).await {
        Some((ct, bytes)) => (
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, "private, max-age=604800".to_string()),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn cache_path(url: &str) -> Option<PathBuf> {
    let h = hex::encode(Sha256::digest(url.as_bytes()));
    Some(DIR.get()?.join(h))
}

/// Cached file: first line content type, then the bytes.
async fn cached_or_fetch(st: &AppState, url: &str) -> Option<(String, Vec<u8>)> {
    let path = cache_path(url)?;
    if let Ok(data) = tokio::fs::read(&path).await
        && let Some(nl) = data.iter().position(|b| *b == b'\n')
    {
        let ct = String::from_utf8_lossy(&data[..nl]).into_owned();
        return Some((ct, data[nl + 1..].to_vec()));
    }
    let resp = st
        .http
        .get(url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !ct.starts_with("image/") {
        tracing::debug!("img: {url} is not an image ({ct})");
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() > MAX_IMAGE {
        return None;
    }
    let mut file = Vec::with_capacity(ct.len() + 1 + bytes.len());
    file.extend_from_slice(ct.as_bytes());
    file.push(b'\n');
    file.extend_from_slice(&bytes);
    if let Some(dir) = path.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let tmp = path.with_extension("tmp");
    if tokio::fs::write(&tmp, &file).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &path).await;
    }
    maybe_prune();
    Some((ct, bytes.to_vec()))
}

/// Every 50 new images: keep the cache under MAX_CACHE, oldest out first.
fn maybe_prune() {
    static WRITES: AtomicU32 = AtomicU32::new(0);
    if !WRITES.fetch_add(1, Ordering::Relaxed).is_multiple_of(50) {
        return;
    }
    let Some(dir) = DIR.get().cloned() else {
        return;
    };
    tokio::task::spawn_blocking(move || prune(&dir, MAX_CACHE));
}

fn prune(dir: &FsPath, max: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            if !m.is_file() {
                return None;
            }
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max {
        return;
    }
    files.sort_by_key(|f| f.0);
    for (_, len, p) in files {
        if total <= max {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total -= len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_images_go_through_m3usort() {
        assert!(needs_proxy(
            "http://192.168.0.58:8080/resource/abc/aHR0cHM6/x.jpg"
        ));
        assert!(
            !needs_proxy("http://provider.example/x.jpg"),
            "internet host: never fetched by M3Usort (provider traffic stays on its own route)"
        );
        assert!(needs_proxy("https://10.0.0.5/x.jpg"));
        assert!(needs_proxy("https://nas.local/x.jpg"));
        assert!(needs_proxy("https://[fd00::1]/x.jpg"));
        assert!(!needs_proxy("https://image.tmdb.org/t/p/w500/x.jpg"));
        assert!(!needs_proxy("https://8.8.8.8/x.jpg"));
        assert!(!needs_proxy("not a url"));
        assert_eq!(
            shown(Kind::Movie, 7, "http://192.168.0.58/x.jpg", false),
            "/img/movie/7"
        );
        assert_eq!(
            shown(Kind::Series, 7, "http://192.168.0.58/x.jpg", true),
            "/img/series/7?f=1"
        );
        assert_eq!(
            shown(Kind::Movie, 7, "https://image.tmdb.org/a.jpg", false),
            "https://image.tmdb.org/a.jpg"
        );
        assert_eq!(shown(Kind::Movie, 7, "", false), "");
    }

    #[test]
    fn prune_keeps_the_newest() {
        let dir = std::env::temp_dir().join(format!("m3u-imgcache-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for i in 0..5 {
            std::fs::write(dir.join(format!("f{i}")), vec![0u8; 100]).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        prune(&dir, 250);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["f3", "f4"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
