use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::i18n::Lang;
use crate::mirrors::MirrorSettings;
use crate::paths;
use crate::profile::{
    normalize_domain, normalize_server_domain, Profile, RemoteServer, Service, SessionSnapshot,
};

pub const CONFIG_VERSION: u32 = 1;
pub const DEFAULT_PORT: u16 = 443;
pub const GATEWAY_DOMAIN: &str = "gateway.osu-st.local";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectSettings {
    /// OAuth application credentials from https://osu.ppy.sh/home/account/edit
    /// These are NOT the osu! account password.
    #[serde(default)]
    pub client_id: String,
    #[serde(default, with = "crate::secrets")]
    pub client_secret: String,
}

impl DirectSettings {
    pub fn is_configured(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub language: Lang,
    #[serde(default)]
    pub game_path: Option<String>,
    #[serde(default)]
    pub songs_path: Option<String>,
    #[serde(default)]
    pub import_local_replays: bool,
    #[serde(default)]
    pub local_leaderboard_by_pp: bool,
    #[serde(default)]
    pub fc_leaderboard: bool,
    #[serde(default)]
    pub profiles: Vec<Profile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) unmatched_sessions: BTreeMap<String, SessionSnapshot>,
    #[serde(default)]
    pub active_profile: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) gateway_login_owners: BTreeMap<PathBuf, String>,
    #[serde(default)]
    pub direct: DirectSettings,
    #[serde(default)]
    pub mirror: MirrorSettings,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

impl Default for AppConfig {
    fn default() -> Self {
        let profile = Profile::new("Bancho", RemoteServer::bancho(), "bancho.osu-st.local");
        Self {
            version: CONFIG_VERSION,
            language: Lang::default(),
            game_path: None,
            songs_path: None,
            import_local_replays: false,
            local_leaderboard_by_pp: false,
            fc_leaderboard: false,
            active_profile: Some(profile.id.clone()),
            gateway_login_owners: BTreeMap::new(),
            profiles: vec![profile],
            unmatched_sessions: BTreeMap::new(),
            direct: DirectSettings::default(),
            mirror: MirrorSettings::default(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        paths::config_path()
    }

    pub fn load_or_default() -> Self {
        match Self::load() {
            Ok(config) => config,
            Err(err) => {
                let backup = Self::backup_broken();
                eprintln!(
                    "config: {err:#}; using defaults{}",
                    backup
                        .map(|path| format!(", copy kept in {}", path.display()))
                        .unwrap_or_default()
                );
                Self::default()
            }
        }
    }

    /// Copies an unreadable configuration next to the original so a later save
    /// cannot destroy it silently.
    pub fn backup_broken() -> Option<PathBuf> {
        let path = Self::config_path();
        if !path.is_file() {
            return None;
        }
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let backup = path.with_file_name(format!("config.broken-{stamp}.json"));
        fs::copy(&path, &backup).ok()?;
        Some(backup)
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.is_file() {
            let mut config = Self::default();
            config.ensure_defaults();
            return Ok(config);
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut config: Self = serde_json::from_str(strip_bom(&text))
            .with_context(|| format!("cannot parse {}", path.display()))?;
        config.ensure_defaults();
        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        paths::ensure_dirs()?;
        let path = Self::config_path();
        let json = serde_json::to_string_pretty(self)?;
        crate::session::write_atomic(&path, &json)?;
        Ok(())
    }

    /// Fills in missing values and repairs broken domains/ids.
    pub fn ensure_defaults(&mut self) {
        if self.version == 0 {
            self.version = CONFIG_VERSION;
        }
        if self.profiles.is_empty() {
            let profile = Profile::new("Bancho", RemoteServer::bancho(), "bancho.osu-st.local");
            self.active_profile = Some(profile.id.clone());
            self.profiles.push(profile);
        }

        for profile in &mut self.profiles {
            if let Some(domain) = normalize_domain(&profile.domain) {
                profile.domain = domain;
            } else {
                profile.domain = format!("{}.osu-st.local", sanitize(&profile.name));
            }
            if profile.server.base_domain.trim().is_empty() {
                profile.server.base_domain = "ppy.sh".to_string();
            }
            profile.server.base_domain = normalize_server_domain(&profile.server.base_domain)
                .unwrap_or_else(|| profile.server.base_domain.trim().to_ascii_lowercase());
            profile.server.repair_builtin_identity();
        }

        if let Some(active) = &self.active_profile {
            if !self.profiles.iter().any(|p| &p.id == active) {
                self.active_profile = self.profiles.first().map(|p| p.id.clone());
            }
        } else {
            self.active_profile = self.profiles.first().map(|p| p.id.clone());
        }

        if let Some(id) = self.active_profile.clone() {
            self.activate_profile(&id);
        }

        if self.game_path.is_none() {
            if let Some(dir) = paths::detect_game_dir() {
                self.songs_path
                    .get_or_insert_with(|| dir.join("Songs").display().to_string());
                self.game_path = Some(dir.display().to_string());
            }
        }
        if self.songs_path.is_none() {
            if let Some(game) = &self.game_path {
                let songs = PathBuf::from(game).join("Songs");
                if songs.is_dir() {
                    self.songs_path = Some(songs.display().to_string());
                }
            }
        }
    }

    pub fn enabled_profiles(&self) -> Vec<&Profile> {
        self.profiles.iter().filter(|p| p.enabled).collect()
    }

    /// Normalises profile addresses that may have been edited by hand.
    ///
    /// The UI normalises a field when it loses focus, but a value can still be
    /// used earlier, for example when the user switches tabs and connects.
    /// Returns `true` when something changed.
    pub fn normalize_addresses(&mut self) -> bool {
        let mut changed = false;
        for profile in &mut self.profiles {
            if let Some(domain) = normalize_domain(&profile.domain) {
                if domain != profile.domain {
                    profile.domain = domain;
                    changed = true;
                }
            }
            if let Some(domain) = normalize_server_domain(&profile.server.base_domain) {
                if domain != profile.server.base_domain {
                    profile.server.base_domain = domain;
                    profile.server.sync_identity();
                    changed = true;
                }
            }
            let before = profile.server.id.clone();
            profile.server.repair_builtin_identity();
            if profile.server.id != before {
                changed = true;
            }

            // Service host overrides may have been pasted as full URLs too.
            let keys: Vec<String> = profile.server.overrides.keys().cloned().collect();
            for key in keys {
                let value = profile
                    .server
                    .overrides
                    .get(&key)
                    .cloned()
                    .unwrap_or_default();
                if value.trim().is_empty() {
                    profile.server.overrides.remove(&key);
                    changed = true;
                    continue;
                }
                let Some(host) = normalize_domain(&value) else {
                    continue;
                };
                let is_default = Service::from_prefix(&key)
                    .is_some_and(|service| profile.server.default_host_for(service) == host);
                if is_default {
                    profile.server.overrides.remove(&key);
                    changed = true;
                } else if host != value {
                    profile.server.overrides.insert(key, host);
                    changed = true;
                }
            }
        }
        changed
    }

    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn restore_gateway_login_owners(&mut self, previous: &Self) {
        self.gateway_login_owners
            .clone_from(&previous.gateway_login_owners);
    }

    pub fn profile_mut(&mut self, id: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    pub fn move_profile(&mut self, source: &str, target: &str, after: bool) -> bool {
        let Some(from) = self.profiles.iter().position(|profile| profile.id == source) else {
            return false;
        };
        let Some(target) = self.profiles.iter().position(|profile| profile.id == target) else {
            return false;
        };
        let insertion = target + usize::from(after);
        let to = insertion - usize::from(from < insertion);
        if from == to {
            return false;
        }
        let profile = self.profiles.remove(from);
        self.profiles.insert(to, profile);
        true
    }

    pub fn activate_profile(&mut self, id: &str) {
        if let Some(profile) = self.profile_mut(id) {
            profile.enabled = true;
            self.active_profile = Some(id.to_owned());
        }
    }

    pub fn active(&self) -> Option<&Profile> {
        self.active_profile
            .as_deref()
            .and_then(|id| self.profile(id))
    }

    pub fn active_mut(&mut self) -> Option<&mut Profile> {
        let id = self.active_profile.clone()?;
        self.profile_mut(&id)
    }

    pub fn game_dir(&self) -> Option<PathBuf> {
        self.game_path.as_ref().map(PathBuf::from)
    }

    pub fn songs_dir(&self) -> Option<PathBuf> {
        self.songs_path.as_ref().map(PathBuf::from)
    }

    pub fn add_profile(&mut self, name: &str, server: RemoteServer) -> String {
        let slug = sanitize(name);
        let mut domain = format!("{slug}.osu-st.local");
        let mut n = 2;
        while self
            .profiles
            .iter()
            .any(|p| p.domain.eq_ignore_ascii_case(&domain))
        {
            domain = format!("{slug}{n}.osu-st.local");
            n += 1;
        }
        let profile = Profile::new(name, server, domain);
        let id = profile.id.clone();
        self.profiles.push(profile);
        self.active_profile.get_or_insert(id.clone());
        id
    }

    pub fn remove_profile(&mut self, id: &str) {
        self.profiles.retain(|p| p.id != id);
        if self.active_profile.as_deref() == Some(id) {
            self.active_profile = self.profiles.first().map(|p| p.id.clone());
        }
        if self.profiles.is_empty() {
            let profile = Profile::new("Bancho", RemoteServer::bancho(), "bancho.osu-st.local");
            self.active_profile = Some(profile.id.clone());
            self.profiles.push(profile);
        }
        if let Some(id) = self.active_profile.clone() {
            self.activate_profile(&id);
        }
    }
}

/// Notepad and some editors save JSON as "UTF-8 with BOM", which serde_json
/// rejects even though the content is valid.
fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn sanitize(name: &str) -> String {
    let slug: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() || !slug.chars().any(|c| c.is_ascii_alphabetic()) {
        "profile".to_string()
    } else {
        slug
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_has_one_profile() {
        let config = AppConfig::default();
        assert_eq!(config.profiles.len(), 1);
        assert!(config.active_profile.is_some());
    }

    #[test]
    fn ignores_a_utf8_byte_order_mark() {
        let text = "\u{feff}{\"version\": 1, \"port\": 443}";
        let config: AppConfig = serde_json::from_str(strip_bom(text)).unwrap();
        assert_eq!(config.version, 1);
    }

    #[test]
    fn duplicate_domains_are_avoided() {
        let mut config = AppConfig::default();
        let first = config.profiles[0].domain.clone();
        let id = config.add_profile("Bancho", RemoteServer::bancho());
        let added = config.profile(&id).unwrap();
        assert_ne!(added.domain, first);
    }

    #[test]
    fn normalizes_profile_addresses() {
        let mut config = AppConfig::default();
        config.profiles[0].domain = "https://osu.local/".to_string();
        config.profiles[0].server.base_domain = "https://osu.ppy.sh/beatmapsets".to_string();
        assert!(config.normalize_addresses());
        assert_eq!(config.profiles[0].domain, "osu.local");
        assert_eq!(config.profiles[0].server.base_domain, "ppy.sh");
        assert_eq!(config.profiles[0].server.id, "bancho");
    }

    #[test]
    fn non_latin_names_get_readable_domains() {
        let mut config = AppConfig::default();
        let id = config.add_profile("Новый профиль 2", RemoteServer::bancho());
        let added = config.profile(&id).unwrap();
        assert!(added.domain.starts_with("profile"), "{}", added.domain);
    }
}
