//! Notifications to Telegram and/or a Home Assistant webhook.
//!
//! Channels: Telegram (bot token + chat id) and Home Assistant (webhook URL).
//! An empty channel is not used. Events, each with its own switch:
//! - Wanted found (one message per term, with poster)
//! - Daily summary at a chosen time: new movies, series and episodes of the last
//!   24 hours (no message when nothing is new)
//! - Update available (once per version / beta build)
//! - Subscription expires within 7 days (once per expiry date)
//! - Something failed (catalog, playlist, VOD run, backup, provider check);
//!   the same problem at most once a day
//!
//! Sending never blocks the caller for long and never fails it: errors are logged.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::settings as s;
use crate::web::AppState;

pub const TG_CHAT: &str = "notify_tg_chat";
pub const TG_CHAT_NAME: &str = "notify_tg_chat_name";
pub const HA_URL: &str = "notify_ha_url";
pub const EV_WANTED: &str = "notify_ev_wanted";
pub const EV_SUMMARY: &str = "notify_ev_summary";
/// Parts of the daily summary (movies, series, episodes on; wanted off, as
/// each find already gets its own message).
pub const SUM_MOVIES: &str = "notify_sum_movies";
pub const SUM_SERIES: &str = "notify_sum_series";
pub const SUM_EPISODES: &str = "notify_sum_episodes";
pub const SUM_WANTED: &str = "notify_sum_wanted";
/// What the provider added (as on the New page); on by default.
pub const SUM_PROVIDER: &str = "notify_sum_provider";
pub const SUMMARY_TIME: &str = "notify_summary_time";
pub const EV_UPDATE: &str = "notify_ev_update";
pub const EV_EXPIRY: &str = "notify_ev_expiry";
pub const EV_FAIL: &str = "notify_ev_fail";
const SUMMARY_LAST: &str = "notify_summary_last";
const UPDATE_LAST: &str = "notify_update_last";
const EXPIRY_LAST: &str = "notify_expiry_last";

pub const DEFAULT_SUMMARY_TIME: &str = "09:00";
const EXPIRY_DAYS: i64 = 7;
const FAIL_EVERY_SECS: i64 = 24 * 3600;
/// Telegram's API; M3USORT_TELEGRAM_BASE overrides it (tests).
fn telegram_api() -> String {
    std::env::var("M3USORT_TELEGRAM_BASE").unwrap_or_else(|_| "https://api.telegram.org".into())
}

fn now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Tables for episodes written by a run (for the summary) and for "already told
/// about this problem". Created at start; no migration, so an older image still
/// starts on this database.
pub async fn ensure_tables(db: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS notify_episodes (
            at INTEGER NOT NULL, show TEXT NOT NULL, code TEXT NOT NULL)",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS notify_sent (
            key TEXT PRIMARY KEY, at INTEGER NOT NULL)",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Remember new episodes of a show for the daily summary.
pub async fn record_episodes(db: &SqlitePool, show: &str, codes: &[String]) {
    let now = now_secs();
    for c in codes {
        let _ = sqlx::query("INSERT INTO notify_episodes (at, show, code) VALUES (?, ?, ?)")
            .bind(now)
            .bind(show)
            .bind(c)
            .execute(db)
            .await;
    }
    let _ = sqlx::query("DELETE FROM notify_episodes WHERE at < ?")
        .bind(now - 7 * 86_400)
        .execute(db)
        .await;
}

// ------------------------------------------------------------------ settings

#[derive(Clone, Default)]
pub struct Config {
    pub tg_token: String,
    pub tg_chat: String,
    pub tg_chat_name: String,
    pub ha_url: String,
    pub ev_wanted: bool,
    pub ev_summary: bool,
    pub sum_movies: bool,
    pub sum_series: bool,
    pub sum_episodes: bool,
    pub sum_wanted: bool,
    pub sum_provider: bool,
    pub summary_time: String,
    pub ev_update: bool,
    pub ev_expiry: bool,
    pub ev_fail: bool,
}

impl Config {
    pub fn telegram(&self) -> bool {
        !self.tg_token.is_empty() && !self.tg_chat.is_empty()
    }
    pub fn any_channel(&self) -> bool {
        self.telegram() || !self.ha_url.is_empty()
    }
}

/// Event switches default to on (the daily summary too: it only sends when
/// something is new); nothing is sent until a channel is filled in.
pub async fn config(st: &AppState) -> Config {
    let get = |k: &'static str| async move { s::get(&st.db, k).await.ok().flatten() };
    let on = |v: Option<String>| v.as_deref() != Some("0");
    Config {
        tg_token: s::get_secret(&st.db, &st.key, s::SECRET_TELEGRAM_TOKEN)
            .await
            .ok()
            .flatten()
            .unwrap_or_default(),
        tg_chat: get(TG_CHAT).await.unwrap_or_default(),
        tg_chat_name: get(TG_CHAT_NAME).await.unwrap_or_default(),
        ha_url: get(HA_URL).await.unwrap_or_default(),
        ev_wanted: on(get(EV_WANTED).await),
        ev_summary: on(get(EV_SUMMARY).await),
        sum_movies: on(get(SUM_MOVIES).await),
        sum_series: on(get(SUM_SERIES).await),
        sum_episodes: on(get(SUM_EPISODES).await),
        sum_wanted: get(SUM_WANTED).await.as_deref() == Some("1"),
        sum_provider: on(get(SUM_PROVIDER).await),
        summary_time: get(SUMMARY_TIME)
            .await
            .filter(|t| t.len() == 5)
            .unwrap_or_else(|| DEFAULT_SUMMARY_TIME.into()),
        ev_update: on(get(EV_UPDATE).await),
        ev_expiry: on(get(EV_EXPIRY).await),
        ev_fail: on(get(EV_FAIL).await),
    }
}

// ------------------------------------------------------------------ sending

/// One notification. `html` is for Telegram (only <b>, <i> and escaped text);
/// Home Assistant gets `plain` plus the fields.
pub struct Note {
    pub event: &'static str,
    pub title: String,
    pub html: String,
    pub plain: String,
    pub poster: Option<String>,
    pub kind: Option<&'static str>,
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(format!("m3usort/{}", crate::version::VERSION))
        .build()
        .expect("http client")
}

/// Send to every channel that is set up. Returns one line per channel.
pub async fn send(cfg: &Config, n: &Note) -> Vec<Result<String, String>> {
    let mut out = Vec::new();
    if cfg.telegram() {
        out.push(
            telegram_send(&cfg.tg_token, &cfg.tg_chat, n)
                .await
                .map(|_| "Telegram: sent".to_string())
                .map_err(|e| format!("Telegram: {e}")),
        );
    }
    if !cfg.ha_url.is_empty() {
        out.push(
            ha_send(&cfg.ha_url, n)
                .await
                .map(|_| "Home Assistant: sent".to_string())
                .map_err(|e| format!("Home Assistant: {e}")),
        );
    }
    for r in &out {
        match r {
            Ok(_) => tracing::debug!("notification '{}' sent", n.event),
            Err(e) => tracing::warn!("notification '{}' failed: {e}", n.event),
        }
    }
    out
}

/// Telegram's answer: {"ok":true,...} or {"ok":false,"description":"..."}.
async fn tg_call(token: &str, method: &str, body: &Value) -> Result<Value, String> {
    let r = client()
        .post(format!("{}/bot{token}/{method}", telegram_api()))
        .json(body)
        .send()
        .await
        .map_err(|e| crate::logfile::redact(&e.to_string()).replace(token, "<token>"))?;
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    if v["ok"].as_bool() == Some(true) {
        Ok(v["result"].clone())
    } else {
        Err(v["description"]
            .as_str()
            .unwrap_or("unknown error")
            .to_string())
    }
}

async fn telegram_send(token: &str, chat: &str, n: &Note) -> Result<(), String> {
    // With a poster: a photo with the text as caption (max 1024 characters).
    // Telegram fetches the picture itself; if it can't (a local URL), fall back
    // to a plain message.
    if let Some(p) = n.poster.as_deref().filter(|p| p.starts_with("https://"))
        && n.html.chars().count() <= 1000
    {
        let photo = tg_call(
            token,
            "sendPhoto",
            &json!({"chat_id": chat, "photo": p, "caption": n.html, "parse_mode": "HTML"}),
        )
        .await;
        if photo.is_ok() {
            return Ok(());
        }
    }
    tg_call(
        token,
        "sendMessage",
        &json!({"chat_id": chat, "text": n.html, "parse_mode": "HTML",
                "link_preview_options": {"is_disabled": true}}),
    )
    .await
    .map(|_| ())
}

async fn ha_send(url: &str, n: &Note) -> Result<(), String> {
    let r = client()
        .post(url)
        .json(&json!({
            "event": n.event,
            "title": n.title,
            "message": n.plain,
            "type": n.kind,
            "poster": n.poster,
        }))
        .send()
        .await
        .map_err(|e| crate::logfile::redact(&e.to_string()))?;
    if r.status().is_success() {
        Ok(())
    } else {
        Err(format!("answered {}", r.status()))
    }
}

/// "Find my chat": the newest chat that wrote to the bot.
/// Asks for up to 100 waiting messages (Telegram returns the oldest first) and
/// takes the last. No offset: that would mark messages as read, and a bot shared
/// with another program would lose them there.
pub async fn find_chat(token: &str) -> Result<(String, String), String> {
    let updates = tg_call(token, "getUpdates", &json!({"limit": 100})).await?;
    let chat = updates
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find_map(|u| {
            let m = u
                .get("message")
                .or_else(|| u.get("channel_post"))
                .or_else(|| u.get("my_chat_member"))?;
            m.get("chat").cloned()
        })
        .ok_or(
            "No message found. Send your bot a message in Telegram and try again right away. \
             Is another program (Home Assistant, another project) also using this bot? Then it \
             reads the messages first: enter your chat id by hand (send any message to \
             @userinfobot in Telegram to get it), or make a separate bot for M3Usort.",
        )?;
    let id = chat["id"]
        .as_i64()
        .map(|i| i.to_string())
        .ok_or("chat without id")?;
    let name = chat["title"]
        .as_str()
        .or_else(|| chat["first_name"].as_str())
        .or_else(|| chat["username"].as_str())
        .unwrap_or("chat")
        .to_string();
    Ok((id, name))
}

pub fn test_note() -> Note {
    Note {
        event: "test",
        title: "M3Usort test".into(),
        html: "✅ <b>M3Usort</b>\nTest message: notifications work.".into(),
        plain: "Test message: notifications work.".into(),
        poster: None,
        kind: None,
    }
}

// ------------------------------------------------------------------ events

/// Wanted term found and added.
pub async fn wanted_found(
    st: &AppState,
    term: &str,
    is_movie: bool,
    ids: &[i64],
    names: &[String],
) {
    let cfg = config(st).await;
    if !cfg.ev_wanted || !cfg.any_channel() {
        return;
    }
    let poster: Option<String> = match ids.first() {
        Some(id) if is_movie => {
            sqlx::query_scalar("SELECT COALESCE(poster, icon) FROM movies WHERE stream_id = ?")
                .bind(id)
                .fetch_optional(&st.db)
                .await
                .ok()
                .flatten()
                .flatten()
        }
        Some(id) => {
            sqlx::query_scalar("SELECT COALESCE(poster, cover) FROM series WHERE series_id = ?")
                .bind(id)
                .fetch_optional(&st.db)
                .await
                .ok()
                .flatten()
                .flatten()
        }
        None => None,
    };
    let what = if is_movie { "movie" } else { "series" };
    let list = names.join(", ");
    let n = Note {
        event: "wanted_found",
        title: list.clone(),
        html: format!(
            "🎬 <b>Wanted found</b>\n{} · {what}\nAdded to your library (wanted: “{}”).",
            esc(&list),
            esc(term)
        ),
        plain: format!("Wanted found: {list} ({what})"),
        poster: poster.filter(|p| !p.is_empty()),
        kind: Some(if is_movie { "movie" } else { "series" }),
    };
    send(&cfg, &n).await;
}

/// A problem, told at most once a day per `key`.
pub async fn problem(st: &AppState, key: &str, text: &str) {
    let cfg = config(st).await;
    if !cfg.ev_fail || !cfg.any_channel() {
        return;
    }
    let key = format!("fail:{key}");
    let last: Option<i64> = sqlx::query_scalar("SELECT at FROM notify_sent WHERE key = ?")
        .bind(&key)
        .fetch_optional(&st.db)
        .await
        .ok()
        .flatten();
    if last.is_some_and(|t| now_secs() - t < FAIL_EVERY_SECS) {
        return;
    }
    let _ = sqlx::query(
        "INSERT INTO notify_sent (key, at) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET at = excluded.at",
    )
    .bind(&key)
    .bind(now_secs())
    .execute(&st.db)
    .await;
    // Never send provider logins along (URLs in error texts carry them).
    let short: String = crate::logfile::redact(text).chars().take(500).collect();
    let n = Note {
        event: "problem",
        title: "M3Usort problem".into(),
        html: format!("⚠️ <b>M3Usort problem</b>\n{}", esc(&short)),
        plain: short,
        poster: None,
        kind: None,
    };
    send(&cfg, &n).await;
}

/// Scheduler hook (every minute): daily summary, update, expiry.
pub async fn tick(st: &AppState) -> anyhow::Result<()> {
    if !st.is_setup_done() {
        return Ok(());
    }
    let cfg = config(st).await;
    if !cfg.any_channel() {
        return Ok(());
    }
    if cfg.ev_summary {
        maybe_summary(st, &cfg).await?;
    }
    if cfg.ev_update {
        maybe_update(st, &cfg).await?;
    }
    if cfg.ev_expiry {
        maybe_expiry(st, &cfg).await?;
    }
    Ok(())
}

async fn maybe_summary(st: &AppState, cfg: &Config) -> anyhow::Result<()> {
    let today = crate::localtime::today();
    if crate::localtime::hh_mm() < cfg.summary_time
        || s::get(&st.db, SUMMARY_LAST).await?.as_deref() == Some(today.as_str())
    {
        return Ok(());
    }
    s::set(&st.db, SUMMARY_LAST, &today).await?;
    let since = now_secs() - 86_400;
    let movies: Vec<String> = if !cfg.sum_movies {
        Vec::new()
    } else {
        sqlx::query_scalar(
        "SELECT folder FROM library_movies WHERE added_at >= ? AND via <> 'adopted' ORDER BY added_at",
    )
    .bind(since)
    .fetch_all(&st.db)
    .await?
    };
    let series: Vec<String> = if !cfg.sum_series {
        Vec::new()
    } else {
        sqlx::query_scalar(
        "SELECT folder FROM library_series WHERE added_at >= ? AND via <> 'adopted' ORDER BY added_at",
    )
    .bind(since)
    .fetch_all(&st.db)
    .await?
    };
    let eps: Vec<(String, String)> = if !cfg.sum_episodes {
        Vec::new()
    } else {
        sqlx::query_as("SELECT show, code FROM notify_episodes WHERE at >= ? ORDER BY show, code")
            .bind(since)
            .fetch_all(&st.db)
            .await?
    };
    // found_names holds the titles of one term joined with " | ".
    let wanted: Vec<String> = if !cfg.sum_wanted {
        Vec::new()
    } else {
        sqlx::query_scalar::<_, String>(
            "SELECT COALESCE(found_names, term) FROM wanted WHERE found_at >= ? ORDER BY found_at",
        )
        .bind(since)
        .fetch_all(&st.db)
        .await?
        .iter()
        .flat_map(|n| n.split(" | ").map(str::to_string).collect::<Vec<_>>())
        .collect()
    };
    // New at the provider: the same as the New page (adult categories hidden).
    let provider = |sql: &'static str| async move {
        if !cfg.sum_provider {
            return Ok::<Vec<String>, sqlx::Error>(Vec::new());
        }
        sqlx::query_scalar(sql).bind(since).fetch_all(&st.db).await
    };
    let prov_movies = provider(
        "SELECT t.name FROM movies t LEFT JOIN categories c ON c.kind = 'movie' AND c.id = t.category_id
         WHERE t.added >= ? AND (c.adult IS NULL OR c.adult = 0) ORDER BY t.added DESC",
    )
    .await?;
    let prov_series = provider(
        "SELECT t.name FROM series t LEFT JOIN categories c ON c.kind = 'series' AND c.id = t.category_id
         WHERE t.added >= ? AND (c.adult IS NULL OR c.adult = 0) ORDER BY t.added DESC",
    )
    .await?;
    let parts = Parts {
        movies,
        series,
        eps,
        wanted,
        prov_movies,
        prov_series,
    };
    let Some((html, plain)) = summary_text(&parts) else {
        tracing::info!("Daily summary: nothing new in the last 24 hours, not sent");
        return Ok(());
    };
    tracing::info!("Daily summary sent: {}", parts.counts());
    let n = Note {
        event: "daily_summary",
        title: "New in the last 24 hours".into(),
        html,
        plain,
        poster: None,
        kind: None,
    };
    send(cfg, &n).await;
    Ok(())
}

/// At most this many names per line; the rest becomes "+N".
const LIST_MAX: usize = 8;

fn list(items: &[String]) -> String {
    let mut s = items
        .iter()
        .take(LIST_MAX)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > LIST_MAX {
        s.push_str(&format!(" … +{}", items.len() - LIST_MAX));
    }
    s
}

/// Episodes grouped per show: "Bitterzoet S03E04, S03E05".
fn episode_groups(eps: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (show, code) in eps {
        match out.last_mut() {
            Some((s, c)) if s == show => c.push(code.clone()),
            _ => out.push((show.clone(), vec![code.clone()])),
        }
    }
    out.into_iter()
        .map(|(show, codes)| {
            if codes.len() <= 3 {
                format!("{show} {}", codes.join(", "))
            } else {
                format!(
                    "{show} {}–{} ({})",
                    codes[0],
                    codes[codes.len() - 1],
                    codes.len()
                )
            }
        })
        .collect()
}

/// What goes into one daily summary.
#[derive(Default)]
struct Parts {
    movies: Vec<String>,
    series: Vec<String>,
    eps: Vec<(String, String)>,
    wanted: Vec<String>,
    prov_movies: Vec<String>,
    prov_series: Vec<String>,
}

impl Parts {
    fn is_empty(&self) -> bool {
        self.movies.is_empty()
            && self.series.is_empty()
            && self.eps.is_empty()
            && self.wanted.is_empty()
            && self.prov_movies.is_empty()
            && self.prov_series.is_empty()
    }

    /// "2 movies, 5 episodes, 7 new at provider" for the log.
    fn counts(&self) -> String {
        [
            (self.movies.len(), "movie(s) added"),
            (self.series.len(), "series added"),
            (self.eps.len(), "episode(s)"),
            (self.wanted.len(), "wanted found"),
            (
                self.prov_movies.len() + self.prov_series.len(),
                "new at provider",
            ),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, w)| format!("{n} {w}"))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

fn summary_text(p: &Parts) -> Option<(String, String)> {
    if p.is_empty() {
        return None;
    }
    let (movies, series, eps, wanted) = (&p.movies, &p.series, &p.eps, &p.wanted);
    let mut lines: Vec<(String, String)> = Vec::new();
    if !movies.is_empty() {
        lines.push((format!("Movies added ({})", movies.len()), list(movies)));
    }
    if !series.is_empty() {
        lines.push((format!("Series added ({})", series.len()), list(series)));
    }
    if !eps.is_empty() {
        lines.push((
            format!("New episodes ({})", eps.len()),
            list(&episode_groups(eps)),
        ));
    }
    if !wanted.is_empty() {
        lines.push(("Wanted found".into(), list(wanted)));
    }
    if !p.prov_movies.is_empty() {
        lines.push((
            format!("New at provider: movies ({})", p.prov_movies.len()),
            list(&p.prov_movies),
        ));
    }
    if !p.prov_series.is_empty() {
        lines.push((
            format!("New at provider: series ({})", p.prov_series.len()),
            list(&p.prov_series),
        ));
    }
    // An empty line between the parts (movies, series, episodes, wanted).
    let html = std::iter::once("📺 <b>New in the last 24 hours</b>".to_string())
        .chain(
            lines
                .iter()
                .map(|(k, v)| format!("<b>{}</b>: {}", esc(k), esc(v))),
        )
        .collect::<Vec<_>>()
        .join("\n\n");
    let plain = lines
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    Some((html, plain))
}

async fn maybe_update(st: &AppState, cfg: &Config) -> anyhow::Result<()> {
    let u = st.update.read().await.clone();
    let (Some(latest), true) = (u.latest.clone(), u.update_available) else {
        return Ok(());
    };
    if s::get(&st.db, UPDATE_LAST).await?.as_deref() == Some(latest.as_str()) {
        return Ok(());
    }
    s::set(&st.db, UPDATE_LAST, &latest).await?;
    let url = u.release_url.unwrap_or_default();
    let (head, plain) = if u.beta {
        (
            format!("🆕 <b>New beta build available</b> ({})", esc(&latest)),
            format!("New beta build available ({latest})"),
        )
    } else {
        (
            format!("🆕 <b>M3Usort {} available</b>", esc(&latest)),
            format!("M3Usort {latest} available"),
        )
    };
    let n = Note {
        event: "update",
        title: plain.clone(),
        html: format!(
            "{head}\nYou run {}.\n<a href=\"{}\">{}</a>",
            esc(crate::version::VERSION),
            esc(&url),
            "Changelog"
        ),
        plain: format!("{plain}. {url}"),
        poster: None,
        kind: None,
    };
    send(cfg, &n).await;
    Ok(())
}

async fn maybe_expiry(st: &AppState, cfg: &Config) -> anyhow::Result<()> {
    let Some(v) = crate::account::view(&st.db).await else {
        return Ok(());
    };
    let Some(days) = v.days_left else {
        return Ok(());
    };
    if days > EXPIRY_DAYS {
        return Ok(());
    }
    // Once per expiry date (a renewal gives a new date and a new warning later).
    let mark = v.expires.clone();
    if s::get(&st.db, EXPIRY_LAST).await?.as_deref() == Some(mark.as_str()) {
        return Ok(());
    }
    s::set(&st.db, EXPIRY_LAST, &mark).await?;
    let text = if days < 0 {
        format!("Your IPTV subscription expired on {mark}.")
    } else if days == 0 {
        format!("Your IPTV subscription expires today ({mark}).")
    } else {
        format!("Your IPTV subscription expires in {days} day(s), on {mark}.")
    };
    let n = Note {
        event: "expiry",
        title: "Subscription expires soon".into(),
        html: format!("⏳ <b>Subscription</b>\n{}", esc(&text)),
        plain: text,
        poster: None,
        kind: None,
    };
    send(cfg, &n).await;
    Ok(())
}

/// A chat id as Telegram takes it: a number (groups are negative) or @channelname.
pub fn valid_chat(c: &str) -> bool {
    let c = c.trim();
    let num = c.strip_prefix('-').unwrap_or(c);
    (!num.is_empty() && num.chars().all(|ch| ch.is_ascii_digit()))
        || (c.len() > 1
            && c.starts_with('@')
            && c[1..]
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_ids() {
        for ok in ["482913377", "-1001234567890", "@my_channel"] {
            assert!(valid_chat(ok), "{ok}");
        }
        for bad in ["", "-", "@", "abc", "12 34", "@a-b"] {
            assert!(!valid_chat(bad), "{bad}");
        }
    }

    #[test]
    fn summary_only_when_something_new() {
        assert!(summary_text(&Parts::default()).is_none());
        let eps: Vec<(String, String)> = ["S03E04", "S03E05", "S03E06", "S03E07"]
            .iter()
            .map(|c| ("Bitterzoet".to_string(), c.to_string()))
            .chain([("Flikken".to_string(), "S19E01".to_string())])
            .collect();
        let p = Parts {
            movies: vec!["Dune (2021)".into()],
            eps,
            prov_movies: vec!["Paradijs (2026)".into(), "DreamQuil (2026)".into()],
            ..Parts::default()
        };
        let (html, plain) = summary_text(&p).unwrap();
        assert!(plain.contains("Movies added (1): Dune (2021)"));
        assert!(plain.contains("New episodes (5): Bitterzoet S03E04–S03E07 (4), Flikken S19E01"));
        assert!(plain.contains("New at provider: movies (2): Paradijs (2026), DreamQuil (2026)"));
        assert!(html.starts_with("📺 <b>New in the last 24 hours</b>\n\n<b>Movies added"));
        assert_eq!(
            p.counts(),
            "1 movie(s) added, 5 episode(s), 2 new at provider"
        );
        // Only the provider part: still a message.
        let only = Parts {
            prov_series: vec!["Bitterzoet".into()],
            ..Parts::default()
        };
        assert!(summary_text(&only).is_some());
    }

    #[test]
    fn long_lists_are_cut() {
        let items: Vec<String> = (1..=11).map(|i| format!("M{i}")).collect();
        assert_eq!(list(&items), "M1, M2, M3, M4, M5, M6, M7, M8 … +3");
    }

    #[test]
    fn problem_text_has_no_login() {
        let t = crate::logfile::redact(
            "failed (http://h/player_api.php?username=u&password=p&action=x)",
        );
        assert!(!t.contains("=u&") && !t.contains("=p&"));
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(esc("Tom & Jerry <3>"), "Tom &amp; Jerry &lt;3&gt;");
    }
}
