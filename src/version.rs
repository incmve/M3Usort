//! Version info and the update check.
//!
//! A `:beta` image (channel baked in by CI) instead asks for the newest
//! successful build of the beta branch and reports a different commit.
//!
//! The update check asks GitHub for releases of this repo tagged `vX.Y.Z` (e.g.
//! `v1.0.0`) and ignores other tags. It only reports; it never updates anything. Unauthenticated GitHub API
//! calls are limited to 60 per hour per IP, so it checks once at start (after a
//! short delay) and then every 12 hours. Disable with M3USORT_UPDATE_CHECK=false.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Git commit, baked in at build time by CI (`M3USORT_GIT_SHA`), "dev" otherwise.
pub const COMMIT: &str = match option_env!("M3USORT_GIT_SHA") {
    Some(s) => s,
    None => "dev",
};

/// Image channel, baked in by CI (`M3USORT_CHANNEL`): "beta" or "alpha" for
/// those test images (built from the branch of that name), "latest" otherwise
/// (also for local builds).
pub const CHANNEL: &str = match option_env!("M3USORT_CHANNEL") {
    Some(s) => s,
    None => "latest",
};

/// A test image (beta or alpha): it follows its branch's builds, not releases.
pub fn is_beta() -> bool {
    test_channel().is_some()
}

/// "beta" or "alpha" for a test image.
pub fn test_channel() -> Option<&'static str> {
    ["beta", "alpha"]
        .into_iter()
        .find(|c| CHANNEL.eq_ignore_ascii_case(c))
}

/// Newest successful CI run of the image's branch: its image is on the registries.
fn runs_url(branch: &str) -> String {
    format!(
        "https://api.github.com/repos/incmve/M3Usort/actions/runs?branch={branch}&status=success&per_page=1"
    )
}

/// The changelog as it is on that branch (what the new build brings).
fn changelog_url(branch: &str) -> String {
    format!("https://github.com/incmve/M3Usort/blob/{branch}/CHANGELOG.md")
}

const RELEASES_URL: &str = "https://api.github.com/repos/incmve/M3Usort/releases?per_page=30";
const TAG_PREFIX: &str = "v";
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

pub fn short_commit() -> &'static str {
    &COMMIT[..COMMIT.len().min(7)]
}

pub fn version_line() -> String {
    if let Some(ch) = test_channel() {
        format!("m3usort {VERSION} {ch} ({})", short_commit())
    } else {
        format!("m3usort {VERSION} ({})", short_commit())
    }
}

#[derive(Clone, Default, Serialize)]
pub struct UpdateStatus {
    pub enabled: bool,
    /// Beta image: `latest` is a short commit, `release_url` the beta changelog.
    pub beta: bool,
    /// "beta", "alpha" or "" (releases).
    pub channel: String,
    pub latest: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub checked_at: Option<String>,
    pub error: Option<String>,
}

pub type SharedStatus = Arc<RwLock<UpdateStatus>>;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
}

pub fn enabled_from_env() -> bool {
    !matches!(
        std::env::var("M3USORT_UPDATE_CHECK")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "false" | "0" | "no" | "off"
    )
}

/// Start the background check. Returns the shared status the web layer reads.
pub fn spawn_checker() -> SharedStatus {
    let enabled = enabled_from_env();
    let status: SharedStatus = Arc::new(RwLock::new(UpdateStatus {
        enabled,
        beta: is_beta(),
        channel: test_channel().unwrap_or_default().to_string(),
        ..Default::default()
    }));
    if !enabled {
        info!("update check disabled (M3USORT_UPDATE_CHECK=false)");
        return status;
    }
    let st = status.clone();
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            run_check(&st).await;
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
    status
}

/// One check against GitHub; the result goes into `status`.
async fn run_check(status: &SharedStatus) {
    if is_beta() {
        return run_beta_check(status).await;
    }
    let result = check_once().await;
    let mut s = status.write().await;
    s.checked_at = Some(now_utc());
    match result {
        Ok(found) => {
            s.error = None;
            let current = semver::Version::parse(VERSION).expect("Cargo version is semver");
            match found {
                Some((v, url)) => {
                    s.update_available = v > current;
                    if s.update_available {
                        info!("update available: {VERSION} -> {v} ({url})");
                    } else {
                        debug!("up to date ({VERSION}, latest release {v})");
                    }
                    s.latest = Some(v.to_string());
                    s.release_url = Some(url);
                }
                None => debug!("no releases published yet"),
            }
        }
        Err(e) => {
            warn!("update check failed: {e:#}");
            s.error = Some(format!("{e:#}"));
        }
    }
}

#[derive(Deserialize)]
struct Runs {
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    head_sha: String,
}

/// Beta: is there a newer beta image than the commit we run?
async fn run_beta_check(status: &SharedStatus) {
    let result = async {
        let runs: Runs = github_client()?
            .get(runs_url(test_channel().unwrap_or("beta")))
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        anyhow::Ok(runs.workflow_runs.into_iter().next().map(|r| r.head_sha))
    }
    .await;
    let mut s = status.write().await;
    s.checked_at = Some(now_utc());
    match result {
        Ok(Some(sha)) => {
            s.error = None;
            // A local build ("dev") can't be compared.
            s.update_available = COMMIT != "dev" && !sha.eq_ignore_ascii_case(COMMIT);
            if s.update_available {
                info!(
                    "new {} build available: {} -> {}",
                    test_channel().unwrap_or("beta"),
                    short_commit(),
                    &sha[..7.min(sha.len())]
                );
            }
            s.release_url = Some(changelog_url(test_channel().unwrap_or("beta")));
            s.latest = Some(sha.chars().take(7).collect());
        }
        Ok(None) => debug!(
            "no successful {} build found",
            test_channel().unwrap_or("beta")
        ),
        Err(e) => {
            warn!(
                "{} update check failed: {e:#}",
                test_channel().unwrap_or("beta")
            );
            s.error = Some(format!("{e:#}"));
        }
    }
}

fn github_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        // GitHub's API rejects requests without a User-Agent.
        .user_agent(format!("m3usort/{VERSION}"))
        .build()?)
}

/// Least time between two checks started from the page (anyone can click; this
/// keeps far below GitHub's 60 calls per hour).
const MANUAL_COOLDOWN_SECS: i64 = 60;

/// "Check now" from the footer. Within a minute of the last one it returns the
/// stored result without asking GitHub again.
pub async fn check_now(status: &SharedStatus) -> UpdateStatus {
    static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(i64::MIN / 2);
    use std::sync::atomic::Ordering::SeqCst;
    if !status.read().await.enabled {
        return status.read().await.clone();
    }
    let _one = BUSY.lock().await;
    let now = jiff::Timestamp::now().as_second();
    if now - LAST.load(SeqCst) >= MANUAL_COOLDOWN_SECS {
        LAST.store(now, SeqCst);
        run_check(status).await;
    }
    status.read().await.clone()
}

async fn check_once() -> anyhow::Result<Option<(semver::Version, String)>> {
    let client = github_client()?;
    let releases: Vec<Release> = client
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let current = semver::Version::parse(VERSION)?;
    Ok(pick_latest(&releases, !current.pre.is_empty()))
}

/// Highest `vX.Y.Z` release. Pre-releases only count if we run one ourselves.
fn pick_latest(releases: &[Release], include_pre: bool) -> Option<(semver::Version, String)> {
    releases
        .iter()
        .filter(|r| !r.draft && (include_pre || !r.prerelease))
        .filter_map(|r| {
            let v = semver::Version::parse(r.tag_name.strip_prefix(TAG_PREFIX)?).ok()?;
            Some((v, r.html_url.clone()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
}

fn now_utc() -> String {
    // RFC 3339 without pulling in a date crate.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let (h, m, s) = ((secs % 86_400) / 3600, (secs % 3600) / 60, secs % 60);
    // Civil-from-days (Howard Hinnant), valid for all dates after 1970.
    let z = days as i64 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if mo <= 2 { 1 } else { 0 };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(tag: &str, pre: bool) -> Release {
        Release {
            tag_name: tag.into(),
            html_url: format!("https://example/{tag}"),
            draft: false,
            prerelease: pre,
        }
    }

    #[test]
    fn picks_highest_release_only() {
        let r = vec![
            rel("v0.2.0", false),
            rel("v0.10.0", false), // semver, not string order
            rel("v0.11.0-beta.1", true),
            rel("Stable", false),       // other tags: ignored
            rel("python-final", false), // not a version
        ];
        assert_eq!(pick_latest(&r, false).unwrap().0.to_string(), "0.10.0");
        assert_eq!(
            pick_latest(&r, true).unwrap().0.to_string(),
            "0.11.0-beta.1"
        );
        assert!(pick_latest(&[rel("rust-v1.0.0", false)], false).is_none());
    }

    #[test]
    fn date_format() {
        let s = now_utc();
        assert_eq!(s.len(), 20);
        assert!(s.starts_with("20") && s.ends_with('Z'));
    }
}
