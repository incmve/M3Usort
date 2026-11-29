//! Optional Gluetun VPN card: reads the public IP, city and country from the
//! Gluetun control server (GET /v1/publicip/ip), as the Python version did.
//! Read-only: M3Usort never calls the routes that change Gluetun.

use std::time::{Duration, Instant};

use reqwest::{Client, Url};
use serde::Serialize;
use serde_json::Value;

use crate::integrations::{as_text, root_cause};
use crate::settings as s;
use crate::web::AppState;

/// The dashboard waits at most this long; a slow Gluetun shows as unreachable.
const TIMEOUT: Duration = Duration::from_secs(3);
/// One request per minute at most, however often the dashboard is opened.
const CACHE: Duration = Duration::from_secs(60);

#[derive(Clone, Serialize)]
pub struct Vpn {
    pub ok: bool,
    pub ip: String,
    /// "Amsterdam, Netherlands" (whatever Gluetun knows of it).
    pub place: String,
    pub error: String,
    /// Card text when not ok: "Unreachable", "VPN down" or "Refused".
    pub state: String,
    pub url: String,
    pub checked: String,
}

pub struct Cached {
    at: Instant,
    url: String,
    vpn: Vpn,
}

pub type Cache = std::sync::Arc<tokio::sync::Mutex<Option<Cached>>>;

/// IP and place, or a short reason it failed.
pub async fn fetch(client: &Client, base: &str, api_key: &str) -> Result<(String, String), String> {
    let base = base.trim().trim_end_matches('/');
    let url = Url::parse(&format!("{base}/v1/publicip/ip"))
        .map_err(|e| format!("Not a valid URL: {e}"))?;
    let mut req = client.get(url).timeout(TIMEOUT);
    if !api_key.trim().is_empty() {
        req = req.header("X-API-Key", api_key.trim());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Cannot reach {base}: {}", root_cause(&e)))?;
    match resp.status().as_u16() {
        200 => {}
        401 | 403 => {
            return Err(if api_key.trim().is_empty() {
                "Gluetun wants authentication: set an API key (and allow GET /v1/publicip/ip for it)".into()
            } else {
                "Gluetun refused the API key (is GET /v1/publicip/ip in its role?)".into()
            });
        }
        404 => return Err("No Gluetun control server at this URL (404)".into()),
        code => return Err(format!("Gluetun answered HTTP {code}")),
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|_| "Answer is not Gluetun JSON".to_string())?;
    parse(&body)
}

fn parse(body: &Value) -> Result<(String, String), String> {
    let field = |k: &str| body.get(k).map(as_text).unwrap_or_default();
    let ip = field("public_ip");
    if ip.is_empty() {
        return Err("Gluetun has no public IP (VPN down or still connecting)".into());
    }
    let place: Vec<String> = [field("city"), field("country")]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    Ok((ip, place.join(", ")))
}

/// Settings page test: a one-line result.
/// Gluetun answering without an IP (VPN reconnecting) still saves: the URL is right.
pub async fn test(client: &Client, base: &str, api_key: &str) -> Result<String, String> {
    let (ip, place) = match fetch(client, base, api_key).await {
        Err(e) if state_of(&e) == "VPN down" => {
            return Ok(
                "Gluetun answered, but has no public IP right now (VPN down or still connecting)"
                    .into(),
            );
        }
        r => r?,
    };
    Ok(if place.is_empty() {
        format!("Gluetun answered: {ip}")
    } else {
        format!("Gluetun answered: {ip} · {place}")
    })
}

/// The dashboard card, or None when no Gluetun URL is set.
pub async fn status(st: &AppState) -> Option<Vpn> {
    let url = s::get(&st.db, s::GLUETUN_URL)
        .await
        .ok()
        .flatten()
        .filter(|u| !u.trim().is_empty())?;
    let mut cache = st.gluetun.lock().await;
    if let Some(c) = cache.as_ref()
        && c.url == url
        && c.at.elapsed() < CACHE
    {
        return Some(c.vpn.clone());
    }
    let key = s::get_secret(&st.db, &st.key, s::SECRET_GLUETUN_API_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let checked = crate::localtime::now().strftime("%H:%M:%S").to_string();
    let vpn = match fetch(&st.http, &url, &key).await {
        Ok((ip, place)) => Vpn {
            ok: true,
            ip,
            place,
            error: String::new(),
            state: String::new(),
            url: url.clone(),
            checked,
        },
        Err(e) => {
            tracing::debug!("gluetun: {e}");
            Vpn {
                ok: false,
                ip: String::new(),
                place: String::new(),
                state: state_of(&e).into(),
                error: e,
                url: url.clone(),
                checked,
            }
        }
    };
    *cache = Some(Cached {
        at: Instant::now(),
        url,
        vpn: vpn.clone(),
    });
    Some(vpn)
}

fn state_of(error: &str) -> &'static str {
    if error.starts_with("Gluetun has no public IP") {
        "VPN down"
    } else if error.contains("authentication") || error.contains("refused the API key") {
        "Refused"
    } else {
        "Unreachable"
    }
}

/// Forget the cached answer (after the settings change).
pub async fn clear(st: &AppState) {
    *st.gluetun.lock().await = None;
}

#[cfg(test)]
mod tests {
    use super::parse;
    use serde_json::json;

    #[test]
    fn parses_gluetun_answers() {
        let full = json!({"public_ip":"185.107.56.21","city":"Amsterdam","country":"Netherlands","region":"North Holland"});
        assert_eq!(
            parse(&full).unwrap(),
            ("185.107.56.21".into(), "Amsterdam, Netherlands".into())
        );
        // Older Gluetun: IP only.
        assert_eq!(
            parse(&json!({"public_ip":"1.2.3.4"})).unwrap(),
            ("1.2.3.4".into(), String::new())
        );
        // VPN down: empty IP.
        assert!(parse(&json!({"public_ip":""})).is_err());
    }
}
