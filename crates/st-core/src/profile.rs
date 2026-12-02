use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// A service name that osu!stable prepends to the devserver domain.
///
/// With `-devserver example.test` the game talks to `c.example.test`,
/// `c4.example.test`, `ce.example.test`, `osu.example.test`,
/// `b.example.test` and `a.example.test`. `assets` is not used by stable
/// itself but is forwarded anyway so skins/avatars keep working if a server
/// relies on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    Bancho,
    Bancho4,
    BanchoEvent,
    Web,
    Api,
    Notify,
    Beatmaps,
    Avatars,
    Assets,
}

impl Service {
    pub const ALL: [Service; 9] = [
        Service::Bancho,
        Service::Bancho4,
        Service::BanchoEvent,
        Service::Web,
        Service::Api,
        Service::Notify,
        Service::Beatmaps,
        Service::Avatars,
        Service::Assets,
    ];

    pub fn prefix(self) -> &'static str {
        match self {
            Service::Bancho => "c",
            Service::Bancho4 => "c4",
            Service::BanchoEvent => "ce",
            Service::Web => "osu",
            Service::Api => "api",
            Service::Notify => "notify",
            Service::Beatmaps => "b",
            Service::Avatars => "a",
            Service::Assets => "assets",
        }
    }

    pub fn from_prefix(prefix: &str) -> Option<Self> {
        match prefix {
            "c" => Some(Service::Bancho),
            "c4" => Some(Service::Bancho4),
            "ce" => Some(Service::BanchoEvent),
            "osu" => Some(Service::Web),
            "api" => Some(Service::Api),
            "notify" => Some(Service::Notify),
            "b" => Some(Service::Beatmaps),
            "a" => Some(Service::Avatars),
            "assets" => Some(Service::Assets),
            _ => None,
        }
    }
}

/// A remote osu! server (Bancho, Akatsuki, ...).
///
/// `base_domain` is used to build service hosts: `c.<base>`, `osu.<base>`, ...
/// Individual services can be overridden through `overrides` when a server
/// does not follow that pattern.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteServer {
    pub id: String,
    pub name: String,
    pub base_domain: String,
    #[serde(default)]
    pub overrides: BTreeMap<String, String>,
}

impl RemoteServer {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        base_domain: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            base_domain: base_domain.into(),
            overrides: BTreeMap::new(),
        }
    }

    pub fn bancho() -> Self {
        Self::new("bancho", "Bancho (osu!)", "ppy.sh")
    }

    pub fn supports_map_status(&self) -> bool {
        matches!(
            self.base_domain.as_str(),
            "ppy.sh" | "akatsuki.gg" | "ussr.pl"
        )
    }

    pub fn akatsuki() -> Self {
        Self::new("akatsuki", "Akatsuki", "akatsuki.gg")
    }

    pub fn builtin() -> Vec<Self> {
        vec![Self::bancho(), Self::akatsuki()]
    }

    /// Updates the display name and id after the user edits the base domain.
    pub fn sync_identity(&mut self) {
        if self.base_domain.eq_ignore_ascii_case("ppy.sh") {
            self.id = "bancho".to_string();
            self.name = "Bancho (osu!)".to_string();
        } else if self.base_domain.eq_ignore_ascii_case("akatsuki.gg") {
            self.id = "akatsuki".to_string();
            self.name = "Akatsuki".to_string();
        } else {
            self.id = "custom".to_string();
            self.name = self.base_domain.clone();
        }
    }

    pub fn host_for(&self, service: Service) -> String {
        if let Some(host) = self.overrides.get(service.prefix()) {
            if !host.trim().is_empty() {
                return host.trim().to_ascii_lowercase();
            }
        }
        self.default_host_for(service)
    }

    /// The host that would be used without an explicit override.
    pub fn default_host_for(&self, service: Service) -> String {
        match service {
            // osu!stable may try the secondary Bancho hosts first. Most
            // private servers only run `c.`; `c4.` and `ce.` often do not
            // resolve at all, so fall back to the primary Bancho host.
            Service::Bancho4 => format!("c.{}", self.base_domain),
            Service::Api => format!("osu.{}", self.base_domain),
            Service::BanchoEvent if !self.is_bancho() => format!("c.{}", self.base_domain),
            _ => format!("{}.{}", service.prefix(), self.base_domain),
        }
    }

    /// Sets or clears one service host override.
    ///
    /// Empty values and values equal to the default host remove the override,
    /// so the configuration stays clean when a server follows the usual
    /// `c.<base>` / `osu.<base>` layout.
    pub fn set_override(&mut self, service: Service, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            self.overrides.remove(service.prefix());
            return;
        }
        let host = normalize_domain(value).unwrap_or_else(|| value.to_ascii_lowercase());
        if host == self.default_host_for(service) {
            self.overrides.remove(service.prefix());
        } else {
            self.overrides.insert(service.prefix().to_string(), host);
        }
    }

    /// Service hosts that are set but are not valid hostnames.
    pub fn invalid_overrides(&self) -> Vec<(Service, String)> {
        Service::ALL
            .into_iter()
            .filter_map(|service| {
                let value = self.overrides.get(service.prefix())?;
                if value.trim().is_empty() || normalize_domain(value).is_some() {
                    None
                } else {
                    Some((service, value.clone()))
                }
            })
            .collect()
    }

    /// Bancho is the only server that has its own `ce.` and `c4.` hosts.
    ///
    /// The stored `id` can be stale after the user edits the address, so the
    /// base domain is the source of truth here.
    pub fn is_bancho(&self) -> bool {
        self.base_domain.eq_ignore_ascii_case("ppy.sh")
    }

    /// Repairs a stale built-in identity after the address was edited or the
    /// configuration was written by an older version.
    ///
    /// Custom server names are left alone: only profiles that still carry the
    /// built-in `bancho`/`akatsuki` id are touched.
    pub fn repair_builtin_identity(&mut self) {
        let expected = if self.base_domain.eq_ignore_ascii_case("ppy.sh") {
            "bancho"
        } else if self.base_domain.eq_ignore_ascii_case("akatsuki.gg") {
            "akatsuki"
        } else {
            return;
        };
        if self.id != expected {
            self.sync_identity();
        }
    }
}

/// Values that are only shown in the local client.
///
/// They never become the server-side account: the gateway only rewrites
/// display responses and keeps authentication/score submission untouched.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DisplayOverride {
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub pp: Option<u32>,
    #[serde(default)]
    pub accuracy: Option<f32>,
    #[serde(default)]
    pub rank: Option<u32>,
    #[serde(default)]
    pub level: Option<f32>,
    /// Path to a local avatar file (png/jpg/gif).
    #[serde(default)]
    pub avatar: Option<String>,
    /// osu! user id whose avatar should be replaced. Stable requests avatars
    /// as `a.<domain>/<id>`, so without an id the file cannot be matched.
    #[serde(default)]
    pub avatar_user_id: Option<u32>,
}

impl DisplayOverride {
    pub fn is_empty(&self) -> bool {
        self.nickname.is_empty()
            && self.pp.is_none()
            && self.accuracy.is_none()
            && self.rank.is_none()
            && self.level.is_none()
            && self.avatar.is_none()
    }

    /// True when the Bancho packet stream needs rewriting.
    pub fn has_bancho_overrides(&self) -> bool {
        !self.nickname.trim().is_empty()
            || self.pp.is_some()
            || self.accuracy.is_some()
            || self.rank.is_some()
            || self.level.is_some()
    }
}

/// Snapshot of the credentials osu!stable keeps in `osu!.cfg`.
///
/// The values are copied verbatim (the game may store a hash/token in the
/// password field), which lets osu!ST switch logins between profiles without
/// knowing how the game encodes them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default, with = "crate::secrets::optional")]
    pub password: Option<String>,
    #[serde(default)]
    pub saved_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalServer {
    pub nickname: String,
    #[serde(default, with = "crate::secrets::optional")]
    pub password: Option<String>,
    pub avatar: Option<String>,
    pub status_source: Option<String>,
}

impl LocalServer {
    pub fn credentials(&self) -> Option<(&str, &str)> {
        let nickname = self.nickname.trim();
        let password = self.password.as_deref()?;
        (!nickname.is_empty() && !nickname.contains(['\r', '\n']) && !password.is_empty())
            .then_some((nickname, password))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    /// Local domain passed to the game via `-devserver`.
    pub domain: String,
    pub server: RemoteServer,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub osu_supporter: bool,
    #[serde(default)]
    pub display: DisplayOverride,
    #[serde(default)]
    pub session: Option<SessionSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalServer>,
}

fn default_true() -> bool {
    true
}

impl Profile {
    pub fn new(name: impl Into<String>, server: RemoteServer, domain: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            id: new_id(&name),
            name,
            domain: domain.into(),
            server,
            enabled: true,
            osu_supporter: false,
            display: DisplayOverride::default(),
            session: None,
            local: None,
        }
    }

    /// Every hostname that must resolve to 127.0.0.1 for this profile.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = Vec::with_capacity(Service::ALL.len() + 1);
        hosts.push(self.domain.clone());
        for service in Service::ALL {
            hosts.push(format!("{}.{}", service.prefix(), self.domain));
        }
        hosts
    }

    pub fn avatar_user_id(&self) -> Option<u32> {
        self.display.avatar_user_id
    }
}

/// The subset of a profile that is handed to `osu-gate.exe`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayProfile {
    pub domain: String,
    pub server: RemoteServer,
    #[serde(default)]
    pub display: DisplayOverride,
}

impl From<&Profile> for GatewayProfile {
    fn from(profile: &Profile) -> Self {
        Self {
            domain: profile.domain.clone(),
            server: profile.server.clone(),
            display: profile.display.clone(),
        }
    }
}

/// Validates and normalises a local domain.
///
/// Accepts user input such as `https://Bancho.Example.test/` and returns
/// `bancho.example.test`. A dot is required so the domain is not mistaken for
/// a bare service prefix.
pub fn normalize_domain(input: &str) -> Option<String> {
    let mut value = input.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_prefix("https://") {
        value = rest.to_string();
    } else if let Some(rest) = value.strip_prefix("http://") {
        value = rest.to_string();
    }
    let value = value
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string();

    if value.is_empty() || value.len() > 190 || !value.contains('.') {
        return None;
    }
    for label in value.split('.') {
        if label.is_empty()
            || label.len() > 63
            || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return None;
        }
    }
    Some(value)
}

/// Normalises a remote server address.
///
/// In addition to [`normalize_domain`], a leading `osu.` label is removed:
/// `https://osu.ppy.sh/beatmapsets` becomes `ppy.sh`. The prefix is kept when
/// removing it would leave a single-label host (for example `osu.local`).
pub fn normalize_server_domain(input: &str) -> Option<String> {
    let domain = normalize_domain(input)?;
    if let Some(rest) = domain.strip_prefix("osu.") {
        if rest.contains('.') {
            return Some(rest.to_string());
        }
    }
    Some(domain)
}

fn new_id(name: &str) -> String {
    let slug: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "profile" } else { slug };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{slug}-{:x}", nanos as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_domains() {
        assert_eq!(
            normalize_domain("https://Bancho.Example.test/").as_deref(),
            Some("bancho.example.test")
        );
        assert_eq!(
            normalize_domain("bancho.local:443").as_deref(),
            Some("bancho.local")
        );
        assert_eq!(normalize_domain("bancho"), None);
        assert_eq!(normalize_domain("bad domain.test"), None);
    }

    #[test]
    fn normalizes_server_addresses() {
        assert_eq!(
            normalize_server_domain("https://osu.ppy.sh/beatmapsets").as_deref(),
            Some("ppy.sh")
        );
        assert_eq!(
            normalize_server_domain("osu.akatsuki.gg").as_deref(),
            Some("akatsuki.gg")
        );
        assert_eq!(normalize_server_domain("ppy.sh").as_deref(), Some("ppy.sh"));
        assert_eq!(
            normalize_server_domain("osu.local").as_deref(),
            Some("osu.local")
        );
    }

    #[test]
    fn builds_service_hosts() {
        let server = RemoteServer::bancho();
        assert_eq!(server.host_for(Service::Bancho), "c.ppy.sh");
        assert_eq!(server.host_for(Service::Bancho4), "c.ppy.sh");
        assert_eq!(server.host_for(Service::BanchoEvent), "ce.ppy.sh");
        assert_eq!(server.host_for(Service::Web), "osu.ppy.sh");
        let profile = Profile::new("Test", server, "test.local");
        assert!(profile.hosts().contains(&"c.test.local".to_string()));
        assert!(profile.hosts().contains(&"ce.test.local".to_string()));
    }

    #[test]
    fn secondary_bancho_hosts_fall_back_to_c_for_private_servers() {
        let server = RemoteServer::akatsuki();
        assert_eq!(server.host_for(Service::Bancho), "c.akatsuki.gg");
        assert_eq!(server.host_for(Service::Bancho4), "c.akatsuki.gg");
        assert_eq!(server.host_for(Service::BanchoEvent), "c.akatsuki.gg");
    }

    #[test]
    fn explicit_service_overrides_win() {
        let mut server = RemoteServer::akatsuki();
        server
            .overrides
            .insert("c".to_string(), "bancho.example.test".to_string());
        assert_eq!(server.host_for(Service::Bancho), "bancho.example.test");
        assert_eq!(server.host_for(Service::Bancho4), "c.akatsuki.gg");
    }

    #[test]
    fn set_override_normalizes_and_clears_defaults() {
        let mut server = RemoteServer::akatsuki();
        assert_eq!(server.default_host_for(Service::Web), "osu.akatsuki.gg");

        server.set_override(Service::Bancho, "https://Bancho.Example.test/path");
        assert_eq!(
            server.overrides.get("c").map(String::as_str),
            Some("bancho.example.test")
        );
        assert_eq!(server.host_for(Service::Bancho), "bancho.example.test");

        server.set_override(Service::Bancho, "c.akatsuki.gg");
        assert!(!server.overrides.contains_key("c"));

        server.set_override(Service::Bancho, "   ");
        assert!(!server.overrides.contains_key("c"));

        server.set_override(Service::Web, "bad host");
        assert_eq!(server.host_for(Service::Web), "bad host");
        assert_eq!(server.invalid_overrides().len(), 1);
    }
}
