//! Confirmed network logins are stored separately from osu!.cfg snapshots.

#[cfg(windows)]
use std::collections::BTreeMap;
#[cfg(windows)]
use std::path::{Path, PathBuf};

#[cfg(windows)]
use serde::{Deserialize, Serialize};

use super::Credentials;
use crate::config::GatewayProfile;

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(super) struct LoginRequest {
    pub host: String,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

#[cfg(windows)]
#[derive(Deserialize, Serialize)]
struct SavedLogin {
    upstream_domain: String,
    login: Credentials,
    #[serde(default)]
    request: Option<LoginRequest>,
}

#[cfg(windows)]
type Logins = BTreeMap<String, SavedLogin>;

#[cfg(windows)]
fn cache_path() -> PathBuf {
    crate::config::Config::from_env()
        .data_dir
        .join("profile-wire-logins.dpapi")
}

#[cfg(windows)]
fn load(path: &Path) -> anyhow::Result<Logins> {
    if path.try_exists()? {
        Ok(serde_json::from_str(
            &st_core::secrets::read_protected_file(path)?,
        )?)
    } else {
        Ok(Logins::new())
    }
}

#[cfg(windows)]
pub(super) fn for_profile(profile: &GatewayProfile, expected_name: &str) -> Option<LoginRequest> {
    let mut logins = load(&cache_path()).ok()?;
    let saved = logins.remove(&profile.id)?;
    if saved.upstream_domain != profile.upstream_domain
        || !saved.login.0.eq_ignore_ascii_case(expected_name)
    {
        return None;
    }
    let request = saved.request?;
    let main_host = format!("c.{}", profile.upstream_domain);
    (request.host == main_host
        || (profile.upstream_domain == "ppy.sh" && request.host == "ce.ppy.sh"))
        .then_some(request)
}

#[cfg(not(windows))]
pub(super) fn for_profile(_profile: &GatewayProfile, _expected_name: &str) -> Option<LoginRequest> {
    None
}

#[cfg(windows)]
pub(super) fn remember(profile: &GatewayProfile, login: &Credentials, request: &LoginRequest) {
    if profile.id.is_empty() {
        return;
    }
    let save = || -> anyhow::Result<()> {
        let path = cache_path();
        let mut logins = load(&path)?;
        logins.insert(
            profile.id.clone(),
            SavedLogin {
                upstream_domain: profile.upstream_domain.clone(),
                login: login.clone(),
                request: Some(request.clone()),
            },
        );
        st_core::secrets::write_protected_file(&path, &serde_json::to_string(&logins)?)
    };
    if save().is_err() {
        super::trace(format_args!("could not save the confirmed profile login"));
    }
}

#[cfg(not(windows))]
pub(super) fn remember(_profile: &GatewayProfile, _login: &Credentials, _request: &LoginRequest) {}
