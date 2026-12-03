use std::env;
use std::path::PathBuf;

use serde::Deserialize;

fn deserialize_number_input<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberInput {
        Text(String),
        Number(f64),
    }

    match Option::<NumberInput>::deserialize(deserializer)? {
        None => Ok(String::new()),
        Some(NumberInput::Text(value)) => Ok(value),
        Some(NumberInput::Number(value)) if value.is_finite() && value == 0.0 => Ok(String::new()),
        Some(NumberInput::Number(value)) if value.is_finite() => Ok(value.to_string()),
        Some(NumberInput::Number(_)) => Ok(String::new()),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct GatewayProfile {
    pub id: String,
    pub name: String,
    pub is_local: bool,
    pub osu_supporter: bool,
    /// Local `-devserver` domain used by osu!stable.
    pub domain: String,
    /// Remote host suffix, for example `ppy.sh` or `akatsuki.pw`.
    pub upstream_domain: String,
    pub local_nickname: String,
    #[serde(default, deserialize_with = "deserialize_number_input")]
    pub local_pp: String,
    #[serde(default, deserialize_with = "deserialize_number_input")]
    pub local_accuracy: String,
    #[serde(default, deserialize_with = "deserialize_number_input")]
    pub local_rank: String,
    pub local_avatar: PathBuf,
}

impl Default for GatewayProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Bancho".into(),
            is_local: false,
            osu_supporter: true,
            domain: "osu.local".into(),
            upstream_domain: "ppy.sh".into(),
            local_nickname: String::new(),
            local_pp: String::new(),
            local_accuracy: String::new(),
            local_rank: String::new(),
            local_avatar: PathBuf::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub domain: String,
    pub database_url: String,
    pub data_dir: PathBuf,
    pub beatmaps_dir: PathBuf,
    /// osu!stable's installed beatmap library used by the local `!pp` command.
    pub songs_dir: PathBuf,
    pub menu_icon_url: String,
    pub menu_onclick_url: String,
    pub welcome_message: String,
    /// Optional token required by `/admin/*` endpoints (env `ADMIN_TOKEN`).
    pub admin_token: Option<String>,
    /// osu!stable needs HTTPS; see `tls.rs`.
    pub tls_enabled: bool,
    pub tls_port: u16,
    /// Domain the client is pointed at with `-devserver <domain>`.
    pub tls_domain: String,
    /// Forward ordinary Bancho/web traffic to osu! while serving Direct locally.
    pub gateway_mode: bool,
    pub managed_local: bool,
    pub local_leaderboard_by_pp: bool,
    pub local_supporter: bool,
    pub local_status_source: String,
    pub replay_game_dir: Option<PathBuf>,
    /// Every local domain accepted by the shared TLS gateway.
    pub tls_domains: Vec<String>,
    /// Per-profile routes to their upstream osu! server.
    pub gateway_profiles: Vec<GatewayProfile>,
    /// Opaque manager-side revision for the profile data loaded at startup.
    pub gateway_profile_revision: String,
    /// Stop the gateway automatically when the osu! client it was started for
    /// exits (`OSU_AUTO_EXIT=1`, set by the manager's connect action).
    pub auto_exit: bool,
    /// Selected beatmap archive URL template (`{id}` and optional `{novideo}`).
    pub download_mirror: String,
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

impl Config {
    pub fn leaderboard_uses_score(&self, mode: i64) -> bool {
        self.has_configurable_local_leaderboard(mode) && !self.local_leaderboard_by_pp
    }

    pub fn leaderboard_displays_pp(&self, mode: i64) -> bool {
        self.has_configurable_local_leaderboard(mode) && self.local_leaderboard_by_pp
    }

    fn has_configurable_local_leaderboard(&self, mode: i64) -> bool {
        self.managed_local && matches!(mode, 0 | 4 | 8)
    }

    pub fn from_env() -> Self {
        let data_dir = env::var_os("DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_data_dir);
        let database_url = env_or(
            "DATABASE_URL",
            &format!(
                "sqlite://{}/osu.db",
                data_dir.to_string_lossy().replace('\\', "/")
            ),
        );
        let beatmaps_dir = env::var_os("BEATMAPS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("beatmaps"));
        let songs_dir = env::var_os("OSU_SONGS_DIR")
            .map(PathBuf::from)
            .unwrap_or_default();
        let domain = env_or("DOMAIN", "127.0.0.1:8080");
        let tls_domain = env_or(
            "TLS_DOMAIN",
            domain.split(':').next().unwrap_or("osu.local"),
        );
        let mut tls_domains: Vec<String> = env_or("TLS_DOMAINS", &tls_domain)
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        if !tls_domains.iter().any(|value| value == &tls_domain) {
            tls_domains.push(tls_domain.clone());
        }
        let gateway_profiles: Vec<GatewayProfile> = env::var("GATEWAY_PROFILES")
            .ok()
            .and_then(|value| serde_json::from_str(&value).ok())
            .filter(|profiles: &Vec<GatewayProfile>| !profiles.is_empty())
            .unwrap_or_else(|| {
                vec![GatewayProfile {
                    domain: tls_domain.clone(),
                    ..GatewayProfile::default()
                }]
            });

        Self {
            host: env_or("APP_HOST", "127.0.0.1"),
            port: env_or("APP_PORT", "8080").parse().unwrap_or(8080),
            domain,
            database_url,
            data_dir,
            beatmaps_dir,
            songs_dir,
            menu_icon_url: env_or("MENU_ICON_URL", "https://osu.ppy.sh/images/layout/logo.png"),
            menu_onclick_url: env_or("MENU_ONCLICK_URL", "https://osu.ppy.sh/"),
            welcome_message: env_or("WELCOME_MESSAGE", "Welcome to osu-local!"),
            admin_token: env::var("ADMIN_TOKEN")
                .ok()
                .filter(|value| !value.is_empty()),
            tls_enabled: env_or("TLS_ENABLED", "1") != "0",
            tls_port: env_or("TLS_PORT", "443").parse().unwrap_or(443),
            tls_domain,
            gateway_mode: env_or("GATEWAY_MODE", "0") == "1",
            managed_local: env_or("OSU_ST_LOCAL", "0") == "1",
            local_leaderboard_by_pp: env_or("OSU_ST_LOCAL_LEADERBOARD_BY_PP", "0") == "1",
            local_supporter: true,
            local_status_source: env_or("OSU_LOCAL_STATUS_SOURCE", ""),
            replay_game_dir: env::var_os("OSU_ST_REPLAY_GAME_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            tls_domains,
            gateway_profiles,
            gateway_profile_revision: env_or("GATEWAY_PROFILE_REVISION", ""),
            auto_exit: env_or("OSU_AUTO_EXIT", "0") == "1",
            download_mirror: env_or(
                "OSU_DIRECT_MIRROR",
                "https://mirror.hinamizawa.ai/api/v1/hinai/d/{id}{novideo}",
            ),
        }
    }

    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.domain)
    }
}

/// Keeps runtime data out of the application folder. The manager also sets
/// `DATA_DIR`, but this default makes a standalone gateway use AppData too.
fn default_data_dir() -> PathBuf {
    match env::var_os("APPDATA") {
        Some(base) => PathBuf::from(base).join("osu-direct-gateway").join("data"),
        None => PathBuf::from(".data"),
    }
}
