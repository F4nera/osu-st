use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::mirror_health::{self, Outcome};
use crate::osu_api_queue::{self as queue, Work};

const API_BASE: &str = "https://osu.ppy.sh/api/v2";
/// Pins the modern score shape (`mods` as objects, `great`/`ok`/`meh`
/// statistics, `classic_total_score`). Without it the API answers in its old
/// shape, which has nullable statistics that break deserialization.
const API_VERSION: &str = "20240529";
// Public osu! mirrors can serve the archive without an osu.ppy.sh web session.
// OAuth client credentials are sufficient for metadata, but not for osu.ppy.sh/d.
const DEFAULT_DOWNLOAD_TEMPLATE: &str = "https://mirror.hinamizawa.ai/api/v1/hinai/d/{id}{novideo}";
const DOWNLOAD_LIMIT: u64 = 200 * 1024 * 1024;
const DIRECT_PAGE_SIZE: usize = 50;

#[derive(Debug, Clone)]
pub struct OnlineBeatmap {
    pub version: String,
    pub mode: i64,
    pub stars: f64,
    pub cs: f64,
    pub od: f64,
    pub ar: f64,
    pub hp: f64,
}

#[derive(Debug, Clone)]
pub struct OnlineSet {
    pub id: i64,
    pub artist: String,
    pub title: String,
    pub creator: String,
    pub status: String,
    pub last_updated: String,
    pub has_video: bool,
    pub beatmaps: Vec<OnlineBeatmap>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

#[derive(Debug)]
struct CachedToken {
    client_id: String,
    access_token: String,
    expires_at: Instant,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct SearchResponse {
    beatmapsets: Vec<SetResponse>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct SetResponse {
    id: i64,
    artist: String,
    title: String,
    creator: String,
    status: String,
    last_updated: String,
    video: bool,
    beatmaps: Vec<BeatmapResponse>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct BeatmapResponse {
    id: i64,
    version: String,
    mode_int: Option<i64>,
    mode: Option<String>,
    difficulty_rating: Option<f64>,
    cs: Option<f64>,
    accuracy: Option<f64>,
    ar: Option<f64>,
    drain: Option<f64>,
}

static TOKEN: OnceLock<Mutex<Option<CachedToken>>> = OnceLock::new();
static TOKEN_REFRESH: Mutex<()> = Mutex::new(());
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
static DOWNLOAD_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
static SET_CACHE: OnceLock<Mutex<HashMap<i64, (Instant, OnlineSet)>>> = OnceLock::new();

fn credentials() -> Result<(String, String)> {
    let client_id = std::env::var("OSU_API_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("OSU_API_CLIENT_ID is not configured"))?;
    let client_secret = std::env::var("OSU_API_CLIENT_SECRET")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("OSU_API_CLIENT_SECRET is not configured"))?;
    Ok((client_id, client_secret))
}

pub fn is_configured() -> bool {
    credentials().is_ok()
}

/// Shared agent: `ureq` keeps a per-host connection pool inside it, which
/// matters for the leaderboards that issue dozens of small API requests.
fn agent() -> ureq::Agent {
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout_read(Duration::from_secs(30))
                .timeout_write(Duration::from_secs(15))
                .max_idle_connections_per_host(queue::CONCURRENCY)
                .redirects(0)
                .build()
        })
        .clone()
}

/// Downloads can be much larger than API responses, so they use their own
/// connection pool and read timeout instead of slowing down metadata calls.
fn download_agent() -> ureq::Agent {
    DOWNLOAD_AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout_read(Duration::from_secs(120))
                .timeout_write(Duration::from_secs(30))
                .redirects(0)
                .build()
        })
        .clone()
}

fn response_error(error: ureq::Error, action: &str) -> anyhow::Error {
    match error {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            let body = body.trim();
            let detail = if body.is_empty() {
                String::new()
            } else {
                format!(": {}", body.chars().take(300).collect::<String>())
            };
            anyhow!("{action} returned HTTP {code}{detail}")
        }
        other => anyhow!("{action} failed: {other}"),
    }
}

fn cached_token(client_id: &str) -> Result<Option<String>> {
    let cache = TOKEN.get_or_init(|| Mutex::new(None));
    let cached = cache
        .lock()
        .map_err(|_| anyhow!("osu! API token cache is unavailable"))?
        .as_ref()
        .filter(|token| token.client_id == client_id && token.expires_at > Instant::now())
        .map(|token| token.access_token.clone());
    Ok(cached)
}

fn access_token(work: &Work<'_>) -> Result<String> {
    let (client_id, client_secret) = credentials()?;
    loop {
        work.check()?;
        if let Some(token) = cached_token(&client_id)? {
            return Ok(token);
        }
        match TOKEN_REFRESH.try_lock() {
            Ok(_refresh) => {
                if let Some(token) = cached_token(&client_id)? {
                    return Ok(token);
                }
                return refresh_token(client_id, client_secret, work);
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                bail!("osu! API token refresh is unavailable");
            }
        }
    }
}

fn refresh_token(client_id: String, client_secret: String, work: &Work<'_>) -> Result<String> {
    let id = client_id
        .parse::<i64>()
        .context("OSU_API_CLIENT_ID must be the numeric OAuth client ID")?;
    let _permit = queue::acquire(work)?;
    let response = agent()
        .post("https://osu.ppy.sh/oauth/token")
        .set("Accept", "application/json")
        .timeout(work.timeout())
        .send_json(serde_json::json!({
            "client_id": id,
            "client_secret": client_secret,
            "grant_type": "client_credentials",
            "scope": "public"
        }))
        .map_err(|error| {
            if let ureq::Error::Status(429, response) = &error {
                queue::cool_down(retry_after(response).unwrap_or(Duration::from_secs(2)));
            }
            response_error(error, "osu! OAuth")
        })?;
    let token: TokenResponse = response
        .into_json()
        .context("osu! OAuth returned an invalid response")?;
    if token.access_token.is_empty() {
        bail!("osu! OAuth returned an empty access token");
    }

    let lifetime = Duration::from_secs(token.expires_in.saturating_sub(60).max(1));
    let mut cached = TOKEN
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| anyhow!("osu! API token cache is unavailable"))?;
    *cached = Some(CachedToken {
        client_id,
        access_token: token.access_token.clone(),
        expires_at: Instant::now() + lifetime,
    });
    Ok(token.access_token)
}

fn clear_token(rejected: &str) {
    if let Some(cache) = TOKEN.get() {
        if let Ok(mut cache) = cache.lock() {
            if cache
                .as_ref()
                .is_some_and(|token| token.access_token == rejected)
            {
                *cache = None;
            }
        }
    }
}

/// Performs an authenticated API request. `Ok(None)` means the API answered
/// with 404 (for example a player without a score on a beatmap).
fn retry_after(response: &ureq::Response) -> Option<Duration> {
    retry_after_value(response.header("Retry-After")?, chrono::Utc::now())
}

fn retry_after_value(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let until = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        (until.with_timezone(&chrono::Utc) - now)
            .to_std()
            .unwrap_or_default(),
    )
}

fn api_response_versioned(
    url: &str,
    version: Option<&str>,
    work: &Work<'_>,
) -> Result<Option<String>> {
    let mut refreshed = false;
    for attempt in 0..3 {
        let token = access_token(work)?;
        let permit = queue::acquire(work)?;
        let mut request = agent()
            .get(url)
            .timeout(work.timeout())
            .set("Authorization", &format!("Bearer {token}"))
            .set("Accept", "application/json");
        if let Some(version) = version {
            request = request.set("x-api-version", version);
        }
        match request.call() {
            Ok(response) => match response.into_string() {
                Ok(body) => return Ok(Some(body)),
                Err(error) if attempt == 2 => {
                    return Err(error).context("osu! API response could not be read");
                }
                Err(_) => {
                    drop(permit);
                    retry_delay(work, attempt)?;
                }
            },
            Err(ureq::Error::Status(404, response)) => {
                let _ = response.into_string();
                return Ok(None);
            }
            Err(ureq::Error::Status(401, response)) if !refreshed && attempt < 2 => {
                clear_token(&token);
                refreshed = true;
                let _ = response.into_string();
            }
            Err(ureq::Error::Status(429, response)) => {
                let delay = retry_after(&response).unwrap_or(Duration::from_secs(2 << attempt));
                queue::cool_down(delay);
                tracing::debug!(
                    attempt,
                    retry_after_ms = delay.as_millis() as u64,
                    "osu! API rate limited"
                );
                if attempt == 2 {
                    return Err(response_error(
                        ureq::Error::Status(429, response),
                        "osu! API request",
                    ));
                }
                let _ = response.into_string();
            }
            Err(ureq::Error::Status(500 | 502 | 503 | 504, response)) if attempt < 2 => {
                let _ = response.into_string();
                drop(permit);
                retry_delay(work, attempt)?;
            }
            Err(ureq::Error::Transport(_)) if attempt < 2 => {
                drop(permit);
                retry_delay(work, attempt)?;
            }
            Err(error) => return Err(response_error(error, "osu! API request")),
        }
    }
    bail!("osu! API request failed after retries")
}

fn retry_delay(work: &Work<'_>, attempt: usize) -> Result<()> {
    let until =
        Instant::now() + Duration::from_millis((250 << attempt) + rand::random_range(0..125));
    while Instant::now() < until {
        work.check()?;
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn api_get<T: for<'de> Deserialize<'de>>(url: &str) -> Result<T> {
    let text = api_response_versioned(url, None, &Work::new(None))?
        .ok_or_else(|| anyhow!("osu! API request returned HTTP 404"))?;
    serde_json::from_str(&text)
        .map_err(|error| anyhow!("osu! API returned invalid JSON for {url}: {error}"))
}

fn api_get_versioned<T: for<'de> Deserialize<'de>>(url: &str, work: &Work<'_>) -> Result<T> {
    api_get_optional_versioned(url, work)?
        .ok_or_else(|| anyhow!("osu! API request returned HTTP 404"))
}

fn api_get_optional_versioned<T: for<'de> Deserialize<'de>>(
    url: &str,
    work: &Work<'_>,
) -> Result<Option<T>> {
    let Some(text) = api_response_versioned(url, Some(API_VERSION), work)? else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| anyhow!("osu! API returned invalid JSON for {url}: {error}"))
}

pub fn encode_query(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn parse_set(response: SetResponse) -> OnlineSet {
    let mut beatmaps = response
        .beatmaps
        .into_iter()
        .filter(|beatmap| beatmap.id > 0)
        .map(|beatmap| OnlineBeatmap {
            version: beatmap.version,
            mode: beatmap
                .mode_int
                .or_else(|| beatmap.mode.as_deref().and_then(mode_from_str))
                .unwrap_or(0),
            stars: beatmap.difficulty_rating.unwrap_or(0.0),
            cs: beatmap.cs.unwrap_or(0.0),
            od: beatmap.accuracy.unwrap_or(0.0),
            ar: beatmap.ar.unwrap_or(0.0),
            hp: beatmap.drain.unwrap_or(0.0),
        })
        .collect::<Vec<_>>();
    beatmaps.sort_by(|a, b| a.stars.total_cmp(&b.stars));
    OnlineSet {
        id: response.id,
        artist: response.artist,
        title: response.title,
        creator: response.creator,
        status: response.status,
        last_updated: chrono::DateTime::parse_from_rfc3339(&response.last_updated)
            .map(|date| date.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or(response.last_updated),
        has_video: response.video,
        beatmaps,
    }
}

fn mode_from_str(mode: &str) -> Option<i64> {
    match mode {
        "osu" => Some(0),
        "taiko" => Some(1),
        "fruits" => Some(2),
        "mania" => Some(3),
        _ => None,
    }
}

fn cache_set(set: OnlineSet) {
    if set.id <= 0 {
        return;
    }
    let cache = SET_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut cache) = cache.lock() {
        let now = Instant::now();
        cache
            .retain(|_, (stored_at, _)| now.duration_since(*stored_at) < Duration::from_secs(1800));
        cache.insert(set.id, (now, set));
    }
}

fn cached_set(set_id: i64) -> Option<OnlineSet> {
    let cache = SET_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().ok()?;
    let now = Instant::now();
    cache.retain(|_, (stored_at, _)| now.duration_since(*stored_at) < Duration::from_secs(1800));
    cache.get(&set_id).map(|(_, set)| set.clone())
}

pub fn cached_search_set(set_id: i64) -> Option<OnlineSet> {
    cached_set(set_id)
}

pub fn ranked_status_filter(direct_status: i64) -> i64 {
    match direct_status {
        0 | 7 => 0, // ranked
        2 => 4,     // pending (osu! API's 2 means favourites)
        3 => 3,     // qualified
        5 => 5,     // graveyard
        8 => 8,     // loved
        4 => 7,     // all statuses
        _ => 7,
    }
}

fn direct_sort(query: &str) -> Option<&'static str> {
    let normalized = query
        .trim()
        .replace('+', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    match normalized.as_str() {
        "newest" => Some("updated_desc"),
        "top rated" | "top-rated" | "top_rated" => Some("rating_desc"),
        "most played" | "most-played" | "most_played" => Some("plays_desc"),
        _ => None,
    }
}

pub fn search(direct_status: i64, mode: i64, query: &str, page: i64) -> Result<Vec<OnlineSet>> {
    let mut parameters = vec![format!("s={}", ranked_status_filter(direct_status))];
    if (0..=3).contains(&mode) {
        parameters.push(format!("m={mode}"));
    }
    if let Some(sort) = direct_sort(query) {
        parameters.push(format!("sort={sort}"));
    } else if !query.trim().is_empty() {
        parameters.push(format!("q={}", encode_query(query.trim())));
    }

    // The osu! API returns 50 beatmapsets per page. osu!stable Direct expects
    // up to 100 per request, so combine two API pages into one Direct page.
    let first_page = page.max(0).saturating_mul(2).saturating_add(1);
    let first_url = format!(
        "{API_BASE}/beatmapsets/search?{}&page={first_page}",
        parameters.join("&")
    );
    let first: SearchResponse = api_get(&first_url)?;
    let mut responses = first.beatmapsets;
    if responses.len() == DIRECT_PAGE_SIZE {
        let second_page = first_page + 1;
        let second_url = format!(
            "{API_BASE}/beatmapsets/search?{}&page={second_page}",
            parameters.join("&")
        );
        let second: SearchResponse = api_get(&second_url)?;
        responses.extend(second.beatmapsets);
    }

    let sets = responses
        .into_iter()
        .filter(|set| set.id > 0)
        .map(parse_set)
        .map(|mut set| {
            if (0..=3).contains(&mode) {
                set.beatmaps.retain(|beatmap| beatmap.mode == mode);
            }
            set
        })
        .filter(|set| !(0..=3).contains(&mode) || !set.beatmaps.is_empty())
        .collect::<Vec<_>>();
    for set in &sets {
        cache_set(set.clone());
    }
    Ok(sets)
}

pub fn check_connection() -> Result<usize> {
    let response: SearchResponse = api_get(&format!("{API_BASE}/beatmapsets/search?s=0&page=1"))?;
    Ok(response.beatmapsets.len())
}

pub fn get_set(set_id: i64) -> Result<OnlineSet> {
    if let Some(set) = cached_set(set_id) {
        return Ok(set);
    }
    let response: SetResponse = api_get(&format!("{API_BASE}/beatmapsets/{set_id}"))?;
    let set = parse_set(response);
    cache_set(set.clone());
    Ok(set)
}

pub fn lookup_set(beatmap_id: Option<i64>, checksum: Option<&str>) -> Result<OnlineSet> {
    let query = if let Some(id) = beatmap_id {
        format!("beatmap_id={id}")
    } else if let Some(checksum) = checksum {
        format!("checksum={}", encode_query(checksum))
    } else {
        bail!("a beatmap ID or checksum is required");
    };
    let response: SetResponse = api_get(&format!("{API_BASE}/beatmapsets/lookup?{query}"))?;
    let set = parse_set(response);
    cache_set(set.clone());
    Ok(set)
}

pub fn status_code(status: &str) -> i64 {
    match status.to_ascii_lowercase().as_str() {
        "ranked" => 2,
        "approved" => 3,
        "qualified" => 4,
        "loved" => 5,
        _ => 0,
    }
}

pub fn open_download(set_id: i64, no_video: bool) -> Result<Vec<u8>> {
    if set_id <= 0 {
        bail!("invalid beatmapset ID");
    }
    let template = std::env::var("OSU_DIRECT_MIRROR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DOWNLOAD_TEMPLATE.to_string());
    let mut templates = vec![template];
    if let Ok(fallbacks) = std::env::var("OSU_DIRECT_MIRROR_FALLBACKS") {
        templates.extend(
            fallbacks
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
    }
    let mut tried = std::collections::HashSet::new();
    templates.retain(|template| tried.insert(template.clone()));
    let auto = std::env::var("OSU_DIRECT_MIRROR_AUTO").as_deref() == Ok("1");
    let key = (set_id, no_video);
    if auto {
        templates = mirror_health::state()
            .lock()
            .unwrap()
            .order(templates, key, Instant::now());
        if templates.is_empty() {
            bail!("all beatmap mirrors are temporarily unavailable or have no copy of this set");
        }
    }

    let mut failures = Vec::new();
    for template in templates {
        let host = mirror_host(&template);
        if !template.starts_with("https://") {
            failures.push(format!("{host}: mirror URL must use HTTPS"));
            continue;
        }
        if !template.contains("{id}") {
            failures.push(format!("{host}: template is missing {{id}}"));
            continue;
        }

        let variant = if no_video { "novideo" } else { "full" };
        let video_suffix = if no_video { "n" } else { "" };
        let url = template
            .replace("{id}", &set_id.to_string())
            .replace("{novideo}", video_suffix)
            .replace("{variant}", variant);
        match download_archive(&url) {
            Ok(download) => {
                if auto {
                    // Normalize transfer time to 8 MiB so large archives don't penalize a mirror.
                    let scale = (8.0 * 1024.0 * 1024.0) / download.bytes.len() as f64;
                    let time = download.response_wait + download.transfer_time.mul_f64(scale);
                    mirror_health::state().lock().unwrap().record(
                        &template, key, Instant::now(), Outcome::Success(time),
                    );
                }
                tracing::info!(set_id, mirror = %host, bytes = download.bytes.len(), "beatmapset downloaded from mirror");
                return Ok(download.bytes);
            }
            Err(error) => {
                if auto {
                    if let Some(outcome) = mirror_failure(&error) {
                        mirror_health::state().lock().unwrap().record(
                            &template, key, Instant::now(), outcome,
                        );
                    }
                }
                let detail = format!("{host}: {error:#}");
                tracing::warn!(set_id, mirror = %host, error = %error, "beatmap mirror failed; trying next");
                failures.push(detail);
            }
        }
    }
    if failures.is_empty() {
        bail!("no usable beatmap mirrors are configured");
    }
    bail!("all beatmap mirrors failed: {}", failures.join("; "))
}

#[derive(Debug)]
struct MirrorHttpStatus {
    code: u16,
    retry_after: Option<Duration>,
}

impl std::fmt::Display for MirrorHttpStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "mirror returned HTTP {}", self.code)
    }
}

impl std::error::Error for MirrorHttpStatus {}

fn mirror_failure(error: &anyhow::Error) -> Option<Outcome> {
    let cooldown = Duration::from_secs(30);
    if let Some(status) = error.downcast_ref::<MirrorHttpStatus>() {
        return match status.code {
            404 | 410 => Some(Outcome::Missing),
            408 | 429 | 500..=599 => Some(Outcome::Unavailable(
                status.retry_after.unwrap_or(cooldown).max(Duration::from_secs(1)),
            )),
            _ => None,
        };
    }
    if matches!(error.downcast_ref::<ureq::Error>(), Some(ureq::Error::Transport(_)))
        || error.downcast_ref::<std::io::Error>().is_some()
    {
        return Some(Outcome::Unavailable(cooldown));
    }
    None
}

fn mirror_http_error(response: &ureq::Response) -> anyhow::Error {
    MirrorHttpStatus {
        code: response.status(),
        retry_after: retry_after(response),
    }.into()
}

fn mirror_host(template: &str) -> String {
    template
        .strip_prefix("https://")
        .or_else(|| template.strip_prefix("http://"))
        .unwrap_or(template)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("unknown mirror")
        .to_owned()
}

fn mirror_response(url: &str) -> Result<ureq::Response> {
    const MAX_REDIRECTS: usize = 5;
    let mut current = url.to_owned();
    let mut visited = std::collections::HashSet::new();

    for redirect_count in 0..=MAX_REDIRECTS {
        if !visited.insert(current.clone()) {
            bail!("mirror redirect loop detected");
        }
        let result = download_agent()
            .get(&current)
            .set("User-Agent", "osu-local/0.1")
            .call();
        let response = match result {
            Ok(response) => response,
            Err(ureq::Error::Status(status, response)) if is_redirect(status) => response,
            Err(ureq::Error::Status(_, response)) => return Err(mirror_http_error(&response)),
            Err(error) => return Err(anyhow!(error).context("mirror request failed")),
        };

        let status = response.status();
        if is_redirect(status) {
            if redirect_count == MAX_REDIRECTS {
                bail!("mirror exceeded the redirect limit");
            }
            let location = response
                .header("Location")
                .ok_or_else(|| anyhow!("mirror redirect has no Location header"))?;
            current = resolve_mirror_redirect(&current, location)?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(mirror_http_error(&response));
        }
        return Ok(response);
    }

    bail!("mirror redirect limit exceeded")
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn resolve_mirror_redirect(base: &str, location: &str) -> Result<String> {
    let location = location.trim();
    if location.is_empty() || location.chars().any(char::is_control) {
        bail!("mirror returned an invalid redirect URL");
    }
    if location.starts_with("http://") {
        bail!("refusing an insecure HTTP redirect");
    }

    let resolved = if location.starts_with("https://") {
        location.to_owned()
    } else if location.starts_with("//") {
        format!("https:{location}")
    } else if location.starts_with('/') {
        let authority_start = base
            .find("://")
            .map(|index| index + 3)
            .ok_or_else(|| anyhow!("invalid source URL"))?;
        let authority_end = base[authority_start..]
            .find('/')
            .map(|index| authority_start + index)
            .unwrap_or(base.len());
        format!("{}{location}", &base[..authority_end])
    } else {
        bail!("unsupported relative mirror redirect");
    };

    let authority_start = resolved
        .strip_prefix("https://")
        .ok_or_else(|| anyhow!("mirror redirect must use HTTPS"))?;
    let authority = authority_start
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        bail!("mirror redirect has an invalid host");
    }
    Ok(resolved)
}

struct MirrorDownload {
    bytes: Vec<u8>,
    response_wait: Duration,
    transfer_time: Duration,
}

fn download_archive(url: &str) -> Result<MirrorDownload> {
    let started = Instant::now();
    let response = mirror_response(url)?;
    let response_wait = started.elapsed();
    if response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > DOWNLOAD_LIMIT)
    {
        bail!("archive exceeds 200 MiB");
    }

    let mut bytes = Vec::new();
    let transfer_started = Instant::now();
    response
        .into_reader()
        .take(DOWNLOAD_LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("could not read mirror response")?;
    let transfer_time = transfer_started.elapsed();
    if bytes.len() as u64 > DOWNLOAD_LIMIT {
        bail!("archive exceeds 200 MiB");
    }
    if bytes.get(..4) != Some(b"PK\x03\x04") {
        bail!("response is not an .osz archive");
    }

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes))
        .context("response is not a complete ZIP archive")?;
    let mut contains_beatmap = false;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .context("could not read ZIP directory")?;
        if entry.name().to_ascii_lowercase().ends_with(".osu") {
            contains_beatmap = true;
            break;
        }
    }
    if !contains_beatmap {
        bail!("archive does not contain any .osu files");
    }
    Ok(MirrorDownload { bytes, response_wait, transfer_time })
}

// ---------------------------------------------------------------------------
// Legacy leaderboards (osu!stable getscores)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ApiBeatmap {
    pub id: i64,
    pub set_id: i64,
    pub status: String,
    pub artist: String,
    pub title: String,
    pub version: String,
    pub rating: f64,
}

#[derive(Debug, Clone)]
pub struct ApiUser {
    pub id: i64,
    pub country_code: String,
}

#[derive(Debug, Clone)]
pub struct ApiScore {
    pub id: i64,
    pub user_id: i64,
    pub username: String,
    pub country_code: String,
    pub score: i64,
    pub max_combo: i64,
    pub n300: i64,
    pub n100: i64,
    pub n50: i64,
    pub nmiss: i64,
    pub ngeki: i64,
    pub nkatu: i64,
    pub mods: i64,
    pub perfect: bool,
    pub ended_at: i64,
    pub has_replay: bool,
    pub pp: f64,
    pub position: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct BeatmapDetailResponse {
    id: i64,
    beatmapset_id: i64,
    status: String,
    version: String,
    beatmapset: Option<BeatmapSetDetail>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct BeatmapSetDetail {
    artist: String,
    title: String,
    rating: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct ScoresResponse {
    scores: Vec<ScoreResponse>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ScoreResponse {
    id: i64,
    legacy_score_id: Option<i64>,
    legacy_total_score: Option<i64>,
    classic_total_score: Option<i64>,
    /// Old API shape's total score field.
    score: Option<i64>,
    total_score: Option<i64>,
    max_combo: Option<i64>,
    /// Newer API versions use `great`/`ok`/`meh`; the old shape uses
    /// `count_300`/`count_100`/... with nullable values, so each entry is an
    /// `Option` and both spellings are accepted.
    statistics: HashMap<String, Option<i64>>,
    mods: Vec<ModEntry>,
    user_id: Option<i64>,
    user: Option<ScoreUser>,
    ended_at: Option<String>,
    created_at: Option<String>,
    has_replay: Option<bool>,
    replay: Option<bool>,
    is_perfect_combo: Option<bool>,
    perfect: Option<bool>,
    pp: Option<f64>,
}

/// The API returns `mods` as `["DT"]` without an explicit `x-api-version`
/// header and as `[{"acronym":"DT"}]` with a recent one; accept both.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ModEntry {
    Name(String),
    Object { acronym: String },
}

impl ModEntry {
    fn acronym(&self) -> &str {
        match self {
            ModEntry::Name(name) => name,
            ModEntry::Object { acronym } => acronym,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ScoreUser {
    id: i64,
    username: String,
    country_code: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct UserResponse {
    id: i64,
    country_code: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct UserScoreResponse {
    position: Option<i64>,
    score: ScoreResponse,
}

#[derive(Debug, Deserialize, Default)]
struct RankingResponse {
    ranking: Vec<RankingEntry>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct RankingEntry {
    user: Option<ScoreUser>,
}

pub fn mode_name(mode: i64) -> &'static str {
    match mode {
        1 => "taiko",
        2 => "fruits",
        3 => "mania",
        _ => "osu",
    }
}

fn parse_beatmap(response: BeatmapDetailResponse) -> ApiBeatmap {
    let set = response.beatmapset.unwrap_or_default();
    ApiBeatmap {
        id: response.id,
        set_id: response.beatmapset_id,
        status: response.status,
        artist: set.artist,
        title: set.title,
        version: response.version,
        rating: set.rating.unwrap_or(0.0),
    }
}

pub fn beatmap_info(beatmap_id: i64, work: &Work<'_>) -> Result<ApiBeatmap> {
    let response: BeatmapDetailResponse =
        api_get_versioned(&format!("{API_BASE}/beatmaps/{beatmap_id}"), work)?;
    Ok(parse_beatmap(response))
}

pub fn beatmap_info_by_checksum(checksum: &str, work: &Work<'_>) -> Result<ApiBeatmap> {
    let response: BeatmapDetailResponse = api_get_versioned(
        &format!(
            "{API_BASE}/beatmaps/lookup?checksum={}",
            encode_query(checksum)
        ),
        work,
    )?;
    Ok(parse_beatmap(response))
}

pub fn user(username: &str, mode: i64, work: &Work<'_>) -> Result<ApiUser> {
    let response: UserResponse = api_get_versioned(
        &format!(
            "{API_BASE}/users/{}/{}",
            encode_query(username),
            mode_name(mode)
        ),
        work,
    )?;
    Ok(ApiUser {
        id: response.id,
        country_code: response.country_code.unwrap_or_default(),
    })
}

fn parse_time(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp())
}

fn parse_score(score: ScoreResponse, mode: i64) -> Option<ApiScore> {
    let user = score.user.unwrap_or_default();
    let user_id = score.user_id.unwrap_or(user.id);
    if user_id <= 0 {
        return None;
    }
    let stat = |key: &str, legacy: &str| {
        score
            .statistics
            .get(key)
            .copied()
            .flatten()
            .or_else(|| score.statistics.get(legacy).copied().flatten())
            .unwrap_or(0)
    };
    let (n300, n100, n50, nmiss, ngeki, nkatu) = match mode {
        3 => (
            stat("great", "count_300"),
            stat("ok", "count_100"),
            stat("meh", "count_50"),
            stat("miss", "count_miss"),
            stat("perfect", "count_geki"),
            stat("good", "count_katu"),
        ),
        2 => (
            stat("great", "count_300"),
            stat("large_tick_hit", "count_100"),
            stat("small_tick_hit", "count_50"),
            stat("miss", "count_miss") + stat("small_tick_miss", "count_katu"),
            0,
            0,
        ),
        1 => (
            stat("great", "count_300"),
            stat("ok", "count_100"),
            0,
            stat("miss", "count_miss"),
            0,
            0,
        ),
        _ => (
            stat("great", "count_300"),
            stat("ok", "count_100"),
            stat("meh", "count_50"),
            stat("miss", "count_miss"),
            0,
            0,
        ),
    };
    let acronyms = score.mods.iter().map(ModEntry::acronym).collect::<Vec<_>>();
    Some(ApiScore {
        id: score
            .legacy_score_id
            .filter(|id| *id > 0)
            .unwrap_or(score.id),
        user_id,
        username: if user.username.is_empty() {
            format!("User {user_id}")
        } else {
            user.username
        },
        country_code: user.country_code.unwrap_or_default(),
        // New solo scores carry no legacy total, so fall back to the
        // classic (legacy-style) total before the raw modern total.
        score: score
            .legacy_total_score
            .filter(|value| *value > 0)
            .or(score.classic_total_score)
            .or(score.total_score)
            .or(score.score)
            .unwrap_or(0),
        max_combo: score.max_combo.unwrap_or(0),
        n300,
        n100,
        n50,
        nmiss,
        ngeki,
        nkatu,
        mods: legacy_mod_mask(&acronyms),
        perfect: score.is_perfect_combo.or(score.perfect).unwrap_or(false),
        ended_at: score
            .ended_at
            .as_deref()
            .or(score.created_at.as_deref())
            .and_then(parse_time)
            .unwrap_or(0),
        has_replay: score.has_replay.or(score.replay).unwrap_or(false),
        pp: score.pp.unwrap_or(0.0),
        position: None,
    })
}

pub fn beatmap_scores(
    beatmap_id: i64,
    mode: i64,
    mods: &[String],
    limit: usize,
    work: &Work<'_>,
) -> Result<Vec<ApiScore>> {
    let mut url = format!(
        "{API_BASE}/beatmaps/{beatmap_id}/scores?mode={}&limit={}",
        mode_name(mode),
        limit.clamp(1, 100)
    );
    append_score_mods(&mut url, mods);
    let response: ScoresResponse = api_get_versioned(&url, work)?;
    Ok(response
        .scores
        .into_iter()
        .filter_map(|score| parse_score(score, mode))
        .collect())
}

pub fn user_score(
    beatmap_id: i64,
    user_id: i64,
    mode: i64,
    mods: &[String],
    work: &Work<'_>,
) -> Result<Option<ApiScore>> {
    let mut url = format!(
        "{API_BASE}/beatmaps/{beatmap_id}/scores/users/{user_id}?mode={}",
        mode_name(mode)
    );
    append_score_mods(&mut url, mods);
    let Some(response) = api_get_optional_versioned::<UserScoreResponse>(&url, work)? else {
        return Ok(None);
    };
    let mut score = parse_score(response.score, mode)
        .filter(|score| score.user_id == user_id)
        .ok_or_else(|| anyhow!("osu! API returned an invalid user score"))?;
    score.position = response.position;
    Ok(Some(score))
}

fn append_score_mods(url: &mut String, mods: &[String]) {
    for modifier in mods {
        url.push_str("&mods[]=");
        url.push_str(&encode_query(modifier));
    }
}

pub fn country_ranking(mode: i64, country: &str, page: usize, work: &Work<'_>) -> Result<Vec<i64>> {
    let response: RankingResponse = api_get_versioned(
        &format!(
            "{API_BASE}/rankings/{}/performance?country={}&page={}",
            mode_name(mode),
            encode_query(country),
            page.max(1)
        ),
        work,
    )?;
    Ok(response
        .ranking
        .into_iter()
        .filter_map(|entry| entry.user)
        .map(|user| user.id)
        .filter(|id| *id > 0)
        .collect())
}

/// Converts a legacy mod bitmask (what osu!stable sends) into the acronyms the
/// osu! API expects. `Nightcore`/`Perfect` imply `DoubleTime`/`SuddenDeath`,
/// so only the more specific acronym is sent.
pub fn mods_from_mask(mask: i64) -> Vec<String> {
    let mut mods = Vec::new();
    const SIMPLE: [(i64, &str); 22] = [
        (1, "NF"),
        (2, "EZ"),
        (4, "TD"),
        (8, "HD"),
        (16, "HR"),
        (128, "RX"),
        (256, "HT"),
        (1024, "FL"),
        (2048, "AT"),
        (4096, "SO"),
        (8192, "AP"),
        (32768, "4K"),
        (65536, "5K"),
        (131072, "6K"),
        (262144, "7K"),
        (524288, "8K"),
        (1_048_576, "FI"),
        (2_097_152, "RN"),
        (4_194_304, "V2"),
        (8_388_608, "MR"),
        (1 << 24, "9K"),
        (1 << 25, "CO"),
    ];
    for (bit, acronym) in SIMPLE {
        if mask & bit != 0 {
            mods.push(acronym.to_string());
        }
    }
    if mask & (1 << 26) != 0 {
        mods.push("1K".to_string());
    }
    if mask & (1 << 27) != 0 {
        mods.push("3K".to_string());
    }
    if mask & (1 << 28) != 0 {
        mods.push("2K".to_string());
    }
    if mask & 512 != 0 {
        mods.push("NC".to_string());
    } else if mask & 64 != 0 {
        mods.push("DT".to_string());
    }
    if mask & 16384 != 0 {
        mods.push("PF".to_string());
    } else if mask & 32 != 0 {
        mods.push("SD".to_string());
    }
    mods
}

/// Legacy osu! mod bits for the mods returned by the API. Mods without a
/// stable equivalent (Classic, Difficulty Adjust, ...) map to zero.
pub fn legacy_mod_mask(acronyms: &[&str]) -> i64 {
    let mut mask = 0;
    for acronym in acronyms {
        mask |= match *acronym {
            "NF" => 1,
            "EZ" => 2,
            "TD" => 4,
            "HD" => 8,
            "HR" => 16,
            "SD" => 32,
            "DT" => 64,
            "RX" => 128,
            "HT" => 256,
            "NC" => 512 | 64,
            "FL" => 1024,
            "AT" => 2048,
            "SO" => 4096,
            "AP" => 8192,
            "PF" => 16384 | 32,
            "4K" => 1 << 15,
            "5K" => 1 << 16,
            "6K" => 1 << 17,
            "7K" => 1 << 18,
            "8K" => 1 << 19,
            "9K" => 1 << 24,
            "CO" => 1 << 25,
            "1K" => 1 << 26,
            "3K" => 1 << 27,
            "2K" => 1 << 28,
            "FI" => 1_048_576,
            "RN" => 2_097_152,
            "V2" => 4_194_304,
            "MR" => 8_388_608,
            _ => 0,
        };
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nightcore_and_perfect_imply_their_base_mods() {
        assert_eq!(legacy_mod_mask(&["NC"]), 512 | 64);
        assert_eq!(legacy_mod_mask(&["PF"]), 16384 | 32);
        assert_eq!(legacy_mod_mask(&["HD", "HR", "CL"]), 8 | 16);
    }

    #[test]
    fn mod_mask_round_trips_common_combinations() {
        assert_eq!(mods_from_mask(8 | 16), vec!["HD", "HR"]);
        assert_eq!(mods_from_mask(512 | 64), vec!["NC"]);
        assert_eq!(mods_from_mask(0), Vec::<String>::new());
    }

    #[test]
    fn parses_modern_solo_score() {
        let score: ScoreResponse = serde_json::from_str(
            r#"{
                "id": 5373486900,
                "legacy_score_id": null,
                "legacy_total_score": 0,
                "classic_total_score": 104253417,
                "total_score": 813370,
                "max_combo": 1906,
                "statistics": {"ok": 55, "meh": 8, "miss": 8, "great": 1912},
                "mods": [{"acronym": "DT"}],
                "user_id": 1719471,
                "user": {"id": 1719471, "username": "EZChamp", "country_code": "GB"},
                "ended_at": "2025-08-28T22:52:07Z",
                "has_replay": true,
                "is_perfect_combo": false
            }"#,
        )
        .unwrap();
        let parsed = parse_score(score, 0).unwrap();
        assert_eq!(parsed.id, 5373486900);
        assert_eq!(parsed.score, 104253417);
        assert_eq!(parsed.n300, 1912);
        assert_eq!(parsed.n100, 55);
        assert_eq!(parsed.n50, 8);
        assert_eq!(parsed.nmiss, 8);
        assert_eq!(parsed.mods, 64);
        assert!(parsed.has_replay);
        assert!(parsed.ended_at > 0);
    }

    #[test]
    fn parses_legacy_score_shape_with_null_statistics() {
        let score: ScoreResponse = serde_json::from_str(
            r#"{
                "id": 367526502,
                "legacy_score_id": 2130940873,
                "legacy_total_score": 8009363,
                "score": 0,
                "max_combo": 612,
                "statistics": {
                    "count_300": 466,
                    "count_100": 7,
                    "count_50": 0,
                    "count_miss": 0,
                    "count_geki": null,
                    "count_katu": null
                },
                "mods": ["NC"],
                "user_id": 12474859,
                "user": {"id": 12474859, "username": "Kuro__Usagi", "country_code": "BY"},
                "created_at": "2025-01-01T00:00:00Z",
                "replay": false,
                "perfect": true
            }"#,
        )
        .unwrap();
        let parsed = parse_score(score, 0).unwrap();
        assert_eq!(parsed.id, 2130940873);
        assert_eq!(parsed.score, 8009363);
        assert_eq!(parsed.n300, 466);
        assert_eq!(parsed.n100, 7);
        assert_eq!(parsed.mods, 512 | 64);
        assert!(parsed.perfect);
        assert!(!parsed.has_replay);
        assert!(parsed.ended_at > 0);
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-28T03:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            retry_after_value(" 12 ", now),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            retry_after_value("Sat, 28 Nov 2026 03:00:42 GMT", now),
            Some(Duration::from_secs(42))
        );
        assert_eq!(
            retry_after_value("Sat, 28 Nov 2026 02:59:59 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after_value("invalid", now), None);
    }

    #[test]
    fn malformed_score_payloads_are_not_successful_empty_results() {
        assert!(serde_json::from_str::<UserScoreResponse>(r#"{"score":null}"#).is_err());
        assert!(serde_json::from_str::<UserScoreResponse>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<ScoresResponse>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<RankingResponse>(r#"{}"#).is_err());
    }
}
