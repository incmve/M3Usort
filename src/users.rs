//! User accounts and logging in from outside with a code (TOTP).
//!
//! On the home network nobody needs an account: guest pages are open and the
//! admin pages need the admin password, as before. From outside (see
//! `access::is_outside`) every page needs a login: name + password, then a
//! 6-digit code from an authenticator app. The admin logs in from outside as
//! "admin" with the admin password, and only once the admin code was set up
//! on the home network (so a leaked admin password alone can't claim it).
//!
//! Storage: `users` table; each code secret (base32) is an encrypted secret
//! (`totp:admin`, `totp:user:<id>`), so `rotate-key` re-encrypts it with the
//! rest. Recovery codes are kept as SHA-256 hashes (they are random).
//! Sessions are signed cookies (see `auth::SessionSigner`): a user session
//! carries the user's generation, bumped on every reset, block or delete.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use askama::Template;
use axum::Form;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use totp_rs::{Builder, Secret, Totp};

use crate::access;
use crate::auth::{self, SESSION_TTL};
use crate::settings as s;
use crate::web::{AppState, Page};

/// Who is looking, from outside: a local user, or a user the reverse proxy
/// logged in (its username header).
#[derive(Clone, Default)]
pub struct Viewer {
    pub name: String,
    pub proxy: bool,
}

tokio::task_local! {
    /// The visitor logged in from outside, for the page header.
    pub static VIEWER: Viewer;
}

/// The visitor logged in from outside for this request (empty name: none).
pub fn viewer() -> Viewer {
    VIEWER.try_with(Clone::clone).unwrap_or_default()
}

// ---------------------------------------------------------------- login mode

/// Setting: "local" (M3Usort accounts with codes) or "proxy" (a reverse proxy
/// such as zoraxy logs people in; they are guests here).
const MODE_KEY: &str = "outside_login";
/// Setting: the header the proxy puts the username in.
const PROXY_HEADER_KEY: &str = "proxy_user_header";
pub const DEFAULT_PROXY_HEADER: &str = "Remote-User";

/// Some(header name) in reverse-proxy mode; read on every request, so cached.
static PROXY_MODE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub fn proxy_mode() -> Option<String> {
    PROXY_MODE.read().ok().and_then(|g| g.clone())
}

async fn load_mode(db: &SqlitePool) {
    let mode = s::get(db, MODE_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let header = s::get(db, PROXY_HEADER_KEY)
        .await
        .ok()
        .flatten()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PROXY_HEADER.to_string());
    if let Ok(mut g) = PROXY_MODE.write() {
        *g = (mode == "proxy").then_some(header);
    }
}

/// Log a reverse-proxy login once per user and address per 12 hours (the proxy
/// sends the name on every request; there is no login moment here).
pub fn note_proxy_login(name: &str, ip: Option<IpAddr>) {
    use std::collections::HashMap;
    use std::sync::Mutex;
    type Seen = HashMap<(String, Option<IpAddr>), i64>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    let t = now();
    let Ok(mut g) = SEEN.lock() else { return };
    let seen = g.get_or_insert_with(HashMap::new);
    seen.retain(|_, at| t - *at < 12 * 3600);
    if seen.insert((name.to_string(), ip), t).is_none() {
        let ip = ip.map_or_else(|| "?".into(), |i| i.to_string());
        tracing::info!("Login: '{name}' via reverse proxy ({ip})");
    }
}

/// The username a trusted proxy sent (reverse-proxy mode only).
pub fn proxy_user(headers: &HeaderMap) -> Option<String> {
    let name = proxy_mode()?;
    if !access::via_trusted_proxy(headers) {
        return None;
    }
    let v = headers.get(name.as_str())?.to_str().ok()?.trim();
    (!v.is_empty() && v.len() <= 128).then(|| v.to_string())
}

#[derive(Template)]
#[template(path = "login_proxy_required.html")]
struct ProxyRequiredTpl {
    page: Page,
}

/// From outside in reverse-proxy mode without the proxy's login.
pub fn proxy_required_page() -> Response {
    let mut r = render(ProxyRequiredTpl {
        page: Page::login("Log in"),
    });
    *r.status_mut() = axum::http::StatusCode::FORBIDDEN;
    r
}

#[derive(Template)]
#[template(path = "login_proxy_admin.html")]
pub struct ProxyAdminLoginTpl {
    pub page: Page,
    pub user: String,
    pub error: String,
}

/// Admin login from outside in reverse-proxy mode: the proxy already did the
/// strong part (passkey etc.), so the admin password is enough here.
pub async fn proxy_admin_login(
    st: &AppState,
    ip: IpAddr,
    headers: &HeaderMap,
    password: Option<String>,
) -> Response {
    let Some(user) = proxy_user(headers) else {
        return proxy_required_page();
    };
    let page = |error: String| {
        render(ProxyAdminLoginTpl {
            page: Page::login("Admin login"),
            user: user.clone(),
            error,
        })
    };
    let Some(password) = password else {
        return page(String::new());
    };
    if let Err(min) = st.limiter.check(ip).await {
        return page(format!(
            "Too many wrong attempts. Try again in {min} minutes."
        ));
    }
    let hash = s::get(&st.db, s::ADMIN_PASSWORD_HASH)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if !verify_off_thread(password, hash).await {
        st.limiter.fail(ip).await;
        tracing::warn!("Login failed: wrong admin password ({user} via reverse proxy, {ip})");
        return page("Wrong password.".into());
    }
    st.limiter.reset(ip).await;
    tracing::info!("Login: admin from outside ({user} via reverse proxy, {ip})");
    let _ = s::set(&st.db, ADMIN_LAST_LOGIN, &now().to_string()).await;
    let generation = s::session_generation(&st.db).await.unwrap_or(0);
    let mut resp = Redirect::to("/admin").into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        cookie(
            crate::auth::ADMIN_COOKIE,
            &st.signer.issue(generation, true),
            SESSION_TTL,
            headers,
        ),
    );
    resp
}

pub const USER_COOKIE: &str = "m3usort_user";
const PENDING_COOKIE: &str = "m3usort_pending";
/// Between the password and the code.
const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
/// A temporary password works this long.
const TEMP_DAYS: i64 = 7;
const MIN_PASSWORD: usize = 10;
const RECOVERY_CODES: usize = 10;
const ISSUER: &str = "M3Usort";

const ADMIN_STEP: &str = "admin_totp_step";
const ADMIN_RECOVERY: &str = "admin_recovery";
const ADMIN_LAST_LOGIN: &str = "admin_last_login";

fn now() -> i64 {
    crate::catalog::now_secs()
}

pub async fn ensure_table(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE COLLATE NOCASE,
            pw_hash TEXT NOT NULL,
            must_change INTEGER NOT NULL DEFAULT 1,
            temp_until INTEGER NOT NULL DEFAULT 0,
            blocked INTEGER NOT NULL DEFAULT 0,
            session_gen INTEGER NOT NULL DEFAULT 0,
            totp_step INTEGER NOT NULL DEFAULT 0,
            recovery TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            last_login INTEGER NOT NULL DEFAULT 0)",
    )
    .execute(db)
    .await?;
    // Wrong codes per account (any address): 5 lock the code step for 30 min.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS login_code_fails (
            who TEXT PRIMARY KEY, fails INTEGER NOT NULL, locked_until INTEGER NOT NULL DEFAULT 0)",
    )
    .execute(db)
    .await?;
    load_mode(db).await;
    Ok(())
}

const CODE_FAILS_MAX: i64 = 5;
const CODE_LOCK_SECS: i64 = 30 * 60;

/// Minutes the code step of this account stays locked, if it is.
async fn code_locked(db: &SqlitePool, who: Who) -> Option<i64> {
    let until: i64 = sqlx::query_scalar("SELECT locked_until FROM login_code_fails WHERE who = ?")
        .bind(who.secret_name())
        .fetch_optional(db)
        .await
        .ok()
        .flatten()?;
    let left = until - now();
    (left > 0).then(|| (left + 59) / 60)
}

/// A wrong code for this account; true when that locked it.
async fn code_failed(db: &SqlitePool, who: Who) -> bool {
    let fails: i64 = sqlx::query_scalar(
        "INSERT INTO login_code_fails (who, fails) VALUES (?, 1)
         ON CONFLICT(who) DO UPDATE SET fails = fails + 1 RETURNING fails",
    )
    .bind(who.secret_name())
    .fetch_one(db)
    .await
    .unwrap_or(0);
    if fails >= CODE_FAILS_MAX {
        let _ =
            sqlx::query("UPDATE login_code_fails SET fails = 0, locked_until = ? WHERE who = ?")
                .bind(now() + CODE_LOCK_SECS)
                .bind(who.secret_name())
                .execute(db)
                .await;
        return true;
    }
    false
}

async fn code_ok(db: &SqlitePool, who: Who) {
    let _ = sqlx::query("DELETE FROM login_code_fails WHERE who = ?")
        .bind(who.secret_name())
        .execute(db)
        .await;
}

// ---------------------------------------------------------------- who

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    Admin,
    User(i64),
}

impl Who {
    fn secret_name(self) -> String {
        match self {
            Who::Admin => "totp:admin".into(),
            Who::User(id) => format!("totp:user:{id}"),
        }
    }
    /// Secret shown during setup, until the first code confirms it.
    fn pending_name(self) -> String {
        format!("{}:pending", self.secret_name())
    }
}

#[derive(sqlx::FromRow)]
struct UserRow {
    id: i64,
    name: String,
    pw_hash: String,
    must_change: bool,
    temp_until: i64,
    blocked: bool,
    session_gen: i64,
    totp_step: i64,
    recovery: String,
    last_login: i64,
}

async fn user_by_id(db: &SqlitePool, id: i64) -> Option<UserRow> {
    sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
}

async fn user_by_name(db: &SqlitePool, name: &str) -> Option<UserRow> {
    sqlx::query_as("SELECT * FROM users WHERE name = ?")
        .bind(name.trim())
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
}

async fn has_code(st: &AppState, who: Who) -> bool {
    matches!(
        s::get_secret(&st.db, &st.key, &who.secret_name()).await,
        Ok(Some(_))
    )
}

async fn last_step(st: &AppState, who: Who) -> i64 {
    match who {
        Who::Admin => s::get(&st.db, ADMIN_STEP)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        Who::User(id) => user_by_id(&st.db, id).await.map_or(0, |u| u.totp_step),
    }
}

async fn set_last_step(st: &AppState, who: Who, step: i64) {
    let _ = match who {
        Who::Admin => s::set(&st.db, ADMIN_STEP, &step.to_string()).await,
        Who::User(id) => sqlx::query("UPDATE users SET totp_step = ? WHERE id = ?")
            .bind(step)
            .bind(id)
            .execute(&st.db)
            .await
            .map(|_| ())
            .map_err(Into::into),
    };
}

async fn recovery_hashes(st: &AppState, who: Who) -> Vec<String> {
    let raw = match who {
        Who::Admin => s::get(&st.db, ADMIN_RECOVERY)
            .await
            .ok()
            .flatten()
            .unwrap_or_default(),
        Who::User(id) => user_by_id(&st.db, id)
            .await
            .map(|u| u.recovery)
            .unwrap_or_default(),
    };
    raw.split_whitespace().map(str::to_string).collect()
}

async fn set_recovery_hashes(st: &AppState, who: Who, hashes: &[String]) {
    let v = hashes.join(" ");
    let _ = match who {
        Who::Admin => s::set(&st.db, ADMIN_RECOVERY, &v).await,
        Who::User(id) => sqlx::query("UPDATE users SET recovery = ? WHERE id = ?")
            .bind(&v)
            .bind(id)
            .execute(&st.db)
            .await
            .map(|_| ())
            .map_err(Into::into),
    };
}

/// Remove a code and its recovery codes (reset, or before a new setup).
async fn clear_code(st: &AppState, who: Who) {
    code_ok(&st.db, who).await;
    let _ = s::delete_secret(&st.db, &who.secret_name()).await;
    let _ = s::delete_secret(&st.db, &who.pending_name()).await;
    set_last_step(st, who, 0).await;
    set_recovery_hashes(st, who, &[]).await;
}

// ---------------------------------------------------------------- codes

fn totp_for(secret_b32: &str, account: &str) -> Option<Totp> {
    let secret = Secret::try_from_base32(secret_b32).ok()?;
    Builder::new()
        .with_secret(secret)
        .with_account_name(account)
        .with_issuer(Some(ISSUER))
        .build()
        .ok()
}

fn new_secret() -> String {
    Secret::from(crate::crypto::random_bytes::<20>()).to_base32()
}

/// The time step of a correct code that wasn't used before (RFC 6238 §5.2).
fn check_code(totp: &Totp, code: &str, last: i64) -> Option<i64> {
    let code: String = code.chars().filter(char::is_ascii_digit).collect();
    let step = totp.check_current(&code)? as i64;
    (step > last).then_some(step)
}

fn qr_svg(url: &str) -> String {
    qrcode::QrCode::new(url.as_bytes())
        .map(|q| {
            q.render::<qrcode::render::svg::Color>()
                .min_dimensions(180, 180)
                .quiet_zone(false)
                .build()
        })
        .unwrap_or_default()
}

/// "JBSW Y3DP EHPK 3PXP" for typing by hand.
fn grouped(b32: &str) -> String {
    b32.as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_recovery(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn hash_recovery(code: &str) -> String {
    hex::encode(Sha256::digest(normalize_recovery(code).as_bytes()))
}

/// Ten fresh codes ("7KQ2-M9XD"); only their hashes are stored.
async fn new_recovery_codes(st: &AppState, who: Who) -> Vec<String> {
    let codes: Vec<String> = (0..RECOVERY_CODES)
        .map(|_| {
            let c = auth::random_code(8);
            format!("{}-{}", &c[..4], &c[4..])
        })
        .collect();
    let hashes: Vec<String> = codes.iter().map(|c| hash_recovery(c)).collect();
    set_recovery_hashes(st, who, &hashes).await;
    codes
}

/// Use up a recovery code.
async fn use_recovery(st: &AppState, who: Who, code: &str) -> bool {
    if normalize_recovery(code).len() != 8 {
        return false;
    }
    let h = hash_recovery(code);
    let mut all = recovery_hashes(st, who).await;
    let Some(i) = all.iter().position(|x| *x == h) else {
        return false;
    };
    all.remove(i);
    set_recovery_hashes(st, who, &all).await;
    true
}

/// Readable temporary password: three words and a number ("tulp-raket-71").
pub fn temp_password() -> String {
    let b = crate::crypto::random_bytes::<5>();
    let w = |i: usize| WORDS[b[i] as usize];
    let n = u16::from_le_bytes([b[3], b[4]]) % 90 + 10;
    format!("{}-{}-{}-{n}", w(0), w(1), w(2))
}

/// 256 short words: one random byte each, no modulo bias.
const WORDS: [&str; 256] = [
    "acorn", "amber", "anchor", "apple", "april", "arrow", "aspen", "atlas", "badge", "bagel",
    "baker", "bamboo", "banjo", "barn", "basil", "beach", "beacon", "bear", "berry", "birch",
    "bison", "blade", "blaze", "bloom", "blue", "boat", "bolt", "bonus", "boot", "brave", "bread",
    "brick", "bridge", "brook", "brush", "bubble", "bucket", "bugle", "cabin", "cactus", "camel",
    "candle", "canoe", "canyon", "cargo", "carrot", "castle", "cedar", "chalk", "cherry", "chess",
    "chili", "cider", "cinema", "circle", "citrus", "clay", "cliff", "cloud", "clover", "coast",
    "cobalt", "cocoa", "comet", "coral", "cotton", "cougar", "crane", "crater", "crown", "cube",
    "daisy", "delta", "denim", "desert", "diesel", "dingo", "disco", "dolphin", "dove", "dragon",
    "drum", "dune", "eagle", "echo", "elbow", "elm", "ember", "emerald", "engine", "falcon",
    "fern", "fiddle", "field", "fig", "flame", "flint", "flute", "forest", "fossil", "fox",
    "frost", "galaxy", "garden", "garlic", "gecko", "geyser", "ginger", "glacier", "globe", "gold",
    "goose", "grape", "gravel", "guitar", "hammer", "harbor", "hazel", "heron", "hill", "honey",
    "horizon", "husky", "iceberg", "igloo", "indigo", "iris", "island", "ivory", "jade", "jaguar",
    "jasmine", "jelly", "jet", "jungle", "kayak", "kettle", "kiwi", "koala", "lagoon", "lake",
    "lantern", "lava", "lemon", "lily", "lime", "linen", "lion", "lobster", "lotus", "lunar",
    "lynx", "magnet", "mango", "maple", "marble", "meadow", "melon", "meteor", "mint", "mirror",
    "moose", "mosaic", "moss", "motor", "mural", "nectar", "nest", "nickel", "noble", "oak",
    "oasis", "ocean", "olive", "onyx", "orbit", "orchid", "otter", "owl", "oyster", "paddle",
    "palm", "panda", "paper", "parrot", "pasta", "peach", "pearl", "pebble", "pepper", "piano",
    "pine", "pixel", "planet", "plum", "polar", "pony", "poppy", "prism", "pumpkin", "quartz",
    "quill", "rabbit", "radar", "rain", "raven", "reef", "ridge", "river", "robin", "rocket",
    "rose", "ruby", "saddle", "saffron", "sail", "salmon", "sand", "satin", "scarf", "shell",
    "silver", "sky", "slate", "snow", "solar", "spark", "spruce", "squid", "star", "stone",
    "storm", "sugar", "summit", "swan", "tango", "tiger", "timber", "toast", "topaz", "tulip",
    "tundra", "turtle", "velvet", "violet", "walnut", "wave", "willow", "wolf", "zebra", "zinc",
    "zephyr", "yeti", "yarrow", "yacht", "wren",
];

// ---------------------------------------------------------------- sessions

fn cookie(name: &str, value: &str, ttl: Duration, headers: &HeaderMap) -> header::HeaderValue {
    auth::cookie_header(name, value, ttl, access::is_https(headers))
        .parse()
        .expect("valid header")
}

fn clear(name: &str) -> header::HeaderValue {
    auth::clear_cookie_header(name)
        .parse()
        .expect("valid header")
}

/// The user of a valid user session (from outside), or None.
pub async fn session_user(st: &AppState, headers: &HeaderMap) -> Option<String> {
    if proxy_mode().is_some() {
        return None;
    }
    let c = auth::read_cookie(headers, USER_COOKIE)?;
    let f = st.signer.verify_token(c, "u")?;
    let (id, sgen) = (
        f.first()?.parse::<i64>().ok()?,
        f.get(1)?.parse::<i64>().ok()?,
    );
    let u = user_by_id(&st.db, id).await?;
    (u.session_gen == sgen && !u.blocked && !u.must_change).then_some(u.name)
}

/// Password step done, code step still to go.
struct Pending {
    who: Who,
    name: String,
}

async fn pending(st: &AppState, headers: &HeaderMap) -> Option<Pending> {
    if proxy_mode().is_some() {
        return None; // the proxy logs people in; no local login steps
    }
    let c = auth::read_cookie(headers, PENDING_COOKIE)?;
    let f = st.signer.verify_token(c, "p")?;
    match f.first()?.as_str() {
        "a" => Some(Pending {
            who: Who::Admin,
            name: "admin".into(),
        }),
        "u" => {
            let id: i64 = f.get(1)?.parse().ok()?;
            let sgen: i64 = f.get(2)?.parse().ok()?;
            let u = user_by_id(&st.db, id).await?;
            (u.session_gen == sgen && !u.blocked).then_some(Pending {
                who: Who::User(id),
                name: u.name,
            })
        }
        _ => None,
    }
}

async fn next_step(st: &AppState, p: &Pending) -> &'static str {
    match p.who {
        Who::Admin => "/login/code",
        Who::User(id) => {
            let must = user_by_id(&st.db, id).await.is_some_and(|u| u.must_change);
            if must {
                "/login/password"
            } else if has_code(st, p.who).await {
                "/login/code"
            } else {
                "/login/setup"
            }
        }
    }
}

/// Some(the right step) when `here` isn't the step this login is at: the
/// steps can't be skipped or redone (e.g. choosing a password is only for a
/// temporary one, so a stolen password can't be used to change it).
async fn wrong_step(st: &AppState, p: &Pending, here: &str) -> Option<&'static str> {
    let step = next_step(st, p).await;
    (step != here).then_some(step)
}

/// Logged in: session cookie, pending cookie gone, last login noted.
async fn finish(st: &AppState, who: Who, headers: &HeaderMap, mut resp: Response) -> Response {
    let value = match who {
        Who::Admin => {
            let _ = s::set(&st.db, ADMIN_LAST_LOGIN, &now().to_string()).await;
            let generation = s::session_generation(&st.db).await.unwrap_or(0);
            (crate::auth::ADMIN_COOKIE, st.signer.issue(generation, true))
        }
        Who::User(id) => {
            let _ = sqlx::query("UPDATE users SET last_login = ? WHERE id = ?")
                .bind(now())
                .bind(id)
                .execute(&st.db)
                .await;
            let sgen = user_by_id(&st.db, id).await.map_or(0, |u| u.session_gen);
            (
                USER_COOKIE,
                st.signer
                    .issue_token("u", &[id.to_string(), sgen.to_string()], SESSION_TTL),
            )
        }
    };
    let h = resp.headers_mut();
    h.append(
        header::SET_COOKIE,
        cookie(value.0, &value.1, SESSION_TTL, headers),
    );
    h.append(header::SET_COOKIE, clear(PENDING_COOKIE));
    resp
}

// ---------------------------------------------------------------- login pages

fn render(t: impl Template) -> Response {
    match t.render() {
        Ok(html) => axum::response::Html(html).into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("template error: {e}"),
        )
            .into_response(),
    }
}

#[derive(Template)]
#[template(path = "login_outside.html")]
pub struct OutsideLoginTpl {
    pub page: Page,
    pub error: String,
    pub name: String,
}

pub fn outside_login_page(error: String, name: String) -> Response {
    render(OutsideLoginTpl {
        page: Page::login("Log in"),
        error,
        name,
    })
}

const WRONG: &str = "Wrong name or password.";

/// Step 1 from outside: name + password.
pub async fn login_outside(
    st: &AppState,
    ip: IpAddr,
    headers: &HeaderMap,
    name: &str,
    password: String,
) -> Response {
    let name = name.trim().to_string();
    if let Err(min) = st.limiter.check(ip).await {
        return outside_login_page(
            format!("Too many wrong attempts. Try again in {min} minutes."),
            name,
        );
    }
    let who = if name.eq_ignore_ascii_case("admin") {
        let hash = s::get(&st.db, s::ADMIN_PASSWORD_HASH)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if !verify_off_thread(password, hash).await {
            return failed(st, ip, &name).await;
        }
        if !has_code(st, Who::Admin).await {
            return outside_login_page(
                "The admin code isn't set up yet. Set it up on your home network first: Admin → Users."
                    .into(),
                name,
            );
        }
        Who::Admin
    } else {
        let user = user_by_name(&st.db, &name).await;
        // Unknown names cost the same time as wrong passwords.
        let hash = user.as_ref().map_or_else(dummy_hash, |u| u.pw_hash.clone());
        if !verify_off_thread(password, hash).await || user.is_none() {
            return failed(st, ip, &name).await;
        }
        let u = user.expect("checked");
        if u.blocked {
            return outside_login_page("This account is blocked.".into(), name);
        }
        if u.must_change && u.temp_until < now() {
            return outside_login_page(
                "Your temporary password has expired. Ask the admin for a new one.".into(),
                name,
            );
        }
        Who::User(u.id)
    };
    // No limiter reset here: only a correct code counts as a good login, or
    // someone with the password could guess codes 4 at a time indefinitely.
    let fields = match who {
        Who::Admin => vec!["a".to_string()],
        Who::User(id) => {
            let sgen = user_by_id(&st.db, id).await.map_or(0, |u| u.session_gen);
            vec!["u".into(), id.to_string(), sgen.to_string()]
        }
    };
    let token = st.signer.issue_token("p", &fields, PENDING_TTL);
    let p = Pending {
        who,
        name: name.clone(),
    };
    let mut resp = Redirect::to(next_step(st, &p).await).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        cookie(PENDING_COOKIE, &token, PENDING_TTL, headers),
    );
    resp
}

async fn failed(st: &AppState, ip: IpAddr, name: &str) -> Response {
    st.limiter.fail(ip).await;
    tracing::warn!("Login failed: '{name}' from outside, wrong name or password ({ip})");
    if st.limiter.check(ip).await.is_err() {
        crate::notify::problem(
            st,
            &format!("login-lock-{ip}"),
            &format!("Logins from {ip} are locked for 30 minutes after 5 wrong attempts (last name tried: {name})."),
        )
        .await;
    }
    outside_login_page(WRONG.into(), name.to_string())
}

fn dummy_hash() -> String {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| auth::hash_password("no such user"))
        .clone()
}

async fn verify_off_thread(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || !hash.is_empty() && auth::verify_password(&password, &hash))
        .await
        .unwrap_or(false)
}

async fn hash_off_thread(password: String) -> String {
    tokio::task::spawn_blocking(move || auth::hash_password(&password))
        .await
        .unwrap_or_default()
}

// --- step: choose a password (users with a temporary one)

#[derive(Template)]
#[template(path = "login_password.html")]
struct NewPasswordTpl {
    page: Page,
    name: String,
    error: String,
}

pub async fn password_page(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(p) = pending(&st, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if let Some(to) = wrong_step(&st, &p, "/login/password").await {
        return Redirect::to(to).into_response();
    }
    render(NewPasswordTpl {
        page: Page::login("Choose a password"),
        name: p.name,
        error: String::new(),
    })
}

#[derive(Deserialize)]
pub struct NewPasswordForm {
    new: String,
    new2: String,
}

pub async fn password_save(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<NewPasswordForm>,
) -> Response {
    let Some(p) = pending(&st, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if let Some(to) = wrong_step(&st, &p, "/login/password").await {
        return Redirect::to(to).into_response();
    }
    let Who::User(id) = p.who else {
        return Redirect::to("/login").into_response();
    };
    let error = if f.new != f.new2 {
        "The passwords don't match.".to_string()
    } else if f.new.chars().count() < MIN_PASSWORD {
        format!("At least {MIN_PASSWORD} characters.")
    } else {
        String::new()
    };
    if !error.is_empty() {
        return render(NewPasswordTpl {
            page: Page::login("Choose a password"),
            name: p.name,
            error,
        });
    }
    let hash = hash_off_thread(f.new).await;
    let _ =
        sqlx::query("UPDATE users SET pw_hash = ?, must_change = 0, temp_until = 0 WHERE id = ?")
            .bind(hash)
            .bind(id)
            .execute(&st.db)
            .await;
    tracing::info!("user '{}' chose a password", p.name);
    Redirect::to(next_step(&st, &p).await).into_response()
}

// --- step: set up the code

#[derive(Template)]
#[template(path = "login_setup.html")]
struct SetupTpl {
    page: Page,
    action: String,
    qr: String,
    key: String,
    error: String,
}

#[derive(Template)]
#[template(path = "login_recovery.html")]
struct RecoveryTpl {
    page: Page,
    codes: Vec<String>,
    next: String,
}

/// The setup secret for `who`: the one shown before, or a new one.
async fn setup_secret(st: &AppState, who: Who) -> String {
    if let Ok(Some(v)) = s::get_secret(&st.db, &st.key, &who.pending_name()).await {
        return v;
    }
    let v = new_secret();
    let _ = s::set_secret(&st.db, &st.key, &who.pending_name(), &v).await;
    v
}

async fn setup_render(
    st: &AppState,
    who: Who,
    name: &str,
    action: &str,
    error: String,
) -> Response {
    let secret = setup_secret(st, who).await;
    let url = totp_for(&secret, name)
        .and_then(|t| t.to_url().ok())
        .unwrap_or_default();
    render(SetupTpl {
        page: if who == Who::Admin {
            Page::admin("Set up your code")
        } else {
            Page::login("Set up your code")
        },
        action: action.into(),
        qr: qr_svg(&url),
        key: grouped(&secret),
        error,
    })
}

/// Confirm the setup with a first code; returns the recovery codes.
async fn setup_confirm(
    st: &AppState,
    who: Who,
    name: &str,
    code: &str,
) -> Result<Vec<String>, String> {
    let secret = setup_secret(st, who).await;
    let totp = totp_for(&secret, name).ok_or("Setting up failed; reload the page.")?;
    let step = check_code(&totp, code, 0)
        .ok_or("That code is not right. Check the time on your phone and try the newest code.")?;
    s::set_secret(&st.db, &st.key, &who.secret_name(), &secret)
        .await
        .map_err(|e| e.to_string())?;
    let _ = s::delete_secret(&st.db, &who.pending_name()).await;
    set_last_step(st, who, step).await;
    tracing::info!("code set up for '{name}'");
    Ok(new_recovery_codes(st, who).await)
}

pub async fn setup_page(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(p) = pending(&st, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if let Some(to) = wrong_step(&st, &p, "/login/setup").await {
        return Redirect::to(to).into_response();
    }
    setup_render(&st, p.who, &p.name, "/login/setup", String::new()).await
}

#[derive(Deserialize)]
pub struct CodeForm {
    #[serde(default)]
    code: String,
    #[serde(default)]
    recovery: String,
}

pub async fn setup_save(
    State(st): State<AppState>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Form(f): Form<CodeForm>,
) -> Response {
    let Some(p) = pending(&st, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if let Some(to) = wrong_step(&st, &p, "/login/setup").await {
        return Redirect::to(to).into_response();
    }
    match setup_confirm(&st, p.who, &p.name, &f.code).await {
        Err(e) => setup_render(&st, p.who, &p.name, "/login/setup", e).await,
        Ok(codes) => {
            tracing::info!(
                "Login: '{}' from outside, first time with the new code ({})",
                p.name,
                addr.ip()
            );
            let page = render(RecoveryTpl {
                page: Page::login("Your recovery codes"),
                codes,
                next: "/".into(),
            });
            finish(&st, p.who, &headers, page).await
        }
    }
}

// --- step: the code

#[derive(Template)]
#[template(path = "login_code.html")]
struct CodeTpl {
    page: Page,
    name: String,
    error: String,
    recovery: bool,
}

#[derive(Deserialize)]
pub struct CodeQuery {
    #[serde(default)]
    recovery: Option<String>,
}

pub async fn code_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CodeQuery>,
) -> Response {
    let Some(p) = pending(&st, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if let Some(to) = wrong_step(&st, &p, "/login/code").await {
        return Redirect::to(to).into_response();
    }
    render(CodeTpl {
        page: Page::login("Log in"),
        name: p.name,
        error: String::new(),
        recovery: q.recovery.is_some(),
    })
}

pub async fn code_check(
    State(st): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Form(f): Form<CodeForm>,
) -> Response {
    let Some(p) = pending(&st, &headers).await else {
        return Redirect::to("/login").into_response();
    };
    if let Some(to) = wrong_step(&st, &p, "/login/code").await {
        return Redirect::to(to).into_response();
    }
    let ip = addr.ip();
    let recovery = !f.recovery.trim().is_empty();
    let again = |error: String| {
        render(CodeTpl {
            page: Page::login("Log in"),
            name: p.name.clone(),
            error,
            recovery,
        })
    };
    if let Err(min) = st.limiter.check(ip).await {
        return again(format!(
            "Too many wrong attempts. Try again in {min} minutes."
        ));
    }
    if let Some(min) = code_locked(&st.db, p.who).await {
        return again(format!(
            "Too many wrong codes for this account. Try again in {min} minutes."
        ));
    }
    let ok = if recovery {
        let ok = use_recovery(&st, p.who, &f.recovery).await;
        if ok {
            let left = recovery_hashes(&st, p.who).await.len();
            tracing::warn!(
                "Login: '{}' from outside with a recovery code ({ip}); {left} left",
                p.name
            );
        }
        ok
    } else {
        let secret = s::get_secret(&st.db, &st.key, &p.who.secret_name())
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let last = last_step(&st, p.who).await;
        match totp_for(&secret, &p.name).and_then(|t| check_code(&t, &f.code, last)) {
            Some(step) => {
                set_last_step(&st, p.who, step).await;
                true
            }
            None => false,
        }
    };
    if !ok {
        st.limiter.fail(ip).await;
        tracing::warn!("Login failed: wrong code for '{}' ({ip})", p.name);
        if code_failed(&st.db, p.who).await {
            tracing::warn!(
                "Login failed: code step of '{}' locked for 30 minutes",
                p.name
            );
            crate::notify::problem(
                &st,
                &format!("code-lock-{}", p.name),
                &format!(
                    "5 wrong codes for '{}' (last from {ip}): code step locked for 30 minutes. Someone may have this password.",
                    p.name
                ),
            )
            .await;
        }
        return again(if recovery {
            "That recovery code is not right (or was used before).".into()
        } else {
            "That code is not right. Try the newest code in the app.".into()
        });
    }
    st.limiter.reset(ip).await;
    code_ok(&st.db, p.who).await;
    tracing::info!("Login: '{}' from outside ({ip})", p.name);
    finish(&st, p.who, &headers, Redirect::to("/").into_response()).await
}

/// Log out (users and admin): both cookies go.
pub async fn logout(headers: HeaderMap) -> Response {
    let to = if access::is_outside(&headers) {
        "/login"
    } else {
        "/"
    };
    let mut resp = Redirect::to(to).into_response();
    let h = resp.headers_mut();
    h.append(header::SET_COOKIE, clear(USER_COOKIE));
    h.append(header::SET_COOKIE, clear(crate::auth::ADMIN_COOKIE));
    h.append(header::SET_COOKIE, clear(PENDING_COOKIE));
    resp
}

// ---------------------------------------------------------------- Admin → Users

pub struct ListRow {
    pub id: i64,
    pub name: String,
    pub code: bool,
    pub blocked: bool,
    pub last_login: String,
}

#[derive(Template)]
#[template(path = "users.html")]
struct UsersTpl {
    page: Page,
    tab: &'static str,
    message: String,
    error: String,
    /// (name, password) to show once after creating or resetting.
    shown: Option<(String, String)>,
    admin_code: bool,
    admin_last: String,
    outside: bool,
    users: Vec<ListRow>,
    suggestion: String,
    proxy_warning: bool,
    /// Reverse-proxy mode is on.
    proxy_on: bool,
    proxy_header: String,
    /// M3USORT_TRUSTED_PROXIES is set (needed for reverse-proxy mode).
    proxies_set: bool,
    proxies: String,
    guests: crate::guests::Rights,
}

fn when(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    format!(
        "{} {}",
        crate::localtime::date(ts),
        crate::localtime::time_of(ts)
    )
}

async fn users_render(
    st: &AppState,
    headers: &HeaderMap,
    message: String,
    error: String,
    shown: Option<(String, String)>,
) -> Response {
    let rows: Vec<UserRow> = sqlx::query_as("SELECT * FROM users ORDER BY name")
        .fetch_all(&st.db)
        .await
        .unwrap_or_default();
    let with_code: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT name FROM secrets WHERE name LIKE 'totp:user:%'")
            .fetch_all(&st.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let users = rows
        .into_iter()
        .map(|u| ListRow {
            code: with_code.contains(&Who::User(u.id).secret_name()),
            id: u.id,
            name: u.name,
            blocked: u.blocked,
            last_login: when(u.last_login),
        })
        .collect();
    let admin_last = s::get(&st.db, ADMIN_LAST_LOGIN)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .map(when)
        .unwrap_or_default();
    render(UsersTpl {
        page: Page::admin("Users"),
        tab: "users",
        message,
        error,
        shown,
        admin_code: has_code(st, Who::Admin).await,
        admin_last,
        outside: access::is_outside(headers),
        users,
        suggestion: temp_password(),
        proxy_warning: access::untrusted_proxy_seen() && access::get().proxies.is_empty(),
        proxy_on: proxy_mode().is_some(),
        proxy_header: s::get(&st.db, PROXY_HEADER_KEY)
            .await
            .ok()
            .flatten()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_PROXY_HEADER.to_string()),
        proxies_set: !access::get().proxies.is_empty(),
        proxies: access::describe_proxies(),
        guests: crate::guests::rights(),
    })
}

#[derive(Deserialize)]
pub struct MsgQuery {
    #[serde(default)]
    msg: String,
    #[serde(default)]
    err: String,
}

pub async fn users_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MsgQuery>,
) -> Response {
    users_render(&st, &headers, q.msg, q.err, None).await
}

#[derive(Deserialize)]
pub struct NewUserForm {
    name: String,
    password: String,
}

fn valid_name(n: &str) -> bool {
    (2..=32).contains(&n.len())
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !n.eq_ignore_ascii_case("admin")
}

pub async fn user_new(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<NewUserForm>,
) -> Response {
    let name = f.name.trim().to_lowercase();
    let password = f.password.trim().to_string();
    let err = if !valid_name(&name) {
        "Name: 2–32 letters, digits, dots, dashes or underscores (not \"admin\")."
    } else if password.chars().count() < 8 {
        "Temporary password: at least 8 characters."
    } else {
        ""
    };
    if !err.is_empty() {
        return users_render(&st, &headers, String::new(), err.into(), None).await;
    }
    let hash = hash_off_thread(password.clone()).await;
    let res = sqlx::query(
        "INSERT INTO users (name, pw_hash, must_change, temp_until, created_at) VALUES (?, ?, 1, ?, ?)",
    )
    .bind(&name)
    .bind(hash)
    .bind(now() + TEMP_DAYS * 86_400)
    .bind(now())
    .execute(&st.db)
    .await;
    match res {
        Err(e) if e.to_string().contains("UNIQUE") => {
            users_render(
                &st,
                &headers,
                String::new(),
                format!("There's already a user \"{name}\"."),
                None,
            )
            .await
        }
        Err(e) => {
            users_render(
                &st,
                &headers,
                String::new(),
                format!("Saving failed: {e}"),
                None,
            )
            .await
        }
        Ok(_) => {
            tracing::info!("user '{name}' added");
            users_render(
                &st,
                &headers,
                String::new(),
                String::new(),
                Some((name, password)),
            )
            .await
        }
    }
}

pub async fn user_action(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, action)): Path<(i64, String)>,
) -> Response {
    let Some(u) = user_by_id(&st.db, id).await else {
        return Redirect::to("/admin/users?err=No%20such%20user.").into_response();
    };
    let bump = |sql: &'static str| {
        let db = st.db.clone();
        async move { sqlx::query(sql).bind(id).execute(&db).await.map(|_| ()) }
    };
    let (msg, shown) = match action.as_str() {
        "reset-code" => {
            clear_code(&st, Who::User(id)).await;
            let _ = bump("UPDATE users SET session_gen = session_gen + 1 WHERE id = ?").await;
            (
                format!(
                    "Code of {} reset: set up again at the next login from outside.",
                    u.name
                ),
                None,
            )
        }
        "block" => {
            let _ =
                bump("UPDATE users SET blocked = 1, session_gen = session_gen + 1 WHERE id = ?")
                    .await;
            (format!("{} is blocked and logged out.", u.name), None)
        }
        "unblock" => {
            let _ = bump("UPDATE users SET blocked = 0 WHERE id = ?").await;
            (format!("{} can log in again.", u.name), None)
        }
        "delete" => {
            clear_code(&st, Who::User(id)).await;
            let _ = bump("DELETE FROM users WHERE id = ?").await;
            (format!("{} deleted.", u.name), None)
        }
        "password" => {
            let pw = temp_password();
            let hash = hash_off_thread(pw.clone()).await;
            let _ = sqlx::query(
                "UPDATE users SET pw_hash = ?, must_change = 1, temp_until = ?, session_gen = session_gen + 1 WHERE id = ?",
            )
            .bind(hash)
            .bind(now() + TEMP_DAYS * 86_400)
            .bind(id)
            .execute(&st.db)
            .await;
            (String::new(), Some((u.name.clone(), pw)))
        }
        _ => return Redirect::to("/admin/users").into_response(),
    };
    tracing::info!("user '{}': {action}", u.name);
    users_render(&st, &headers, msg, String::new(), shown).await
}

#[derive(Deserialize)]
pub struct ModeForm {
    mode: String,
    #[serde(default)]
    header: String,
}

fn valid_header(h: &str) -> bool {
    (1..=64).contains(&h.len()) && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Admin → Users → "Login from outside": M3Usort accounts or the reverse proxy.
/// Admin → Users → "What guests can do".
pub async fn guest_rights_save(State(st): State<AppState>, body: String) -> Response {
    let on = |k: &str| {
        url::form_urlencoded::parse(body.as_bytes()).any(|(name, v)| name == k && v == "1")
    };
    let r = crate::guests::Rights {
        dashboard: on("dashboard"),
        refresh: on("refresh"),
        browse: on("browse"),
        add: on("add"),
        wanted: on("wanted"),
        live: on("live"),
    };
    match crate::guests::save(&st.db, r).await {
        Ok(()) => Redirect::to(&format!(
            "/admin/users?msg={}#guestrights",
            urlencode("Saved what guests can do.")
        ))
        .into_response(),
        Err(e) => Redirect::to(&format!(
            "/admin/users?err={}",
            urlencode(&format!("Could not save: {e}"))
        ))
        .into_response(),
    }
}

pub async fn mode_save(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<ModeForm>,
) -> Response {
    let err = |e: &str| Redirect::to(&format!("/admin/users?err={}", urlencode(e))).into_response();
    let header = f.header.trim().to_string();
    let was_proxy = proxy_mode().is_some();
    match f.mode.as_str() {
        "proxy" => {
            if access::get().proxies.is_empty() {
                return err(
                    "Set M3USORT_TRUSTED_PROXIES to your reverse proxy's IP first (and restart): otherwise M3Usort can't tell who came through it.",
                );
            }
            let header = if header.is_empty() {
                DEFAULT_PROXY_HEADER.to_string()
            } else {
                header
            };
            if !valid_header(&header) {
                return err("Header name: letters, digits and dashes only (e.g. Remote-User).");
            }
            let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM users")
                .fetch_all(&st.db)
                .await
                .unwrap_or_default();
            for id in &ids {
                clear_code(&st, Who::User(*id)).await;
            }
            let _ = sqlx::query("DELETE FROM users").execute(&st.db).await;
            let _ = s::set(&st.db, PROXY_HEADER_KEY, &header).await;
            let _ = s::set(&st.db, MODE_KEY, "proxy").await;
            load_mode(&st.db).await;
            tracing::info!(
                "login from outside: reverse proxy (header {header}); {} local user(s) deleted",
                ids.len()
            );
            let msg = if was_proxy {
                format!("Saved: the proxy's username header is {header}.")
            } else {
                format!(
                    "Login from outside now goes through your reverse proxy (header {header}). {} local user(s) deleted.",
                    ids.len()
                )
            };
            Redirect::to(&format!("/admin/users?msg={}", urlencode(&msg))).into_response()
        }
        "local" => {
            let _ = s::set(&st.db, MODE_KEY, "local").await;
            load_mode(&st.db).await;
            if was_proxy {
                // Admin sessions made through the proxy had no M3Usort code.
                let _ = s::bump_session_generation(&st.db).await;
                tracing::info!(
                    "login from outside: M3Usort accounts; all admin sessions logged out"
                );
                let _ = headers;
                return Redirect::to("/login").into_response();
            }
            Redirect::to("/admin/users").into_response()
        }
        _ => Redirect::to("/admin/users").into_response(),
    }
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Admin → Users → "Set up code" for the admin (only on the home network).
pub async fn admin_code_page(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if access::is_outside(&headers) {
        return Redirect::to("/admin/users").into_response();
    }
    if has_code(&st, Who::Admin).await {
        return Redirect::to("/admin/users?msg=The%20admin%20code%20is%20already%20on.")
            .into_response();
    }
    setup_render(
        &st,
        Who::Admin,
        "admin",
        "/admin/users/admin-code",
        String::new(),
    )
    .await
}

pub async fn admin_code_save(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<CodeForm>,
) -> Response {
    if access::is_outside(&headers) || has_code(&st, Who::Admin).await {
        return Redirect::to("/admin/users").into_response();
    }
    match setup_confirm(&st, Who::Admin, "admin", &f.code).await {
        Err(e) => setup_render(&st, Who::Admin, "admin", "/admin/users/admin-code", e).await,
        Ok(codes) => render(RecoveryTpl {
            page: Page::admin("Your recovery codes"),
            codes,
            next: "/admin/users".into(),
        }),
    }
}

/// `m3usort reset-mfa NAME`: remove a code (admin or user) from the command line.
pub async fn reset_code_cli(db: &SqlitePool, name: &str) -> anyhow::Result<String> {
    ensure_table(db).await?;
    let who = if name.eq_ignore_ascii_case("admin") {
        Who::Admin
    } else {
        let u = user_by_name(db, name)
            .await
            .ok_or_else(|| anyhow::anyhow!("no user '{name}'"))?;
        Who::User(u.id)
    };
    s::delete_secret(db, &who.secret_name()).await?;
    s::delete_secret(db, &who.pending_name()).await?;
    code_ok(db, who).await;
    match who {
        Who::Admin => {
            s::set(db, ADMIN_STEP, "0").await?;
            s::set(db, ADMIN_RECOVERY, "").await?;
            s::bump_session_generation(db).await?;
            Ok("Admin code removed and all admin sessions logged out. Set it up again under Admin → Users (on your home network).".into())
        }
        Who::User(id) => {
            sqlx::query("UPDATE users SET totp_step = 0, recovery = '', session_gen = session_gen + 1 WHERE id = ?")
                .bind(id)
                .execute(db)
                .await?;
            Ok(format!(
                "Code of '{name}' removed; they set it up again at the next login from outside."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_used_once() {
        let secret = new_secret();
        let t = totp_for(&secret, "danny").unwrap();
        let code = t.generate_current().to_string();
        let step = check_code(&t, &code, 0).expect("fresh code");
        assert!(check_code(&t, &code, step).is_none(), "replay");
        assert!(check_code(&t, "000000x", 0).is_none() || code == "000000");
        // Spaces as shown in apps ("482 913") are fine.
        let spaced = format!("{} {}", &code[..3], &code[3..]);
        assert_eq!(check_code(&t, &spaced, 0), Some(step));
    }

    #[test]
    fn recovery_codes_normalize() {
        assert_eq!(hash_recovery("7kq2-m9xd"), hash_recovery("7KQ2M9XD"));
        assert_eq!(hash_recovery(" 7KQ2 M9XD "), hash_recovery("7KQ2-M9XD"));
        assert_ne!(hash_recovery("7KQ2-M9XE"), hash_recovery("7KQ2-M9XD"));
    }

    #[test]
    fn temp_passwords_and_names() {
        let p = temp_password();
        assert_eq!(p.split('-').count(), 4, "{p}");
        assert!(p.len() >= 10);
        assert!(valid_name("naomi"));
        assert!(valid_name("danny.v"));
        assert!(!valid_name("Admin"));
        assert!(!valid_name("a"));
        assert!(!valid_name("bad name"));
        assert_eq!(WORDS.len(), 256);
        let set: std::collections::HashSet<_> = WORDS.iter().collect();
        assert_eq!(set.len(), 256, "no duplicate words");
    }

    #[test]
    fn qr_and_grouping() {
        assert!(
            qr_svg("otpauth://totp/M3Usort:danny?secret=JBSWY3DPEHPK3PXP").starts_with("<?xml")
        );
        assert_eq!(grouped("JBSWY3DPEHPK3PXP"), "JBSW Y3DP EHPK 3PXP");
    }
}
