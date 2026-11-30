use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use tokio::sync::RwLock;

use st_core::config::DirectSettings;

const TOKEN_URL: &str = "https://osu.ppy.sh/oauth/token";
const API_BASE: &str = "https://osu.ppy.sh/api/v2";

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}

struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

/// Small osu! API v2 client (client_credentials flow).
pub struct OsuApi {
    client: reqwest::Client,
    client_id: String,
    client_secret: String,
    token: RwLock<Option<CachedToken>>,
}

impl OsuApi {
    pub fn new(client: reqwest::Client, settings: DirectSettings) -> Self {
        Self {
            client,
            client_id: settings.client_id.trim().to_string(),
            client_secret: settings.client_secret.trim().to_string(),
            token: RwLock::new(None),
        }
    }

    pub fn configured(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    pub async fn token(&self) -> Result<String> {
        if !self.configured() {
            bail!("osu! API OAuth credentials are not configured");
        }
        {
            let guard = self.token.read().await;
            if let Some(cached) = guard.as_ref() {
                if cached.expires_at > Instant::now() + Duration::from_secs(60) {
                    return Ok(cached.access_token.clone());
                }
            }
        }

        let response = self
            .client
            .post(TOKEN_URL)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("grant_type", "client_credentials"),
                ("scope", "public"),
            ])
            .send()
            .await
            .context("osu! OAuth request failed")?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("osu! OAuth returned {status}: {}", snippet(&body));
        }
        let token: TokenResponse =
            serde_json::from_str(&body).context("cannot parse osu! OAuth response")?;
        let expires_at = Instant::now() + Duration::from_secs(token.expires_in.max(60));
        *self.token.write().await = Some(CachedToken {
            access_token: token.access_token.clone(),
            expires_at,
        });
        Ok(token.access_token)
    }

    pub async fn search(
        &self,
        query: &str,
        mode: Option<i32>,
        status: Option<&str>,
        sort: Option<&str>,
        page: u32,
    ) -> Result<SearchPage> {
        let mut params: Vec<(&str, String)> =
            vec![("q", query.to_string()), ("page", page.max(1).to_string())];
        if let Some(mode) = mode {
            params.push(("m", mode.to_string()));
        }
        if let Some(status) = status {
            if status != "any" {
                params.push(("s", status.to_string()));
            }
        }
        if let Some(sort) = sort {
            params.push(("sort", sort.to_string()));
        }
        self.get_json("/beatmapsets/search", &params).await
    }

    pub async fn beatmapset(&self, id: u32) -> Result<Beatmapset> {
        self.get_json(&format!("/beatmapsets/{id}"), &[]).await
    }

    pub async fn beatmap(&self, id: u32) -> Result<Beatmap> {
        self.get_json(&format!("/beatmaps/{id}"), &[]).await
    }

    /// Looks a beatmap up by its MD5 checksum (used by `osu-search-set.php`).
    pub async fn beatmap_by_checksum(&self, checksum: &str) -> Result<Beatmap> {
        self.get_json("/beatmaps/lookup", &[("checksum", checksum.to_string())])
            .await
    }

    /// Forum topic metadata; osu!direct uses the first post id for the
    /// "open thread" action.
    pub async fn forum_topic(&self, topic_id: u32) -> Result<ForumTopicResponse> {
        self.get_json(&format!("/forums/topics/{topic_id}"), &[])
            .await
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        let token = self.token().await?;
        let response = self
            .client
            .get(format!("{API_BASE}{path}"))
            .bearer_auth(token)
            .query(params)
            .send()
            .await
            .with_context(|| format!("GET {path} failed"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("osu! API {path} returned {status}: {}", snippet(&body));
        }
        serde_json::from_str(&body)
            .with_context(|| format!("cannot parse osu! API response for {path}"))
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchPage {
    #[serde(default)]
    pub beatmapsets: Vec<Beatmapset>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Beatmapset {
    pub id: u32,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist_unicode: Option<String>,
    #[serde(default)]
    pub title_unicode: Option<String>,
    #[serde(default)]
    pub creator: String,
    #[serde(default)]
    pub status: String,
    /// Community rating from 0 to 10, as shown by osu!direct.
    #[serde(default)]
    pub rating: f32,
    #[serde(default)]
    pub submitted_date: Option<String>,
    #[serde(default)]
    pub last_updated: Option<String>,
    #[serde(default)]
    pub video: bool,
    #[serde(default)]
    pub storyboard: bool,
    /// Forum thread of the set. The API exposes it in two shapes.
    #[serde(default)]
    pub legacy_thread_url: Option<String>,
    #[serde(default)]
    pub thread_url: Option<String>,
    #[serde(default)]
    pub beatmaps: Vec<Beatmap>,
}

impl Beatmapset {
    pub fn display_artist(&self) -> &str {
        self.artist_unicode
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&self.artist)
    }

    pub fn display_title(&self) -> &str {
        self.title_unicode
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&self.title)
    }

    pub fn max_stars(&self) -> f32 {
        self.beatmaps
            .iter()
            .map(|beatmap| beatmap.difficulty_rating)
            .fold(0.0, f32::max)
    }

    /// Forum topic id, or `0` when the API did not provide a thread URL.
    /// osu!direct uses it for the beatmap thread action.
    pub fn topic_id(&self) -> u32 {
        self.legacy_thread_url
            .as_deref()
            .and_then(topic_id_from_url)
            .or_else(|| self.thread_url.as_deref().and_then(topic_id_from_url))
            .unwrap_or(0)
    }
}

fn topic_id_from_url(url: &str) -> Option<u32> {
    let path = url.split(['?', '#']).next()?;
    path.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Beatmap {
    pub id: u32,
    #[serde(default)]
    pub beatmapset_id: u32,
    #[serde(default)]
    pub difficulty_rating: f32,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub version: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ForumTopicResponse {
    #[serde(default)]
    pub topic: ForumTopic,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ForumTopic {
    #[serde(default)]
    pub id: u32,
    #[serde(default)]
    pub first_post_id: Option<u32>,
}

fn snippet(body: &str) -> String {
    let cleaned = body.replace(['\r', '\n'], " ");
    let mut result: String = cleaned.chars().take(300).collect();
    if cleaned.chars().count() > 300 {
        result.push('…');
    }
    if result.trim().is_empty() {
        anyhow!("empty response body").to_string()
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_beatmapset_rating() {
        let set: Beatmapset = serde_json::from_str(
            r#"{"id":1,"artist":"a","title":"t","creator":"c","status":"ranked","rating":8.4}"#,
        )
        .unwrap();
        assert!((set.rating - 8.4).abs() < 0.001);

        let without: Beatmapset =
            serde_json::from_str(r#"{"id":1,"artist":"a","title":"t","creator":"c"}"#).unwrap();
        assert_eq!(without.rating, 0.0);
    }

    #[test]
    fn reads_topic_id_from_forum_urls() {
        let legacy: Beatmapset = serde_json::from_str(
            r#"{"id":1,"legacy_thread_url":"https://osu.ppy.sh/forum/t/379565"}"#,
        )
        .unwrap();
        assert_eq!(legacy.topic_id(), 379565);

        let current: Beatmapset = serde_json::from_str(
            r#"{"id":1,"thread_url":"https://osu.ppy.sh/community/forums/topics/379565?n=1"}"#,
        )
        .unwrap();
        assert_eq!(current.topic_id(), 379565);

        let missing: Beatmapset = serde_json::from_str(r#"{"id":1}"#).unwrap();
        assert_eq!(missing.topic_id(), 0);
    }
}
