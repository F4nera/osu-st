use std::env;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use st_core::cert;
use st_core::config::DirectSettings;
use st_core::mirrors::{MirrorId, MirrorSettings};
use st_core::profile::{normalize_domain, GatewayProfile};

/// Configuration assembled by the manager and passed via environment
/// variables when `osu-gate.exe` is spawned.
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub port: u16,
    pub profiles: Vec<GatewayProfile>,
    pub songs: Option<PathBuf>,
    pub direct: DirectSettings,
    pub mirror: MirrorSettings,
    pub cert: PathBuf,
    pub key: PathBuf,
    /// Game process: the gateway exits when it disappears.
    pub watch_game: bool,
    /// Manager process: safety net for a crashed manager.
    pub parent_pid: Option<u32>,
    pub log_level: String,
}

impl RuntimeConfig {
    pub fn from_env() -> Result<Self> {
        let profiles_json = env::var("OSU_ST_PROFILES")
            .context("OSU_ST_PROFILES is not set (gateway must be started by the manager)")?;
        let mut profiles: Vec<GatewayProfile> = serde_json::from_str(&profiles_json)
            .context("OSU_ST_PROFILES contains invalid JSON")?;

        for profile in &mut profiles {
            match normalize_domain(&profile.domain) {
                Some(domain) => profile.domain = domain,
                None => bail!("invalid local domain: {}", profile.domain),
            }
        }
        if profiles.is_empty() {
            bail!("OSU_ST_PROFILES is empty");
        }

        let port = env::var("OSU_ST_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(443);

        let direct = DirectSettings {
            client_id: env::var("OSU_ST_OAUTH_ID").unwrap_or_default(),
            client_secret: env::var("OSU_ST_OAUTH_SECRET").unwrap_or_default(),
        };

        let mirror_key = env::var("OSU_ST_MIRROR").unwrap_or_else(|_| "osu_direct".to_string());
        let selected = MirrorId::from_key(&mirror_key).unwrap_or_default();
        let mirror = MirrorSettings {
            selected,
            custom_template: env::var("OSU_ST_MIRROR_TEMPLATE").unwrap_or_default(),
        };

        let cert_paths = cert::paths();
        let cert = env::var("OSU_ST_TLS_CERT")
            .map(PathBuf::from)
            .unwrap_or(cert_paths.leaf_cert);
        let key = env::var("OSU_ST_TLS_KEY")
            .map(PathBuf::from)
            .unwrap_or(cert_paths.leaf_key);

        Ok(Self {
            port,
            profiles,
            songs: env::var("OSU_ST_SONGS").ok().map(PathBuf::from),
            direct,
            mirror,
            cert,
            key,
            watch_game: env::var("OSU_ST_WATCH_GAME").as_deref() == Ok("1"),
            parent_pid: env::var("OSU_ST_PARENT_PID")
                .ok()
                .and_then(|value| value.parse().ok()),
            log_level: env::var("OSU_ST_LOG").unwrap_or_else(|_| "info".to_string()),
        })
    }
}
