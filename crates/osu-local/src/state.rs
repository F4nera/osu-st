use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use st_core::profile::{GatewayProfile, Service};
use tokio::sync::{OnceCell, RwLock};

use crate::logging::Logger;
use crate::meta::DirectMeta;
use crate::osu_api::OsuApi;
use crate::pp::MapIndex;
use crate::runtime::RuntimeConfig;

const USER_AGENT: &str = concat!("osu!ST/", env!("CARGO_PKG_VERSION"), " (gateway)");

/// The map the game last asked for a scoreboard of.
#[derive(Clone, Debug, Default)]
pub struct CurrentMap {
    /// MD5 of the `.osu` file (`osu-osz2-getscores.php?c=`).
    pub md5: String,
    /// Beatmapset id (`i`), kept for logging and future lookups.
    pub set_id: u32,
    pub mode: u8,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RuntimeConfig>,
    pub http: Client,
    pub download: Client,
    pub api: Arc<OsuApi>,
    pub log: Logger,
    /// osu!direct file sizes and forum post ids.
    pub meta: DirectMeta,
    /// User ids learned from successful Bancho logins, keyed by profile domain.
    user_ids: Arc<RwLock<HashMap<String, u32>>>,
    /// Player names seen in scoreboard requests, keyed by profile domain.
    usernames: Arc<RwLock<HashMap<String, String>>>,
    /// Last selected map, keyed by profile domain.
    current_maps: Arc<RwLock<HashMap<String, CurrentMap>>>,
    /// Lazily built index of the Songs folder.
    maps: Arc<OnceCell<Option<Arc<MapIndex>>>>,
}

impl AppState {
    pub fn new(config: RuntimeConfig) -> anyhow::Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(90))
            .build()?;
        let download = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        let log = Logger::new(&config.log_level);
        let api = Arc::new(OsuApi::new(http.clone(), config.direct.clone()));
        let meta = DirectMeta::new(api.clone(), log.clone())?;
        Ok(Self {
            config: Arc::new(config),
            http,
            download,
            api,
            log,
            meta,
            user_ids: Arc::new(RwLock::new(HashMap::new())),
            usernames: Arc::new(RwLock::new(HashMap::new())),
            current_maps: Arc::new(RwLock::new(HashMap::new())),
            maps: Arc::new(OnceCell::new()),
        })
    }

    /// The user id learned from the last successful login on this domain.
    pub async fn user_id(&self, domain: &str) -> Option<u32> {
        self.user_ids.read().await.get(domain).copied()
    }

    pub async fn set_user_id(&self, domain: &str, user_id: u32) {
        self.user_ids
            .write()
            .await
            .insert(domain.to_string(), user_id);
    }

    pub async fn username(&self, domain: &str) -> Option<String> {
        self.usernames.read().await.get(domain).cloned()
    }

    pub async fn set_username(&self, domain: &str, name: &str) {
        let name = name.trim();
        if !name.is_empty() {
            self.usernames
                .write()
                .await
                .insert(domain.to_string(), name.to_string());
        }
    }

    pub async fn current_map(&self, domain: &str) -> Option<CurrentMap> {
        self.current_maps.read().await.get(domain).cloned()
    }

    pub async fn set_current_map(&self, domain: &str, map: CurrentMap) {
        self.current_maps
            .write()
            .await
            .insert(domain.to_string(), map);
    }

    /// Builds (once) and returns the Songs index.
    ///
    /// The walk reads every `.osu` file to compute its MD5, so it runs on a
    /// blocking thread. A missing Songs folder is cached as `None`.
    pub async fn map_index(&self) -> Option<Arc<MapIndex>> {
        self.maps
            .get_or_init(|| async {
                let Some(songs) = self.config.songs.clone() else {
                    self.log
                        .warn("!pp: Songs folder is not configured, commands are disabled");
                    return None;
                };
                let log = self.log.clone();
                let display = songs.display().to_string();
                match tokio::task::spawn_blocking(move || MapIndex::build(&songs)).await {
                    Ok(index) => {
                        log.info(format!("!pp: indexed {} maps in {display}", index.len()));
                        Some(Arc::new(index))
                    }
                    Err(err) => {
                        log.warn(format!("!pp: cannot index {display}: {err}"));
                        None
                    }
                }
            })
            .await
            .clone()
    }

    /// Maps a request `Host` to a profile and a service.
    ///
    /// `c.bancho.local` -> (Bancho, profile "bancho.local"),
    /// `bancho.local`   -> (Web, same profile).
    pub fn resolve(&self, host: &str) -> Option<(Service, GatewayProfile)> {
        let host = host
            .split(':')
            .next()
            .unwrap_or(host)
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();

        for profile in &self.config.profiles {
            let domain = profile.domain.to_ascii_lowercase();
            if host == domain {
                return Some((Service::Web, profile.clone()));
            }
            if let Some(rest) = host.strip_suffix(&domain) {
                if let Some(prefix) = rest.strip_suffix('.') {
                    if let Some(service) = Service::from_prefix(prefix) {
                        return Some((service, profile.clone()));
                    }
                }
            }
        }
        None
    }
}
