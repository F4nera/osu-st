//! Extra osu!direct metadata that the osu! API does not expose.
//!
//! osu!direct lines carry the `.osz` file size (with and without video) and the
//! id of the first forum post of the beatmap thread. Neither value is part of
//! the API v2 beatmapset response, so they are collected from the Hinamizawa
//! mirror (no-video archive size) and, for sets that actually ship a video,
//! from the Lisek mirror (full archive size). Forum post ids come from the
//! osu! API and are fetched in the background because one request is needed
//! per set.
//!
//! Everything is cached in memory: sizes for six hours and post ids for a day.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock, Semaphore};

use crate::logging::Logger;
use crate::osu_api::{Beatmapset, OsuApi};

const USER_AGENT: &str = concat!("osu!ST/", env!("CARGO_PKG_VERSION"), " (gateway)");
const AVAILABILITY: &str = "https://mirror.hinamizawa.ai/v3/osu/beatmaps/s";
const LISEK_DOWNLOAD: &str = "https://mirror.lisek.cc/api/v1/download";
const OSU_DIRECT_DOWNLOAD: &str = "https://osu.direct/api/d";

/// How long a search may wait for missing file sizes before answering with
/// whatever is ready. The rest is filled in for the next request.
const SIZE_DEADLINE: Duration = Duration::from_secs(3);
const SIZE_WORKERS: usize = 6;
const SIZE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Failed size lookups are retried after this delay.
const SIZE_RETRY: Duration = Duration::from_secs(10 * 60);
/// A no-video size without the full size (video sets) is retried sooner.
const SIZE_PARTIAL_RETRY: Duration = Duration::from_secs(60);

const POST_WORKERS: usize = 8;
/// Upper bound for queued (not yet resolved) forum topic lookups.
const POST_QUEUE: usize = 400;
const POST_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const POST_RETRY: Duration = Duration::from_secs(30 * 60);
const POST_TIMEOUT: Duration = Duration::from_secs(5);

/// osu!direct metadata for one beatmapset.
#[derive(Clone, Copy, Debug, Default)]
pub struct SetMeta {
    /// Full `.osz` size in bytes, `0` when unknown.
    pub size: u64,
    /// No-video `.osz` size in bytes, `0` when unknown.
    pub size_novid: u64,
    /// First forum post id of the beatmap thread, `0` when unknown.
    pub post_id: u32,
}

#[derive(Debug, Default)]
struct Entry {
    size: u64,
    size_novid: u64,
    post_id: u32,
    sizes_at: Option<Instant>,
    post_at: Option<Instant>,
}

impl Entry {
    fn sizes_fresh(&self) -> bool {
        match self.sizes_at {
            // A video set only counts as known once the full size was found.
            Some(at) => {
                let ttl = if self.size > 0 {
                    SIZE_TTL
                } else if self.size_novid > 0 {
                    SIZE_PARTIAL_RETRY
                } else {
                    SIZE_RETRY
                };
                at.elapsed() < ttl
            }
            None => false,
        }
    }

    fn post_fresh(&self) -> bool {
        match self.post_at {
            Some(at) => {
                let ttl = if self.post_id > 0 {
                    POST_TTL
                } else {
                    POST_RETRY
                };
                at.elapsed() < ttl
            }
            None => false,
        }
    }

    fn meta(&self) -> SetMeta {
        SetMeta {
            size: self.size,
            size_novid: self.size_novid,
            post_id: self.post_id,
        }
    }
}

/// Cached osu!direct metadata shared by every gateway request.
#[derive(Clone)]
pub struct DirectMeta {
    http: Client,
    api: Arc<OsuApi>,
    log: Logger,
    cache: Arc<RwLock<HashMap<u32, Entry>>>,
    /// Set ids that are already waiting for a forum topic lookup.
    queued: Arc<Mutex<HashSet<u32>>>,
    /// Set ids that are already waiting for a size lookup.
    size_inflight: Arc<Mutex<HashSet<u32>>>,
    size_slots: Arc<Semaphore>,
    post_slots: Arc<Semaphore>,
}

impl DirectMeta {
    pub fn new(api: Arc<OsuApi>, log: Logger) -> anyhow::Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            // Keep mirror requests alive after the search response deadline;
            // a slower full archive lookup can then populate the cache.
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            http,
            api,
            log,
            cache: Arc::new(RwLock::new(HashMap::new())),
            queued: Arc::new(Mutex::new(HashSet::new())),
            size_inflight: Arc::new(Mutex::new(HashSet::new())),
            size_slots: Arc::new(Semaphore::new(SIZE_WORKERS)),
            post_slots: Arc::new(Semaphore::new(POST_WORKERS)),
        })
    }

    /// File sizes for the given sets, waiting briefly for unknown ones.
    pub async fn enrich(&self, sets: &[Beatmapset]) -> HashMap<u32, SetMeta> {
        let missing: Vec<u32> = {
            let cache = self.cache.read().await;
            let mut inflight = self.size_inflight.lock().await;
            sets.iter()
                .filter(|set| {
                    !cache.get(&set.id).map(Entry::sizes_fresh).unwrap_or(false)
                        && inflight.insert(set.id)
                })
                .map(|set| set.id)
                .collect()
        };

        if !missing.is_empty() {
            let mut tasks = tokio::task::JoinSet::new();
            for id in missing {
                let this = self.clone();
                tasks.spawn(async move {
                    if let Ok(_permit) = this.size_slots.clone().acquire_owned().await {
                        this.refresh_sizes(id).await;
                    }
                    this.size_inflight.lock().await.remove(&id);
                });
            }
            let finished = tokio::time::timeout(SIZE_DEADLINE, async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            if finished.is_err() {
                // Keep the remaining lookups running so the next request has
                // them cached; the response only waits for the first ones.
                tokio::spawn(async move { while tasks.join_next().await.is_some() {} });
                self.log
                    .debug("direct: size lookups continue in background");
            }
        }

        let cache = self.cache.read().await;
        sets.iter()
            .map(|set| {
                (
                    set.id,
                    cache.get(&set.id).map(Entry::meta).unwrap_or_default(),
                )
            })
            .collect()
    }

    /// Queues background lookups for the first forum post of each set.
    ///
    /// Search lines use whatever is already cached; the ids become available
    /// to the next search page or set-info request.
    pub async fn prefetch_posts(&self, sets: &[Beatmapset]) {
        if !self.api.configured() {
            return;
        }

        let mut jobs = Vec::new();
        {
            let cache = self.cache.read().await;
            let mut queued = self.queued.lock().await;
            for set in sets {
                let topic = set.topic_id();
                if topic == 0 || queued.len() >= POST_QUEUE {
                    continue;
                }
                if cache.get(&set.id).map(Entry::post_fresh).unwrap_or(false) {
                    continue;
                }
                if !queued.insert(set.id) {
                    continue;
                }
                jobs.push((set.id, topic));
            }
        }

        for (set_id, topic) in jobs {
            let this = self.clone();
            tokio::spawn(async move {
                let Ok(_permit) = this.post_slots.clone().acquire_owned().await else {
                    this.queued.lock().await.remove(&set_id);
                    return;
                };
                let post = match this.api.forum_topic(topic).await {
                    Ok(response) => response.topic.first_post_id.unwrap_or(0),
                    Err(err) => {
                        this.log
                            .debug(format!("direct: forum topic {topic} failed: {err:#}"));
                        0
                    }
                };
                this.store_post(set_id, post).await;
                this.queued.lock().await.remove(&set_id);
            });
        }
    }

    /// First forum post id of one set, looked up synchronously when needed.
    pub async fn post_id(&self, set: &Beatmapset) -> u32 {
        {
            let cache = self.cache.read().await;
            if let Some(entry) = cache.get(&set.id) {
                if entry.post_fresh() {
                    return entry.post_id;
                }
            }
        }

        let topic = set.topic_id();
        if topic == 0 || !self.api.configured() {
            return 0;
        }

        let post = match tokio::time::timeout(POST_TIMEOUT, self.api.forum_topic(topic)).await {
            Ok(Ok(response)) => response.topic.first_post_id.unwrap_or(0),
            Ok(Err(err)) => {
                self.log
                    .debug(format!("direct: forum topic {topic} failed: {err:#}"));
                0
            }
            Err(_) => {
                self.log
                    .debug(format!("direct: forum topic {topic} timed out"));
                0
            }
        };
        self.store_post(set.id, post).await;
        post
    }

    async fn refresh_sizes(&self, id: u32) {
        let sizes = self.fetch_sizes(id).await;
        let mut cache = self.cache.write().await;
        let entry = cache.entry(id).or_default();
        entry.sizes_at = Some(Instant::now());
        if let Some((size, size_novid)) = sizes {
            entry.size = size;
            entry.size_novid = size_novid;
        }
    }

    async fn store_post(&self, set_id: u32, post_id: u32) {
        let mut cache = self.cache.write().await;
        let entry = cache.entry(set_id).or_default();
        entry.post_at = Some(Instant::now());
        if post_id > 0 {
            entry.post_id = post_id;
        }
    }

    /// No-video size from Hinamizawa and, for video sets, the full size from
    /// Lisek. Both mirrors answer in well under a second for a single set.
    async fn fetch_sizes(&self, id: u32) -> Option<(u64, u64)> {
        #[derive(Deserialize)]
        struct Archive {
            #[serde(default)]
            bytes: u64,
        }

        #[derive(Deserialize)]
        struct Availability {
            #[serde(default)]
            archive: Option<Archive>,
            #[serde(default)]
            video: bool,
        }

        let response = self
            .http
            .get(format!("{AVAILABILITY}/{id}/availability"))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            self.log.debug(format!(
                "direct: availability for set {id} returned {}",
                response.status()
            ));
            return None;
        }
        let availability: Availability = match response.json().await {
            Ok(value) => value,
            Err(err) => {
                self.log.debug(format!(
                    "direct: availability for set {id} is invalid: {err}"
                ));
                return None;
            }
        };
        let size_novid = availability.archive?.bytes;
        if size_novid == 0 {
            return None;
        }

        let size = if availability.video {
            self.fetch_full_size(id).await.unwrap_or(0)
        } else {
            size_novid
        };
        Some((size, size_novid))
    }

    async fn fetch_full_size(&self, id: u32) -> Option<u64> {
        for url in [
            format!("{LISEK_DOWNLOAD}/{id}"),
            format!("{OSU_DIRECT_DOWNLOAD}/{id}"),
        ] {
            let response = match self.http.head(&url).send().await {
                Ok(response) if response.status().is_success() => response,
                Ok(response) => {
                    self.log.debug(format!(
                        "direct: full size for set {id} from {url} returned {}",
                        response.status()
                    ));
                    continue;
                }
                Err(err) => {
                    self.log.debug(format!(
                        "direct: full size for set {id} from {url} failed: {err}"
                    ));
                    continue;
                }
            };
            // `Response::content_length` is empty for HEAD bodies, so read the header directly.
            if let Some(size) = response
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|bytes| *bytes > 0)
            {
                return Some(size);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_size_cache_expires_sooner_than_a_real_size() {
        let mut missing = Entry {
            sizes_at: Some(Instant::now()),
            ..Entry::default()
        };
        assert!(missing.sizes_fresh());
        missing.sizes_at = Some(Instant::now() - SIZE_RETRY - Duration::from_secs(1));
        assert!(!missing.sizes_fresh());

        let mut known = Entry {
            size: 2048,
            size_novid: 1024,
            sizes_at: Some(Instant::now() - SIZE_RETRY - Duration::from_secs(1)),
            ..Entry::default()
        };
        assert!(known.sizes_fresh());
        known.sizes_at = Some(Instant::now() - SIZE_TTL - Duration::from_secs(1));
        assert!(!known.sizes_fresh());
    }

    #[test]
    fn missing_post_ids_are_retried_after_the_short_delay() {
        let mut entry = Entry {
            post_at: Some(Instant::now()),
            ..Entry::default()
        };
        assert!(entry.post_fresh());

        entry.post_at = Some(Instant::now() - POST_RETRY - Duration::from_secs(1));
        assert!(!entry.post_fresh());

        entry.post_id = 42;
        entry.post_at = Some(Instant::now() - POST_RETRY - Duration::from_secs(1));
        assert!(entry.post_fresh());
    }

    #[test]
    fn exposes_cached_values() {
        let entry = Entry {
            size: 2048,
            size_novid: 1024,
            post_id: 7,
            ..Entry::default()
        };
        let meta = entry.meta();
        assert_eq!(meta.size, 2048);
        assert_eq!(meta.size_novid, 1024);
        assert_eq!(meta.post_id, 7);
    }
}
