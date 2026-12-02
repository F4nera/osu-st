use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{AppConfig, GATEWAY_DOMAIN};
use crate::profile::{normalize_domain, Profile, SessionSnapshot};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CfgValues {
    pub username: Option<String>,
    pub password: Option<String>,
    endpoint: String,
}

pub fn cfg_path(game_dir: &Path) -> Result<Option<PathBuf>> {
    let expected = std::env::var("USERNAME")
        .ok()
        .map(|name| format!("osu!.{name}.cfg"));
    let mut candidates = Vec::new();
    for entry in fs::read_dir(game_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !entry.file_type()?.is_file()
            || !name.starts_with("osu!.")
            || !name.ends_with(".cfg")
            || name == "osu!.cfg"
        {
            continue;
        }
        if expected
            .as_ref()
            .is_some_and(|value| name.eq_ignore_ascii_case(value))
        {
            return Ok(Some(entry.path()));
        }
        candidates.push(entry.path());
    }
    match candidates.len() {
        0 => {
            let legacy = game_dir.join("osu!.cfg");
            Ok(legacy.is_file().then_some(legacy))
        }
        1 => Ok(candidates.pop()),
        _ => anyhow::bail!(
            "Cannot identify the active osu! user configuration in {}",
            game_dir.display()
        ),
    }
}

pub struct SessionChange {
    path: PathBuf,
    original: String,
    replacement: String,
    pub retained_unmatched_login: bool,
}

impl SessionChange {
    pub fn apply(&self, backups: &Path) -> Result<()> {
        let backup = backup_path(&self.path, backups)?;
        if !backup.try_exists()? {
            save_backup(&backup, self.original.as_bytes())?;
        }
        edit_game_config(&self.path, &self.original, &self.replacement)
    }

    pub fn restore(self) -> Result<()> {
        edit_game_config(&self.path, &self.replacement, &self.original)
    }
}

fn backup_path(config: &Path, backups: &Path) -> Result<PathBuf> {
    let parent = config
        .parent()
        .context("osu! config has no parent directory")?;
    let installation = fs::canonicalize(parent)?;
    let id = sha256_hex(installation.as_os_str().as_encoded_bytes());
    let name = config.file_name().context("osu! config has no file name")?;
    Ok(backups.join(id).join(name).with_extension("cfg.osu-st.bak"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn save_backup(path: &Path, contents: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().context("backup has no parent directory")?)?;
    write_atomic_bytes(path, contents)
}

fn migrate_backup(config: &Path, backups: &Path) -> Result<()> {
    let old = config.with_extension("cfg.osu-st.bak");
    let contents = match fs::read(&old) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let backup = backup_path(config, backups)?;
    let destination = match fs::read(&backup) {
        Ok(existing) if existing == contents => backup,
        Ok(_) => backup.with_extension(format!("legacy-{}.bak", sha256_hex(&contents))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => backup,
        Err(err) => return Err(err.into()),
    };
    if !destination.try_exists()? {
        save_backup(&destination, &contents)?;
    }
    anyhow::ensure!(
        fs::read(&destination)? == contents,
        "backup verification failed for {}",
        destination.display()
    );
    match fs::remove_file(&old) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("cannot remove migrated backup {}", old.display()))
        }
    }
}

fn edit_game_config(path: &Path, expected: &str, replacement: &str) -> Result<()> {
    let edit = || -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Keep other processes from writing or replacing the config during the edit.
            options.share_mode(0);
        }
        let mut file = options.open(path)?;
        let mut actual = String::new();
        file.read_to_string(&mut actual)?;
        anyhow::ensure!(
            actual == expected,
            "osu! config changed before it could be updated"
        );
        let mut write = |text: &str| -> std::io::Result<()> {
            file.rewind()?;
            file.write_all(text.as_bytes())?;
            file.set_len(text.len() as u64)?;
            file.sync_all()
        };
        if let Err(err) = write(replacement) {
            write(expected)
                .with_context(|| format!("write failed ({err}); rollback also failed"))?;
            return Err(err.into());
        }
        Ok(())
    };
    // The game and AppData can be on different volumes, so a staged rename
    // from AppData is unavailable. Edit only the existing config in place.
    edit().with_context(|| format!("cannot update {}", path.display()))
}

/// Stages the credential switch so the manager can save snapshots before changing the game config.
pub fn prepare(
    config: &mut AppConfig,
    game_dir: &Path,
    target: &Profile,
    backups: &Path,
) -> Result<Option<SessionChange>> {
    prepare_with_password_encoder(
        config,
        game_dir,
        target,
        backups,
        crate::secrets::stable_password,
    )
}

fn prepare_with_password_encoder(
    config: &mut AppConfig,
    game_dir: &Path,
    target: &Profile,
    backups: &Path,
    encode: impl FnOnce(&str, Option<&str>) -> Result<String>,
) -> Result<Option<SessionChange>> {
    let Some(path) = cfg_path(game_dir)? else {
        anyhow::ensure!(
            target.session.is_none() && target.local.is_none(),
            "Cannot restore login without an osu! user configuration"
        );
        return Ok(None);
    };
    migrate_backup(&path, backups)
        .with_context(|| format!("cannot migrate the backup for {}", path.display()))?;
    let original =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let current = parse(&original);
    let endpoint = normalize_domain(
        current
            .endpoint
            .split(['?', '#'])
            .next()
            .unwrap_or_default(),
    );
    let config_key = fs::canonicalize(&path)?;
    let shared_endpoint = endpoint.as_deref() == Some(GATEWAY_DOMAIN);
    let local_owner = if shared_endpoint {
        let recorded = config
            .gateway_login_owners
            .get(&config_key)
            .and_then(|id| config.profile(id));
        // The shared endpoint identifies the gateway, not an account. A
        // complete saved login can identify the profile even if the cached
        // owner refers to an earlier launch.
        let mut matched = config.profiles.iter().filter(|profile| {
            profile.local.is_none()
                && profile.session.as_ref().is_some_and(|saved| {
                    current
                        .username
                        .as_deref()
                        .zip(saved.username.as_deref())
                        .is_some_and(|(current, saved)| current.eq_ignore_ascii_case(saved))
                        && current
                            .password
                            .as_deref()
                            .zip(saved.password.as_deref())
                            .is_some_and(|(current, saved)| {
                                crate::secrets::same_stable_password(current, saved)
                            })
                })
        });
        match (matched.next(), matched.next()) {
            (Some(owner), None) => Some(owner),
            _ => recorded,
        }
    } else {
        config.profiles.iter().find(|profile| {
            profile.local.is_none()
                && endpoint.is_some()
                && normalize_domain(&profile.domain) == endpoint
        })
    };
    let mut remote_owners = config.profiles.iter().filter(|profile| {
        if profile.local.is_some() {
            return false;
        }
        let base = profile.server.base_domain.as_str();
        endpoint.as_deref() == Some(base)
            || endpoint.as_deref()
                == Some(
                    profile
                        .server
                        .host_for(crate::profile::Service::Web)
                        .as_str(),
                )
            || (current.endpoint.is_empty() && profile.server.is_bancho())
    });
    let owner = local_owner.or_else(|| {
        let first = remote_owners.next()?;
        remote_owners.next().is_none().then_some(first)
    });
    let owner_id = owner.map(|profile| profile.id.clone());
    let current_snapshot =
        (current.username.is_some() || current.password.is_some()).then(|| SessionSnapshot {
            username: current.username.clone(),
            password: current.password.clone(),
            saved_at: Some(chrono::Utc::now().to_rfc3339()),
        });
    let retained_unmatched_login = owner_id.is_none() && current_snapshot.is_some();
    if retained_unmatched_login {
        if let Some(snapshot) = &current_snapshot {
            let key = endpoint.unwrap_or_else(|| current.endpoint.clone());
            config.unmatched_sessions.insert(key, snapshot.clone());
        }
    }

    let mut saved = config.profile(&target.id).unwrap_or(target).session.clone();
    if let Some(owner_id) = &owner_id {
        let saved_owner = config
            .profile(owner_id)
            .and_then(|owner| owner.session.as_ref());
        let previous_complete = saved_owner.filter(|saved| saved.password.is_some());
        let snapshot =
            if current.password.is_none() && (shared_endpoint || updater_reset(game_dir, &path)) {
                previous_complete.cloned().or(current_snapshot)
            } else {
                current_snapshot
            };
        if *owner_id == target.id {
            saved = snapshot.clone();
        }
        if let Some(profile) = config.profile_mut(owner_id).filter(|p| p.local.is_none()) {
            profile.session = snapshot;
        }
    }

    // Only transfer an archived login to a profile with the same local address.
    if target.local.is_none() && saved.is_none() && owner_id.as_deref() != Some(target.id.as_str())
    {
        if let Some(domain) = normalize_domain(&target.domain) {
            saved = config.unmatched_sessions.remove(&domain);
            if let Some(profile) = config.profile_mut(&target.id) {
                profile.session = saved.clone();
            }
        }
    }

    if let Some(local) = &target.local {
        let (username, password) = local
            .credentials()
            .context("missing local login credentials")?;
        let hash = format!("{:x}", md5::compute(password));
        let previous = (owner_id.as_deref() == Some(target.id.as_str())
            && current.username.as_deref() == Some(username))
        .then_some(current.password.as_deref())
        .flatten();
        saved = Some(SessionSnapshot {
            username: Some(username.to_owned()),
            password: Some(
                encode(&hash, previous).context("could not encode the local osu! login")?,
            ),
            saved_at: None,
        });
    }

    let replacement = replace(
        &original,
        saved
            .as_ref()
            .and_then(|value| value.username.as_deref())
            .unwrap_or_default(),
        saved
            .as_ref()
            .and_then(|value| value.password.as_deref())
            .unwrap_or_default(),
        GATEWAY_DOMAIN,
    );
    config
        .gateway_login_owners
        .insert(config_key, target.id.clone());
    if replacement == original {
        return Ok(None);
    }
    Ok(Some(SessionChange {
        path,
        original,
        replacement,
        retained_unmatched_login,
    }))
}

fn updater_reset(game_dir: &Path, config: &Path) -> bool {
    if game_dir.join(".require_update").is_file() {
        return true;
    }
    let log = game_dir.join("Logs").join("update_success.log");
    match (
        fs::metadata(log).and_then(|file| file.modified()),
        fs::metadata(config).and_then(|file| file.modified()),
    ) {
        (Ok(updated), Ok(configured)) => updated > configured,
        _ => false,
    }
}

pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    write_atomic_bytes(path, text.as_bytes())
}

pub fn write_atomic_bytes(path: &Path, contents: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let (temp, mut file) = loop {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("{}.{sequence}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    };
    let result = file.write_all(contents).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("cannot replace {}", path.display()))
}

fn parse(text: &str) -> CfgValues {
    let mut values = CfgValues::default();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Username" => values.username = (!value.is_empty()).then(|| value.to_string()),
            "Password" => values.password = (!value.is_empty()).then(|| value.to_string()),
            "CredentialEndpoint" => values.endpoint = value.to_string(),
            _ => {}
        }
    }
    values
}

fn replace(text: &str, username: &str, password: &str, endpoint: &str) -> String {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let (bom, body) = text
        .strip_prefix('\u{feff}')
        .map_or(("", text), |body| ("\u{feff}", body));
    let mut fields = [
        ("Username", Some(username)),
        ("Password", Some(password)),
        ("CredentialEndpoint", Some(endpoint)),
    ];
    let mut out = String::from(bom);
    for line in body.split_inclusive('\n') {
        let key = line.split_once('=').map(|(key, _)| key.trim());
        match fields.iter_mut().find(|(name, _)| Some(*name) == key) {
            Some((name, value)) => {
                if let Some(value) = value.take() {
                    out.push_str(&format!("{name} = {value}{newline}"));
                }
            }
            None => out.push_str(line),
        }
    }
    for (name, value) in fields {
        if let Some(value) = value {
            if !out.is_empty() && !out.ends_with(['\n', '\u{feff}']) {
                out.push_str(newline);
            }
            out.push_str(&format!("{name} = {value}{newline}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_profiles_and_can_roll_back_the_game_config() {
        use crate::profile::RemoteServer;

        let root = std::env::temp_dir().join(format!("osu-st-session-{}", std::process::id()));
        let fixture = root.join("game");
        let backups = root.join("backups");
        fs::create_dir_all(&fixture).unwrap();
        let path = fixture.join("osu!.cfg");
        let mut config = AppConfig::default();
        let bancho = config.profiles[0].clone();
        let akatsuki = Profile::new("Akatsuki", RemoteServer::akatsuki(), "akatsuki.test.local");
        config.profiles.push(akatsuki.clone());
        let original = replace("", "bancho-user", "bancho-token", &bancho.domain);
        fs::write(&path, &original).unwrap();

        let change = prepare(&mut config, &fixture, &akatsuki, &backups)
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        change.apply(&backups).unwrap();
        let prepared = parse(&fs::read_to_string(&path).unwrap());
        assert_eq!(prepared.username, None);
        assert_eq!(prepared.password, None);
        assert_eq!(prepared.endpoint, GATEWAY_DOMAIN);
        assert_eq!(
            config.profiles[0]
                .session
                .as_ref()
                .unwrap()
                .username
                .as_deref(),
            Some("bancho-user")
        );

        change.restore().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            fs::read_to_string(backup_path(&path, &backups).unwrap()).unwrap(),
            original
        );
        assert_eq!(fs::read_dir(&fixture).unwrap().count(), 1);

        prepare(&mut config, &fixture, &akatsuki, &backups)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        fs::write(
            &path,
            replace("", "akatsuki-user", "akatsuki-token", GATEWAY_DOMAIN),
        )
        .unwrap();
        prepare(&mut config, &fixture, &bancho, &backups)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        assert_eq!(
            parse(&fs::read_to_string(&path).unwrap())
                .password
                .as_deref(),
            Some("bancho-token")
        );
        assert_eq!(
            config
                .profile(&akatsuki.id)
                .unwrap()
                .session
                .as_ref()
                .unwrap()
                .password
                .as_deref(),
            Some("akatsuki-token")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn archives_a_legacy_login_and_starts_the_selected_profile() {
        use crate::profile::RemoteServer;

        let root = std::env::temp_dir().join(format!("osu-st-unmatched-{}", std::process::id()));
        let fixture = root.join("game");
        let backups = root.join("backups");
        fs::create_dir_all(&fixture).unwrap();
        let path = fixture.join("osu!.cfg");
        let mut config = AppConfig::default();
        let bancho = config.profiles[0].clone();
        let original = replace("", "legacy-user", "legacy-token", "ussr.osu.local");
        fs::write(&path, &original).unwrap();
        let old_backup = path.with_extension("cfg.osu-st.bak");
        let backup_contents = b"earlier settings\r\n";
        fs::write(&old_backup, backup_contents).unwrap();

        let change = prepare(&mut config, &fixture, &bancho, &backups)
            .unwrap()
            .unwrap();
        assert!(change.retained_unmatched_login);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!old_backup.exists());
        change.apply(&backups).unwrap();

        let prepared = parse(&fs::read_to_string(&path).unwrap());
        assert_eq!(prepared.endpoint, GATEWAY_DOMAIN);
        assert_eq!(prepared.password, None);
        assert_eq!(
            config.unmatched_sessions["ussr.osu.local"]
                .password
                .as_deref(),
            Some("legacy-token")
        );

        let legacy = Profile::new(
            "USSR",
            RemoteServer::new("ussr", "USSR", "ussr.pl"),
            "ussr.osu.local",
        );
        config.profiles.push(legacy.clone());
        prepare(&mut config, &fixture, &legacy, &backups)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        let recovered = parse(&fs::read_to_string(&path).unwrap());
        assert_eq!(recovered.endpoint, GATEWAY_DOMAIN);
        assert_eq!(recovered.password.as_deref(), Some("legacy-token"));
        assert!(config.unmatched_sessions.is_empty());

        assert_eq!(
            fs::read(backup_path(&path, &backups).unwrap()).unwrap(),
            backup_contents
        );
        assert_eq!(fs::read_dir(&fixture).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_login_does_not_replace_the_saved_bancho_session() {
        use crate::profile::{LocalServer, RemoteServer};

        let root =
            std::env::temp_dir().join(format!("osu-st-local-session-{}", std::process::id()));
        let fixture = root.join("game");
        let backups = root.join("backups");
        fs::create_dir_all(&fixture).unwrap();
        let path = fixture.join("osu!.cfg");
        let mut config = AppConfig::default();
        let bancho = config.profiles[0].clone();
        let mut local = Profile::new("Local", RemoteServer::bancho(), "test.osu-st.local");
        local.local = Some(LocalServer {
            nickname: "Local Player".into(),
            password: Some("local-password".into()),
            avatar: None,
            status_source: None,
        });
        config.profiles.push(local.clone());
        fs::write(
            &path,
            replace("", "Bancho Player", "original-token", "ppy.sh"),
        )
        .unwrap();

        let encode = |hash: &str, previous: Option<&str>| {
            assert_eq!(hash, format!("{:x}", md5::compute("local-password")));
            assert_ne!(previous, Some("original-token"));
            Ok(previous.unwrap_or("protected-local-password").to_owned())
        };
        prepare_with_password_encoder(&mut config, &fixture, &local, &backups, encode)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        assert!(
            prepare_with_password_encoder(&mut config, &fixture, &local, &backups, encode)
                .unwrap()
                .is_none()
        );
        let local_cfg = parse(&fs::read_to_string(&path).unwrap());
        assert_eq!(local_cfg.username.as_deref(), Some("Local Player"));
        assert_eq!(
            local_cfg.password.as_deref(),
            Some("protected-local-password")
        );
        assert_eq!(local_cfg.endpoint, GATEWAY_DOMAIN);

        prepare(&mut config, &fixture, &bancho, &backups)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        let bancho_cfg = parse(&fs::read_to_string(&path).unwrap());
        assert_eq!(bancho_cfg.username.as_deref(), Some("Bancho Player"));
        assert_eq!(bancho_cfg.password.as_deref(), Some("original-token"));
        assert!(config.profile(&local.id).unwrap().session.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reordering_profiles_keeps_same_name_logins_separate() {
        use crate::profile::RemoteServer;

        let root =
            std::env::temp_dir().join(format!("osu-st-reordered-session-{}", std::process::id()));
        let fixture = root.join("game");
        let backups = root.join("backups");
        fs::create_dir_all(&fixture).unwrap();
        let path = fixture.join("osu!.cfg");
        let mut config = AppConfig::default();
        let a = config.profiles[0].id.clone();
        let b = config.add_profile("Akatsuki", RemoteServer::akatsuki());
        for (id, password) in [(&a, "bancho-token"), (&b, "akatsuki-token")] {
            config.profile_mut(id).unwrap().session = Some(SessionSnapshot {
                username: Some("same-name".into()),
                password: Some(password.into()),
                saved_at: None,
            });
        }
        config.activate_profile(&a);
        assert!(config.move_profile(&b, &a, false));
        assert_eq!(config.profiles[0].id, b);
        assert_eq!(config.active().unwrap().id, a);

        fs::write(
            &path,
            replace("", "same-name", "akatsuki-token", GATEWAY_DOMAIN),
        )
        .unwrap();
        config
            .gateway_login_owners
            .insert(fs::canonicalize(&path).unwrap(), a.clone());
        let target = config.profile(&a).unwrap().clone();
        prepare(&mut config, &fixture, &target, &backups)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        assert_eq!(
            parse(&fs::read_to_string(&path).unwrap())
                .password
                .as_deref(),
            Some("bancho-token")
        );

        // The updater can leave a blank password with no marker remaining.
        fs::write(&path, replace("", "same-name", "", GATEWAY_DOMAIN)).unwrap();
        assert!(config.move_profile(&a, &b, false));
        let target = config.profile(&b).unwrap().clone();
        prepare(&mut config, &fixture, &target, &backups)
            .unwrap()
            .unwrap()
            .apply(&backups)
            .unwrap();
        assert_eq!(
            parse(&fs::read_to_string(&path).unwrap())
                .password
                .as_deref(),
            Some("akatsuki-token")
        );
        assert_eq!(
            config
                .profile(&a)
                .unwrap()
                .session
                .as_ref()
                .unwrap()
                .password
                .as_deref(),
            Some("bancho-token")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clears_previous_login_and_preserves_other_settings() {
        let original = "\u{feff}Username = old\r\nPassword = token\r\nOther = keep\r\n";
        assert_eq!(parse(original).password.as_deref(), Some("token"));
        let next = replace(original, "", "", "other.osu-st.local");
        assert_eq!(parse(&next).username, None);
        assert_eq!(parse(&next).password, None);
        assert_eq!(parse(&next).endpoint, "other.osu-st.local");
        assert_eq!(
            next,
            "\u{feff}Username = \r\nPassword = \r\nOther = keep\r\nCredentialEndpoint = other.osu-st.local\r\n"
        );
    }
}
