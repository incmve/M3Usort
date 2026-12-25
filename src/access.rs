//! Trusted networks.
//!
//! - M3USORT_GUEST_NETWORKS: clients from these ranges use the guest pages
//!   without logging in. Anyone else must log in as admin first. Admin pages
//!   always need the admin password, from any network.
//!   Unset or empty: loopback, private LAN ranges, Tailscale (100.64.0.0/10)
//!   and IPv6 ULA/link-local. "none": nobody (always log in).
//!   0.0.0.0/0,::/0: everyone (the old behaviour).
//! - M3USORT_TRUSTED_PROXIES: reverse proxies (e.g. zoraxy) whose
//!   X-Forwarded-For header gives the real client IP. Only these: anyone else
//!   could fake the header. Unset: the header is ignored.
//!
//! Invalid entries are skipped with an error in the log (that only ever narrows
//! access); when nothing valid is left, the default applies.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};

use crate::web::AppState;

pub const DEFAULT_GUEST_NETWORKS: &str =
    "127.0.0.0/8,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,100.64.0.0/10,::1/128,fc00::/7,fe80::/10";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    pub fn parse(s: &str) -> Option<Net> {
        let s = s.trim();
        let (ip, prefix) = match s.split_once('/') {
            Some((ip, p)) => (ip.trim(), Some(p.trim().parse::<u8>().ok()?)),
            None => (s, None),
        };
        let addr = ip.parse::<IpAddr>().ok()?.to_canonical();
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        (prefix <= max).then_some(Net { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - self.prefix)
                };
                u32::from(n) & mask == u32::from(i) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - self.prefix)
                };
                u128::from(n) & mask == u128::from(i) & mask
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// Parse a comma list. Returns (valid nets, invalid entries).
pub fn parse_list(s: &str) -> (Vec<Net>, Vec<String>) {
    let mut ok = Vec::new();
    let mut bad = Vec::new();
    for part in s
        .split([',', ' ', ';'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        match Net::parse(part) {
            Some(n) => ok.push(n),
            None => bad.push(part.to_string()),
        }
    }
    (ok, bad)
}

#[derive(Debug, Clone)]
pub struct Access {
    pub guests: Vec<Net>,
    pub proxies: Vec<Net>,
    /// Human-readable, for the admin page.
    pub guests_text: String,
}

impl Access {
    pub fn from_values(guests: Option<&str>, proxies: Option<&str>) -> Access {
        let g = guests.map(str::trim).unwrap_or("");
        let (guests, guests_text) = if g.eq_ignore_ascii_case("none") {
            (Vec::new(), "none (everyone logs in)".to_string())
        } else {
            let (mut nets, bad) = parse_list(if g.is_empty() {
                DEFAULT_GUEST_NETWORKS
            } else {
                g
            });
            if !bad.is_empty() {
                tracing::error!(
                    "M3USORT_GUEST_NETWORKS: ignored invalid entries: {}",
                    bad.join(", ")
                );
            }
            if nets.is_empty() {
                tracing::error!("M3USORT_GUEST_NETWORKS has no valid entry; using the default");
                nets = parse_list(DEFAULT_GUEST_NETWORKS).0;
            }
            let text = if g.is_empty() {
                "default (private LAN ranges, loopback, Tailscale 100.x)".to_string()
            } else {
                nets.iter()
                    .map(Net::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            (nets, text)
        };
        let (proxies, bad) = parse_list(proxies.unwrap_or(""));
        if !bad.is_empty() {
            tracing::error!(
                "M3USORT_TRUSTED_PROXIES: ignored invalid entries: {}",
                bad.join(", ")
            );
        }
        Access {
            guests,
            proxies,
            guests_text,
        }
    }

    pub fn is_guest_network(&self, ip: IpAddr) -> bool {
        self.guests.iter().any(|n| n.contains(ip))
    }

    pub fn is_proxy(&self, ip: IpAddr) -> bool {
        self.proxies.iter().any(|n| n.contains(ip))
    }

    /// The real client: the peer, or, when the peer is a trusted proxy, the
    /// right-most X-Forwarded-For address that isn't a trusted proxy itself.
    pub fn client_ip(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let peer = peer.to_canonical();
        if !self.is_proxy(peer) {
            return peer;
        }
        let chain: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect();
        for hop in chain.iter().rev() {
            let Ok(ip) = hop.parse::<IpAddr>().map(|i| i.to_canonical()) else {
                return peer; // garbage in the chain: don't trust any of it
            };
            if !self.is_proxy(ip) {
                return ip;
            }
        }
        peer
    }
}

static ACCESS: OnceLock<Access> = OnceLock::new();

pub fn init() {
    let a = Access::from_values(
        std::env::var("M3USORT_GUEST_NETWORKS").ok().as_deref(),
        std::env::var("M3USORT_TRUSTED_PROXIES").ok().as_deref(),
    );
    tracing::info!(
        "guest networks: {}{}",
        a.guests_text,
        if a.proxies.is_empty() {
            String::new()
        } else {
            format!(
                "; trusted proxies: {}",
                a.proxies
                    .iter()
                    .map(Net::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    );
    let _ = ACCESS.set(a);
}

pub fn get() -> &'static Access {
    ACCESS.get_or_init(|| Access::from_values(None, None))
}

/// Internal request header: set (only) by `real_ip` when the client is outside.
/// Whatever a client sends under this name is removed first.
const OUTSIDE_HEADER: &str = "x-m3usort-outside";

/// Internal request header: set (only) by `real_ip` when the request came
/// from a trusted proxy. Whatever a client sends under this name is removed.
const VIA_PROXY_HEADER: &str = "x-m3usort-via-proxy";

/// The request came from a trusted proxy (so its identity headers count).
pub fn via_trusted_proxy(headers: &HeaderMap) -> bool {
    headers.contains_key(VIA_PROXY_HEADER)
}

/// A request came through a proxy that isn't in M3USORT_TRUSTED_PROXIES.
static UNTRUSTED_PROXY_SEEN: AtomicBool = AtomicBool::new(false);

/// Outside = from an address outside the guest networks, or through a proxy
/// that isn't trusted (an X-Forwarded-For header from anyone but a trusted
/// proxy). So a missing or wrong M3USORT_TRUSTED_PROXIES never lets an
/// internet visitor in as a LAN guest; with it set, the real address decides.
fn outside(peer: IpAddr, client: IpAddr, headers: &HeaderMap) -> bool {
    outside_in(get(), peer, client, headers)
}

fn outside_in(a: &Access, peer: IpAddr, client: IpAddr, headers: &HeaderMap) -> bool {
    (headers.contains_key("x-forwarded-for") && !a.is_proxy(peer.to_canonical()))
        || !a.is_guest_network(client)
}

/// The client is outside (see `outside`); for handlers that only have headers.
pub fn is_outside(headers: &HeaderMap) -> bool {
    headers.contains_key(OUTSIDE_HEADER)
}

/// Came in over HTTPS at the proxy: cookies can be Secure.
pub fn is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

/// Requests came through a proxy that isn't trusted (shown on the Users page).
pub fn untrusted_proxy_seen() -> bool {
    UNTRUSTED_PROXY_SEEN.load(Ordering::Relaxed)
}

/// Outermost layer: replace the peer address with the real client address
/// (via a trusted proxy), so every handler (login lockout, playlist, wizard)
/// sees the client, not the proxy; and mark requests from outside.
pub async fn real_ip(mut req: Request, next: Next) -> Response {
    req.headers_mut().remove(OUTSIDE_HEADER);
    req.headers_mut().remove(VIA_PROXY_HEADER);
    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() {
        let ip = get().client_ip(peer.ip(), req.headers());
        if get().is_proxy(peer.ip().to_canonical()) {
            req.headers_mut()
                .insert(VIA_PROXY_HEADER, axum::http::HeaderValue::from_static("1"));
        }
        if req.headers().contains_key("x-forwarded-for")
            && !get().is_proxy(peer.ip().to_canonical())
        {
            UNTRUSTED_PROXY_SEEN.store(true, Ordering::Relaxed);
        }
        if outside(peer.ip(), ip, req.headers()) {
            req.headers_mut()
                .insert(OUTSIDE_HEADER, axum::http::HeaderValue::from_static("1"));
        }
        if ip != peer.ip() {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(ip, peer.port())));
        }
    }
    next.run(req).await
}

/// Paths outside the guest-network check (each has its own protection or is harmless).
fn open_path(p: &str) -> bool {
    p == "/healthcheck"
        || p == "/favicon.png"
        || p == "/favicon.ico"
        || p == "/login"
        || p.starts_with("/login/") // own checks: a pending login
        || p == "/logout"
        || p == "/setup"
        || p.starts_with("/setup/") // own gate: setup window + guest network
        || p.starts_with("/m3u/") // playlist password
        || p == "/tmdb/callback" // own check: the request token M3Usort asked for
}

/// Guest pages: free on the home network; from outside an admin login or a
/// user login (password + code). Admin pages are guarded separately.
pub async fn guest_gate(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if !st.is_setup_done() || open_path(&path) {
        return next.run(req).await;
    }
    if !is_outside(req.headers()) {
        return next.run(req).await;
    }
    // Reverse-proxy mode: only what came through the proxy's login gets in
    // (also the admin: no admin cookie works without it).
    if crate::users::proxy_mode().is_some() {
        let Some(name) = crate::users::proxy_user(req.headers()) else {
            return crate::users::proxy_required_page();
        };
        let ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        crate::users::note_proxy_login(&name, ip);
        let viewer = crate::users::Viewer { name, proxy: true };
        return crate::users::VIEWER.scope(viewer, next.run(req)).await;
    }
    if st.is_admin(req.headers()).await {
        return next.run(req).await;
    }
    if let Some(name) = crate::users::session_user(&st, req.headers()).await {
        let viewer = crate::users::Viewer { name, proxy: false };
        return crate::users::VIEWER.scope(viewer, next.run(req)).await;
    }
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    tracing::debug!("{ip} is outside; login required for {path}");
    Redirect::to("/login").into_response()
}

/// "192.168.1.3/32" or "none".
pub fn describe_proxies() -> String {
    let a = get();
    if a.proxies.is_empty() {
        "none".to_string()
    } else {
        a.proxies
            .iter()
            .map(Net::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Shown on the admin page.
pub fn describe(ip: IpAddr) -> (String, String, bool) {
    let a = get();
    let proxies = if a.proxies.is_empty() {
        "none".to_string()
    } else {
        a.proxies
            .iter()
            .map(Net::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    (a.guests_text.clone(), proxies, a.is_guest_network(ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn nets() {
        let n = Net::parse("192.168.0.0/16").unwrap();
        assert!(n.contains(ip("192.168.1.10")));
        assert!(!n.contains(ip("192.169.0.1")));
        assert!(
            n.contains(ip("::ffff:192.168.1.10")),
            "v4-mapped v6 from a dual-stack socket"
        );
        assert!(Net::parse("10.1.2.3").unwrap().contains(ip("10.1.2.3")));
        assert!(!Net::parse("10.1.2.3").unwrap().contains(ip("10.1.2.4")));
        assert!(Net::parse("0.0.0.0/0").unwrap().contains(ip("8.8.8.8")));
        assert!(Net::parse("fc00::/7").unwrap().contains(ip("fd12::1")));
        assert!(Net::parse("192.168.0.0/33").is_none());
        assert!(Net::parse("lan").is_none());
    }

    #[test]
    fn defaults_and_none() {
        let d = Access::from_values(None, None);
        for ok in [
            "127.0.0.1",
            "192.168.0.58",
            "10.0.0.5",
            "172.20.1.1",
            "100.101.102.103",
            "::1",
            "fd00::5",
        ] {
            assert!(d.is_guest_network(ip(ok)), "{ok}");
        }
        for no in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "2a02::1"] {
            assert!(!d.is_guest_network(ip(no)), "{no}");
        }
        assert!(!Access::from_values(Some("none"), None).is_guest_network(ip("192.168.0.5")));
        assert!(Access::from_values(Some("0.0.0.0/0,::/0"), None).is_guest_network(ip("8.8.8.8")));
        // Only garbage: default, never "everyone".
        assert!(!Access::from_values(Some("lan, wifi"), None).is_guest_network(ip("8.8.8.8")));
        // Garbage next to a valid entry narrows to the valid one.
        let a = Access::from_values(Some("192.168.0.0/24, oops"), None);
        assert!(a.is_guest_network(ip("192.168.0.9")));
        assert!(!a.is_guest_network(ip("10.0.0.1")));
    }

    #[test]
    fn outside_through_proxies() {
        let mut xff = HeaderMap::new();
        xff.append("x-forwarded-for", HeaderValue::from_static("8.8.8.8"));
        let mut lan_xff = HeaderMap::new();
        lan_xff.append("x-forwarded-for", HeaderValue::from_static("192.168.0.5"));
        let none = HeaderMap::new();
        // Untrusted proxy: anything through it is outside.
        let a = Access::from_values(None, None);
        assert!(!outside_with(&a, ip("192.168.0.2"), &none));
        assert!(outside_with(&a, ip("192.168.0.2"), &xff));
        assert!(outside_with(&a, ip("192.168.0.2"), &lan_xff));
        // Trusted proxy: the real client decides.
        let t = Access::from_values(None, Some("192.168.0.2"));
        assert!(outside_with(&t, ip("192.168.0.2"), &xff));
        assert!(!outside_with(&t, ip("192.168.0.2"), &lan_xff));
        // Header from a LAN device that isn't the proxy: outside (can't be trusted).
        assert!(outside_with(&t, ip("192.168.0.77"), &lan_xff));
        assert!(outside_with(&t, ip("8.8.4.4"), &none));
    }

    fn outside_with(a: &Access, peer: IpAddr, h: &HeaderMap) -> bool {
        outside_in(a, peer, a.client_ip(peer, h), h)
    }

    #[test]
    fn forwarded_for_only_from_trusted_proxies() {
        let a = Access::from_values(None, Some("192.168.0.2"));
        let mut h = HeaderMap::new();
        h.append(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 8.8.8.8"),
        );
        // From the proxy: the right-most non-proxy hop.
        assert_eq!(a.client_ip(ip("192.168.0.2"), &h), ip("8.8.8.8"));
        // From anyone else: the header is ignored.
        assert_eq!(a.client_ip(ip("192.168.0.77"), &h), ip("192.168.0.77"));
        // Proxy chain: skip trusted hops.
        let b = Access::from_values(None, Some("192.168.0.2,10.0.0.9"));
        let mut h2 = HeaderMap::new();
        h2.append(
            "x-forwarded-for",
            HeaderValue::from_static("8.8.4.4, 10.0.0.9"),
        );
        assert_eq!(b.client_ip(ip("192.168.0.2"), &h2), ip("8.8.4.4"));
        // Garbage: keep the peer.
        let mut h3 = HeaderMap::new();
        h3.append("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        assert_eq!(a.client_ip(ip("192.168.0.2"), &h3), ip("192.168.0.2"));
        // No header from the proxy: the proxy itself.
        assert_eq!(
            a.client_ip(ip("192.168.0.2"), &HeaderMap::new()),
            ip("192.168.0.2")
        );
    }
}
