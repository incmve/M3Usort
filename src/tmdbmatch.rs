//! TMDB ids for series without one, by searching TMDB: only when the match is
//! unambiguous, and recorded as its own source so it can be told apart from (and
//! is replaced by) a provider or Jellyfin id.
//!
//! 1. Title + start date or year ("search"): search with `first_air_date_year`;
//!    accept the one result whose name equals the title and whose first air date
//!    is the provider's date (±1 day), or the only one with that name and year.
//! 2. Title only ("title"), when the provider gives no year: accept only if TMDB
//!    has exactly one show with exactly that name, across all years.
//! 3. Otherwise no id. A provider year that doesn't match never falls back to 2.

use jiff::civil::Date;
use reqwest::Client;
use serde_json::Value;

use crate::integrations::as_text;
use crate::tmdb;

pub const SRC_SEARCH: &str = "search";
pub const SRC_TITLE: &str = "title";

/// Settings value: which routes may set an id.
pub const MODE_OFF: &str = "off";
pub const MODE_YEAR: &str = "year";
pub const MODE_YEAR_TITLE: &str = "year_title";

#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
    /// Title as searched (prefixes, year and quality tags removed).
    pub title: String,
    norm: String,
    pub year: Option<i16>,
    pub date: Option<Date>,
    /// The year came from the title, not from the provider's date: it may be a
    /// season's year ("Temptation Island Benelux (2026)").
    pub year_from_title: bool,
    /// The title with the "country code" kept, tried when the cleaned one isn't
    /// found ("IT: Welcome to Derry": IT is also Italy's code).
    pub prefixed: Option<String>,
}

impl Wanted {
    fn with_title(&self, title: &str, year: Option<i16>) -> Wanted {
        Wanted {
            title: title.to_string(),
            norm: norm(title),
            year: self.year.or(year),
            date: self.date,
            year_from_title: self.year_from_title || (self.year.is_none() && year.is_some()),
            prefixed: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: i64,
    pub name: String,
    pub original_name: String,
    pub first_air_date: Option<Date>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Matched {
        tmdb_id: i64,
        source: &'static str,
        tmdb_name: String,
        tmdb_date: String,
    },
    /// Several shows with that name (and year): not chosen.
    Ambiguous(usize),
    /// No show with exactly that name (and year).
    NotFound,
    /// No year and title-only matching is off.
    NoYear,
}

/// Lowercase letters and digits, words separated by one space; "&" counts as "and".
pub fn norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.replace('&', " and ").chars() {
        // Grey's = Greys = Greyʻs (TMDB writes Hawaiʻi with an okina).
        if matches!(c, '\'' | '’' | '‘' | 'ʻ' | 'ʼ' | '`' | '´') {
            continue;
        }
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim().to_string()
}

fn year_at(s: &str) -> Option<i16> {
    let y: i16 = s.get(..4)?.parse().ok()?;
    (1900..=2100).contains(&y).then_some(y)
}

/// Country and language codes providers put in front of a title ("NL: ",
/// "|NL| ", "[EN] "). Only these are removed: "NCIS: New York" or "YOU - 2018"
/// keep their first word.
const PREFIX_CODES: &[&str] = &[
    "NL", "BE", "VL", "FL", "UK", "GB", "US", "USA", "EN", "ENG", "DE", "GER", "FR", "ES", "IT",
    "TR", "PL", "AR", "SE", "DK", "NO", "FI", "PT", "BR", "IN", "KR", "JP", "CN", "MULTI",
];

fn is_code(s: &str) -> bool {
    PREFIX_CODES.contains(&s.trim())
}

/// Provider title without the bits TMDB doesn't have: country/language prefixes
/// (only the codes above), a trailing "(2001)" / "[2001]" (returned as year),
/// "(NL)"-style tags and quality tags ("4K", "HEVC", …).
pub fn clean_title(name: &str) -> (String, Option<i16>) {
    clean(name, true)
}

fn clean(name: &str, strip_prefix: bool) -> (String, Option<i16>) {
    let mut t = name.trim().to_string();
    for (open, close) in [("|", "|"), ("[", "]"), ("(", ")")] {
        if !strip_prefix {
            break;
        }
        if let Some(rest) = t.strip_prefix(open)
            && let Some(end) = rest.find(close)
            && is_code(&rest[..end])
        {
            t = rest[end + close.len()..]
                .trim_start_matches([' ', '-', ':'])
                .to_string();
        }
    }
    if strip_prefix
        && let Some(pos) = t.find([':', '-', '|'])
        && is_code(&t[..pos])
        && t[pos + 1..].starts_with(' ')
    {
        t = t[pos + 1..].trim().to_string();
    }
    let mut t = crate::library::cut_quality_tags(&t).trim().to_string();
    let mut year = None;
    // Trailing tags, repeatedly: "(2001)", "[2001]", "(NL)", "(US)".
    loop {
        let trimmed = t.trim_end();
        let Some(last) = trimmed.chars().last() else {
            break;
        };
        let open = match last {
            ')' => '(',
            ']' => '[',
            _ => break,
        };
        let Some(start) = trimmed.rfind(open) else {
            break;
        };
        let inner = &trimmed[start + 1..trimmed.len() - 1];
        if inner.len() == 4 && year_at(inner).is_some() {
            year = year.or(year_at(inner));
        } else if !(inner.len() <= 4 && inner.chars().all(|c| c.is_ascii_uppercase())) {
            break;
        }
        t = trimmed[..start].trim_end().to_string();
    }
    let t = crate::library::cut_quality_tags(&t).trim().to_string();
    (t, year)
}

/// Other forms of a title to try when the title itself isn't found: without a
/// trailing "(…)" (also unclosed: "(NL en ENG Gesproken"), without a trailing
/// year ("Fauda - 2015", "Medisch Centrum West 2024"), and each side of " / ".
/// A year cut off the end is returned with it.
pub fn variants(title: &str) -> Vec<(String, Option<i16>)> {
    let mut out: Vec<(String, Option<i16>)> = Vec::new();
    let mut push = |t: &str, y: Option<i16>| {
        let t = t.trim().trim_end_matches([' ', '-', ':', ',']).trim();
        if !norm(t).is_empty()
            && norm(t) != norm(title)
            && !out.iter().any(|(o, _)| norm(o) == norm(t))
        {
            out.push((t.to_string(), y));
        }
    };
    if let Some(i) = title.rfind('(')
        && i > 0
    {
        push(&title[..i], None);
    }
    let words: Vec<&str> = title.split_whitespace().collect();
    if words.len() >= 2
        && let Some(last) = words.last()
        && last.len() == 4
        && let Some(y) = year_at(last)
    {
        let rest = words[..words.len() - 1].join(" ");
        push(&rest, Some(y));
    }
    if title.contains(" / ") {
        for part in title.split(" / ") {
            push(part, None);
        }
    }
    out
}

/// Riskier forms, only tried with the provider's own year: each side of a
/// colon ("Star Wars: Andor" → "Andor", "Mythic Quest: Raven's Banquet" →
/// "Mythic Quest") and with or without a leading "The".
pub fn year_variants(title: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |t: &str| {
        let t = t.trim();
        if norm(t).len() >= 3 && norm(t) != norm(title) && !out.iter().any(|o| norm(o) == norm(t)) {
            out.push(t.to_string());
        }
    };
    if let Some((a, b)) = title.split_once(':') {
        push(a);
        push(b);
    }
    match title
        .strip_prefix("The ")
        .or_else(|| title.strip_prefix("the "))
    {
        Some(rest) => push(rest),
        None => push(&format!("The {title}")),
    }
    out
}

/// A provider date: 2001-10-16, 2001/10/16, 16-10-2001 or 16/10/2001 (also with a
/// time after it). None when it isn't a full date.
pub fn parse_date(s: &str) -> Option<Date> {
    let d: String = s.trim().chars().take(10).collect();
    let parts: Vec<&str> = d.split(['-', '/', '.']).collect();
    let [a, b, c] = parts.as_slice() else {
        return None;
    };
    let num = |x: &str| x.parse::<i16>().ok();
    let (y, m, day) = if a.len() == 4 {
        (num(a)?, num(b)?, num(c)?)
    } else if c.len() == 4 {
        (num(c)?, num(b)?, num(a)?)
    } else {
        return None;
    };
    if !(1900..=2100).contains(&y) {
        return None;
    }
    Date::new(y, i8::try_from(m).ok()?, i8::try_from(day).ok()?).ok()
}

/// The first 4-digit year (1900-2100) anywhere in the text.
fn any_year(s: &str) -> Option<i16> {
    let b = s.as_bytes();
    (0..b.len().saturating_sub(3)).find_map(|i| {
        let edge_ok = (i == 0 || !b[i - 1].is_ascii_digit())
            && (i + 4 == b.len() || !b[i + 4].is_ascii_digit());
        let w = s.get(i..i + 4)?;
        if edge_ok && w.bytes().all(|c| c.is_ascii_digit()) {
            year_at(w)
        } else {
            None
        }
    })
}

/// What to look for: cleaned title plus the provider's date or year (the
/// release date wins over a year in the title). None when no title is left.
pub fn wanted(name: &str, release_date: Option<&str>) -> Option<Wanted> {
    let (title, title_year) = clean_title(name);
    let n = norm(&title);
    if n.is_empty() {
        return None;
    }
    let rd = release_date.map(str::trim).unwrap_or("");
    let date = parse_date(rd);
    let year = date
        .map(|d| d.year())
        .or_else(|| any_year(rd))
        .or(title_year);
    let provider_year = date.map(|d| d.year()).or_else(|| any_year(rd));
    let prefixed = Some(clean(name, false).0).filter(|p| norm(p) != n);
    Some(Wanted {
        title,
        norm: n,
        year,
        date,
        year_from_title: provider_year.is_none() && year.is_some(),
        prefixed,
    })
}

fn same_name(w: &Wanted, c: &Candidate) -> bool {
    norm(&c.name) == w.norm || norm(&c.original_name) == w.norm
}

/// Route 1: results of a search filtered on the start year.
pub fn pick_dated(w: &Wanted, results: &[Candidate]) -> Outcome {
    let exact: Vec<&Candidate> = results
        .iter()
        .filter(|c| same_name(w, c) && c.first_air_date.map(|d| d.year()) == w.year)
        .collect();
    if let Some(date) = w.date {
        let on_date: Vec<&&Candidate> = exact
            .iter()
            .filter(|c| {
                c.first_air_date
                    .and_then(|d| d.until(date).ok())
                    .is_some_and(|span| span.get_days().abs() <= 1)
            })
            .collect();
        if on_date.len() == 1 {
            return matched(on_date[0], SRC_SEARCH);
        }
    }
    match exact.len() {
        0 => Outcome::NotFound,
        1 => matched(exact[0], SRC_SEARCH),
        n => Outcome::Ambiguous(n),
    }
}

/// Route 2: results of a search without a year.
pub fn pick_title_only(w: &Wanted, results: &[Candidate]) -> Outcome {
    let exact: Vec<&Candidate> = results.iter().filter(|c| same_name(w, c)).collect();
    match exact.len() {
        0 => Outcome::NotFound,
        1 => matched(exact[0], SRC_TITLE),
        n => Outcome::Ambiguous(n),
    }
}

fn matched(c: &Candidate, source: &'static str) -> Outcome {
    Outcome::Matched {
        tmdb_id: c.id,
        source,
        tmdb_name: c.name.clone(),
        tmdb_date: c.first_air_date.map(|d| d.to_string()).unwrap_or_default(),
    }
}

fn candidates(v: &Value) -> Vec<Candidate> {
    v.get("results")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    Some(Candidate {
                        id: r.get("id")?.as_i64()?,
                        name: r.get("name").map(as_text).unwrap_or_default(),
                        original_name: r.get("original_name").map(as_text).unwrap_or_default(),
                        first_air_date: r
                            .get("first_air_date")
                            .map(as_text)
                            .and_then(|d| d.get(..10).and_then(|d| d.parse().ok())),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One search with one title (route 1 with a year, route 2 without).
async fn find_once(
    client: &Client,
    base: &str,
    key: &str,
    w: &Wanted,
    title_only: bool,
) -> Result<Outcome, String> {
    if let Some(year) = w.year {
        let y = year.to_string();
        let v = tmdb::search(
            client,
            base,
            key,
            "tv",
            &w.title,
            &[("first_air_date_year", &y)],
            1,
        )
        .await?;
        return Ok(pick_dated(w, &candidates(&v)));
    }
    if !title_only {
        return Ok(Outcome::NoYear);
    }
    // Same-name shows from other years can be on page 2 of a popular title.
    let v = tmdb::search(client, base, key, "tv", &w.title, &[], 1).await?;
    let mut all = candidates(&v);
    if v.get("total_pages").and_then(Value::as_i64).unwrap_or(1) > 1 {
        let v2 = tmdb::search(client, base, key, "tv", &w.title, &[], 2).await?;
        all.extend(candidates(&v2));
    }
    Ok(pick_title_only(w, &all))
}

/// Search TMDB for one series by the rules above. Only when nothing is found:
/// the title's other forms (see `variants`), and, if the year came only from the
/// title (maybe a season), the title-only route.
pub async fn find_series(
    client: &Client,
    base: &str,
    key: &str,
    w: &Wanted,
    title_only: bool,
) -> Result<Outcome, String> {
    let first = find_once(client, base, key, w, title_only).await?;
    if first != Outcome::NotFound {
        return Ok(first);
    }
    let mut forms: Vec<Wanted> = Vec::new();
    if let Some(p) = &w.prefixed {
        forms.push(w.with_title(p, None));
    }
    forms.extend(
        variants(&w.title)
            .into_iter()
            .map(|(t, y)| w.with_title(&t, y)),
    );
    if w.year.is_some() && !w.year_from_title {
        forms.extend(
            year_variants(&w.title)
                .into_iter()
                .map(|t| w.with_title(&t, None)),
        );
    }
    for f in &forms {
        let o = find_once(client, base, key, f, title_only).await?;
        if o != Outcome::NotFound {
            return Ok(o);
        }
    }
    if title_only && w.year_from_title {
        for f in std::iter::once(w).chain(forms.iter()) {
            let no_year = Wanted {
                year: None,
                date: None,
                ..f.clone()
            };
            let o = find_once(client, base, key, &no_year, true).await?;
            if o != Outcome::NotFound {
                return Ok(o);
            }
        }
    }
    Ok(Outcome::NotFound)
}

// ------------------------------------------------------------------ database

/// Which series were searched, so each is searched once. Its own table, made
/// at start-up and not by a migration: a version without this feature then
/// still opens the database.
pub async fn ensure_table(db: &sqlx::SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tmdb_search_checked (
            kind TEXT NOT NULL,
            item_id INTEGER NOT NULL,
            checked_at INTEGER NOT NULL,
            outcome TEXT NOT NULL,
            PRIMARY KEY (kind, item_id)
        )",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Matching mode from the settings; title + year, or unique title, by default.
pub async fn mode(db: &sqlx::SqlitePool) -> String {
    match crate::settings::get(db, crate::settings::TMDB_SEARCH).await {
        Ok(Some(m)) if [MODE_OFF, MODE_YEAR, MODE_YEAR_TITLE].contains(&m.as_str()) => m,
        _ => MODE_YEAR_TITLE.into(),
    }
}

#[derive(Debug, Clone)]
pub struct Todo {
    pub id: i64,
    pub name: String,
    pub release_date: Option<String>,
}

/// Series without a TMDB id; `unchecked` leaves out the ones already searched.
pub async fn todo_series(db: &sqlx::SqlitePool, unchecked: bool) -> anyhow::Result<Vec<Todo>> {
    let filter = if unchecked {
        "AND NOT EXISTS (SELECT 1 FROM tmdb_search_checked c WHERE c.kind = 'series' AND c.item_id = s.series_id)"
    } else {
        ""
    };
    let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.series_id, s.name, s.release_date FROM series s
         WHERE (s.tmdb_id IS NULL OR s.tmdb_id = '') {filter}
         ORDER BY EXISTS (SELECT 1 FROM library_series l WHERE l.series_id = s.series_id) DESC, s.added DESC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, release_date)| Todo {
            id,
            name,
            release_date,
        })
        .collect())
}

/// Search one series. Ok(None) when there is no usable title.
pub async fn search_one(
    client: &Client,
    base: &str,
    key: &str,
    t: &Todo,
    title_only: bool,
) -> Result<Option<(Wanted, Outcome)>, String> {
    let Some(w) = wanted(&t.name, t.release_date.as_deref()) else {
        return Ok(None);
    };
    let o = find_series(client, base, key, &w, title_only).await?;
    Ok(Some((w, o)))
}

fn outcome_label(o: Option<&Outcome>) -> &'static str {
    match o {
        Some(Outcome::Matched { source, .. }) => source,
        Some(Outcome::Ambiguous(_)) => "ambiguous",
        Some(Outcome::NotFound) => "not_found",
        Some(Outcome::NoYear) => "no_year",
        None => "no_title",
    }
}

/// Store a search result: the id (only if the series still has none: a
/// provider or Jellyfin id may have arrived meanwhile) and that it was searched.
pub async fn store(db: &sqlx::SqlitePool, id: i64, o: Option<&Outcome>) -> anyhow::Result<bool> {
    // Write first: a transaction that reads before it writes fails at once
    // ("database is locked") when another write happened in between.
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO tmdb_search_checked (kind, item_id, checked_at, outcome) VALUES ('series', ?, ?, ?)
         ON CONFLICT (kind, item_id) DO UPDATE SET checked_at = excluded.checked_at, outcome = excluded.outcome",
    )
    .bind(id)
    .bind(crate::catalog::now_secs())
    .bind(outcome_label(o))
    .execute(&mut *tx)
    .await?;
    let mut set = false;
    if let Some(Outcome::Matched {
        tmdb_id, source, ..
    }) = o
    {
        // Only if the series still has no id: a provider or Jellyfin id may
        // have arrived meanwhile, and those win.
        set = sqlx::query(
            "UPDATE series SET tmdb_id = ?, tmdb_source = ? WHERE series_id = ? AND (tmdb_id IS NULL OR tmdb_id = '')",
        )
        .bind(tmdb_id.to_string())
        .bind(source)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
    }
    tx.commit().await?;
    Ok(set)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct RunCounts {
    pub total: usize,
    pub by_date_or_year: usize,
    pub by_title: usize,
    pub ambiguous: usize,
    pub not_found: usize,
    pub no_year: usize,
    pub no_title: usize,
    pub errors: usize,
}

impl RunCounts {
    fn add(&mut self, r: &Result<Option<(Wanted, Outcome)>, String>) {
        match r {
            Ok(Some((_, Outcome::Matched { source, .. }))) if *source == SRC_TITLE => {
                self.by_title += 1
            }
            Ok(Some((_, Outcome::Matched { .. }))) => self.by_date_or_year += 1,
            Ok(Some((_, Outcome::Ambiguous(_)))) => self.ambiguous += 1,
            Ok(Some((_, Outcome::NotFound))) => self.not_found += 1,
            Ok(Some((_, Outcome::NoYear))) => self.no_year += 1,
            Ok(None) => self.no_title += 1,
            Err(_) => self.errors += 1,
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "TMDB search: {} series, {} matched by title + date/year, {} by unique title, {} ambiguous, {} not found{}{}{}",
            self.total,
            self.by_date_or_year,
            self.by_title,
            self.ambiguous,
            self.not_found,
            if self.no_year > 0 {
                format!(
                    ", {} without a year (title-only matching off)",
                    self.no_year
                )
            } else {
                String::new()
            },
            if self.no_title > 0 {
                format!(", {} without a usable title", self.no_title)
            } else {
                String::new()
            },
            if self.errors > 0 {
                format!(", {} failed (retried next run)", self.errors)
            } else {
                String::new()
            },
        )
    }
}

/// Search every series without an id, 8 at a time (TMDB requests are capped
/// app-wide in tmdb.rs). `store_results` false: only count (dry run). `on_each`
/// sees every result, e.g. for a report. Stops after 20 failures in a row.
pub async fn run_series<F>(
    db: &sqlx::SqlitePool,
    client: &Client,
    key: &str,
    title_only: bool,
    items: Vec<Todo>,
    store_results: bool,
    mut on_each: F,
) -> anyhow::Result<RunCounts>
where
    F: FnMut(&Todo, &Result<Option<(Wanted, Outcome)>, String>),
{
    let base = crate::integrations::tmdb_base();
    let mut counts = RunCounts {
        total: items.len(),
        ..Default::default()
    };
    let mut queue = items.into_iter();
    let mut running = tokio::task::JoinSet::new();
    let mut fails_in_a_row = 0usize;
    loop {
        while running.len() < crate::enrich::TMDB_PARALLEL {
            let Some(t) = queue.next() else { break };
            let (client, base, key) = (client.clone(), base.clone(), key.to_string());
            running.spawn(async move {
                let r = search_one(&client, &base, &key, &t, title_only).await;
                (t, r)
            });
        }
        let Some(done) = running.join_next().await else {
            break;
        };
        let (t, r) = done?;
        counts.add(&r);
        on_each(&t, &r);
        match &r {
            Ok(found) => {
                fails_in_a_row = 0;
                if store_results {
                    store(db, t.id, found.as_ref().map(|(_, o)| o)).await?;
                }
            }
            Err(e) => {
                fails_in_a_row += 1;
                if e.contains("refused the API key") || fails_in_a_row >= 20 {
                    running.abort_all();
                    anyhow::bail!("TMDB search stopped: {e}");
                }
            }
        }
    }
    Ok(counts)
}

/// Clear the ids set by "unique title" matching (and what TMDB filled in for
/// them). They stay marked as searched, so they are not matched by title again.
pub async fn clear_title_ids(db: &sqlx::SqlitePool) -> anyhow::Result<u64> {
    let ids: Vec<i64> = sqlx::query_scalar("SELECT series_id FROM series WHERE tmdb_source = ?")
        .bind(SRC_TITLE)
        .fetch_all(db)
        .await?;
    let mut tx = db.begin().await?;
    for id in &ids {
        crate::enrich::clear_tmdb_details(&mut tx, crate::catalog::Kind::Series, *id, false)
            .await?;
        sqlx::query("UPDATE series SET tmdb_id = NULL, tmdb_source = NULL WHERE series_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(ids.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: i64, name: &str, date: &str) -> Candidate {
        Candidate {
            id,
            name: name.into(),
            original_name: name.into(),
            first_air_date: date.parse().ok(),
        }
    }

    #[test]
    fn cleans_titles() {
        assert_eq!(clean_title("Smallville"), ("Smallville".into(), None));
        assert_eq!(
            clean_title("NL: De Luizenmoeder"),
            ("De Luizenmoeder".into(), None)
        );
        assert_eq!(
            clean_title("|NL| Flikken Maastricht (2007)"),
            ("Flikken Maastricht".into(), Some(2007))
        );
        assert_eq!(
            clean_title("[EN] The Office (US) (2005)"),
            ("The Office".into(), Some(2005))
        );
        assert_eq!(
            clean_title("Doctor Who (2005) 4K"),
            ("Doctor Who".into(), Some(2005))
        );
        // Not a prefix: a real title with a dash or colon.
        assert_eq!(
            clean_title("Star Trek: Picard"),
            ("Star Trek: Picard".into(), None)
        );
        assert_eq!(clean_title("X-Men '97"), ("X-Men '97".into(), None));
        // Only country/language codes are prefixes.
        assert_eq!(clean_title("NCIS: New York").0, "NCIS: New York");
        assert_eq!(
            clean_title("LOL: Last One Laughing UK").0,
            "LOL: Last One Laughing UK"
        );
        assert_eq!(clean_title("010: De Mensen").0, "010: De Mensen");
        assert_eq!(clean_title("YOU - 2018").0, "YOU - 2018");
        assert_eq!(clean_title("ENG - Industry").0, "Industry");
        assert_eq!(norm("Grey's Anatomy"), "greys anatomy");
        assert_eq!(norm("NCIS: Hawai'i"), norm("NCIS: Hawaiʻi"));
        assert_eq!(
            wanted("IT: Welcome to Derry", Some("2025"))
                .unwrap()
                .prefixed
                .as_deref(),
            Some("IT: Welcome to Derry")
        );
        assert_eq!(wanted("Smallville", None).unwrap().prefixed, None);
        assert_eq!(
            year_variants("Star Wars: Andor"),
            vec!["Star Wars", "Andor", "The Star Wars: Andor"]
        );
        assert_eq!(
            year_variants("Emperor of Ocean Park"),
            vec!["The Emperor of Ocean Park"]
        );
        assert_eq!(year_variants("The Morning Show"), vec!["Morning Show"]);
        assert_eq!(norm("Law & Order"), "law and order");
    }

    #[test]
    fn date_and_year_routes() {
        let w = wanted("Smallville", Some("2001-10-16")).unwrap();
        assert_eq!(w.year, Some(2001));
        assert_eq!(
            pick_dated(
                &w,
                &[
                    c(4604, "Smallville", "2001-10-16"),
                    c(1, "Smallville Legends", "2001-01-01")
                ]
            ),
            matched(&c(4604, "Smallville", "2001-10-16"), SRC_SEARCH)
        );
        // Remakes: the year picks the right one.
        let bsg = [
            c(501, "Battlestar Galactica", "1978-09-17"),
            c(1972, "Battlestar Galactica", "2004-10-18"),
        ];
        let w = wanted("Battlestar Galactica", Some("2004")).unwrap();
        assert!(matches!(
            pick_dated(&w, &bsg),
            Outcome::Matched { tmdb_id: 1972, .. }
        ));
        // Two shows with that name in the same year: only the exact date decides.
        let two = [
            c(10, "The Bridge", "2013-07-10"),
            c(11, "The Bridge", "2013-09-21"),
        ];
        let w = wanted("The Bridge", Some("2013")).unwrap();
        assert_eq!(pick_dated(&w, &two), Outcome::Ambiguous(2));
        let w = wanted("The Bridge", Some("2013-09-22")).unwrap();
        assert!(matches!(
            pick_dated(&w, &two),
            Outcome::Matched { tmdb_id: 11, .. }
        ));
        // Different year: nothing, never a guess.
        let w = wanted("Battlestar Galactica", Some("1999")).unwrap();
        assert_eq!(pick_dated(&w, &bsg), Outcome::NotFound);
        // A similar name is not the same name.
        let w = wanted("Smallville", Some("2001")).unwrap();
        assert_eq!(
            pick_dated(&w, &[c(9, "Smallville Chronicles", "2001-01-01")]),
            Outcome::NotFound
        );
        // Day-month-year dates (seen at providers), and a bare year.
        assert_eq!(parse_date("01-03-2022"), "2022-03-01".parse().ok());
        assert_eq!(parse_date("16/10/2001"), "2001-10-16".parse().ok());
        assert_eq!(parse_date("2001-10-16 00:00:00"), "2001-10-16".parse().ok());
        assert_eq!(parse_date("2001"), None);
        assert_eq!(
            wanted("F1 Talks", Some("01-03-2022")).unwrap().year,
            Some(2022)
        );
        assert_eq!(wanted("X", Some("Released 2019")).unwrap().year, Some(2019));
        assert_eq!(wanted("X", Some("12345")).unwrap().year, None);
        // Year from the title when the provider has no date.
        let w = wanted("Doctor Who (2005)", None).unwrap();
        assert_eq!(w.year, Some(2005));
    }

    #[test]
    fn title_variants() {
        let v = |t: &str| variants(t);
        assert_eq!(v("Fauda - 2015"), vec![("Fauda".to_string(), Some(2015))]);
        assert_eq!(v("YOU - 2018"), vec![("YOU".to_string(), Some(2018))]);
        assert_eq!(
            v("Medisch Centrum West 2024"),
            vec![("Medisch Centrum West".to_string(), Some(2024))]
        );
        assert_eq!(
            v("Puffin Rock (NL en ENG Gesproken"),
            vec![("Puffin Rock".to_string(), None)]
        );
        assert_eq!(
            v("Mira, Royal Detective (NL Gesproken)"),
            vec![("Mira, Royal Detective".to_string(), None)]
        );
        assert_eq!(
            v("Entrevias / Wrong Side of the Tracks (2022-2023)"),
            vec![
                ("Entrevias / Wrong Side of the Tracks".to_string(), None),
                ("Entrevias".to_string(), None),
                ("Wrong Side of the Tracks (2022-2023)".to_string(), None),
            ]
        );
        assert!(v("1899").is_empty());
        assert!(v("Smallville").is_empty());
        // The provider's year wins over one cut off the title.
        let w = wanted("Medisch Centrum West 2024", Some("1988-02-09")).unwrap();
        let f = w.with_title("Medisch Centrum West", Some(2024));
        assert_eq!(f.year, Some(1988));
        assert!(!f.year_from_title);
        // A year only from the title may be a season's.
        assert!(
            wanted("Temptation Island Benelux (2026)", None)
                .unwrap()
                .year_from_title
        );
    }

    #[test]
    fn title_only_route() {
        let w = wanted("Smallville", None).unwrap();
        assert_eq!(w.year, None);
        assert!(matches!(
            pick_title_only(
                &w,
                &[
                    c(4604, "Smallville", "2001-10-16"),
                    c(1, "Smallville High", "")
                ]
            ),
            Outcome::Matched {
                tmdb_id: 4604,
                source: SRC_TITLE,
                ..
            }
        ));
        let w = wanted("The Office", None).unwrap();
        assert_eq!(
            pick_title_only(
                &w,
                &[
                    c(2316, "The Office", "2005-03-24"),
                    c(2996, "The Office", "2001-07-09")
                ]
            ),
            Outcome::Ambiguous(2)
        );
    }
}
