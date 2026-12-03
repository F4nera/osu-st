use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use st_core::config::{AppConfig, DEFAULT_PORT, GATEWAY_DOMAIN};
use st_core::mirrors::MirrorId;
use st_core::{cert, paths, process};

/// The first version's gateway, running as a child of the manager.
pub struct GatewayProcess {
    pub child: Child,
    pub pid: u32,
    pub auto_exit: bool,
    pub profile_name: String,
    pub port: u16,
}

impl GatewayProcess {
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for GatewayProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn gateway_exe() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("OSU_ST_GATEWAY") {
        return Ok(PathBuf::from(path));
    }
    let current = std::env::current_exe().context("cannot locate the manager executable")?;
    let dir = current
        .parent()
        .context("manager executable has no parent directory")?;
    let gateway = dir.join("osu-gate.exe");
    if gateway.is_file() {
        return Ok(gateway);
    }
    bail!(
        "osu-direct-gateway not found at {}; run build.ps1",
        gateway.display()
    )
}

fn prepare_tls(data: &Path, ca: &cert::CertPaths) -> Result<()> {
    let tls = data.join("tls");
    fs::create_dir_all(&tls)?;
    let ca_cert = fs::read(&ca.ca_cert)?;
    let ca_key = fs::read(&ca.ca_key)?;
    let cert_path = tls.join("ca.crt");
    let key_path = tls.join("ca.key");
    if fs::read(&cert_path).ok().as_ref() != Some(&ca_cert)
        || fs::read(&key_path).ok().as_ref() != Some(&ca_key)
    {
        fs::write(tls.join("domain.txt"), "")?;
        fs::write(cert_path, ca_cert)?;
        fs::write(key_path, ca_key)?;
    }
    Ok(())
}

fn mirror_template(config: &AppConfig) -> &str {
    match config.mirror.selected {
        MirrorId::Auto => MirrorId::OsuDirect.template(),
        MirrorId::Hinamizawa => "https://mirror.hinamizawa.ai/api/v1/hinai/d/{id}{novideo}",
        MirrorId::Catboy => "https://catboy.best/d/{id}",
        _ => config.mirror.selected_template().trim(),
    }
}

#[derive(Deserialize)]
struct GatewayStatus {
    name: String,
    gateway_contract: u32,
    gateway_profile_revision: String,
}

pub fn spawn(config: &AppConfig, auto_exit: bool) -> Result<(GatewayProcess, Receiver<String>)> {
    spawn_on_port(config, auto_exit, DEFAULT_PORT)
}

fn spawn_on_port(
    config: &AppConfig,
    auto_exit: bool,
    port: u16,
) -> Result<(GatewayProcess, Receiver<String>)> {
    let exe = gateway_exe()?;
    let target = config.active().context("no selected profile")?;
    let local = target.local.as_ref();
    let mut profiles = config.enabled_profiles();
    profiles.sort_by_key(|profile| profile.id != target.id);
    anyhow::ensure!(
        profiles
            .first()
            .is_some_and(|profile| profile.id == target.id),
        "the selected profile is disabled"
    );
    let accounts = profiles
        .iter()
        .map(|profile| {
            let local = profile.local.as_ref().and_then(|local| {
                let (name, password) = local.credentials()?;
                let source = local
                    .status_source
                    .as_deref()
                    .and_then(|id| config.profile(id))
                    .filter(|source| source.local.is_none() && source.server.supports_map_status());
                if local.status_source.is_some() && source.is_none() {
                    return None;
                }
                let source = source.map_or("", |profile| profile.server.base_domain.as_str());
                Some(json!({
                    "name": name,
                    "password_hash": format!("{:x}", md5::compute(password)),
                    "avatar": local.avatar,
                    "status_source": source,
                }))
            });
            let remote_user = profile.session.as_ref().and_then(|session| {
                session.password.as_ref()?;
                session.username.as_deref()
            });
            json!({ "remote_user": remote_user, "local": local })
        })
        .collect::<Vec<_>>();
    anyhow::ensure!(
        local.is_none() || accounts[0]["local"].is_object(),
        "the local player or beatmap status source is incomplete"
    );
    if accounts[0]["local"]["status_source"] == "ppy.sh" {
        anyhow::ensure!(
            !config.direct.client_id.trim().is_empty()
                && !config.direct.client_secret.trim().is_empty(),
            "configure the osu! API credentials in osu!supporter to use Bancho map statuses"
        );
    }
    let profiles: Vec<_> = profiles.iter().map(|profile| {
        let display = &profile.display;
        json!({
            "id": profile.id,
            "name": profile.name,
            "is_local": profile.local.is_some(),
            "osu_supporter": profile.osu_supporter,
            "domain": GATEWAY_DOMAIN,
            "upstream_domain": profile.server.base_domain,
            "local_nickname": display.nickname,
            "local_pp": display.pp.map(|value| value.to_string()).unwrap_or_default(),
            "local_accuracy": display.accuracy.map(|value| value.to_string()).unwrap_or_default(),
            "local_rank": display.rank.map(|value| value.to_string()).unwrap_or_default(),
            "local_avatar": display.avatar.as_deref().unwrap_or_default(),
        })
    }).collect();

    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let port_guard =
        TcpListener::bind(address).with_context(|| format!("cannot bind TLS at {address}"))?;
    let http_guard = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let http_port = http_guard.local_addr()?.port();
    let ca = cert::paths();
    let data = paths::app_dir().join("gateway-v1");
    prepare_tls(&data, &ca).context("cannot prepare osu-direct-gateway TLS")?;

    let mut token = [0u8; 24];
    getrandom::fill(&mut token)
        .map_err(|err| anyhow::anyhow!("cannot create gateway token: {err}"))?;
    let revision: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
    let ca_cert = reqwest::Certificate::from_pem(&fs::read(&ca.ca_cert)?)?;
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .resolve(GATEWAY_DOMAIN, address)
        .timeout(Duration::from_millis(500))
        .add_root_certificate(ca_cert)
        .build()?;
    let status_url = format!("https://{GATEWAY_DOMAIN}:{port}/admin/status");

    let mut command = Command::new(&exe);
    command
        .current_dir(&data)
        .env("APP_HOST", "127.0.0.1")
        .env("APP_PORT", http_port.to_string())
        .env("DATA_DIR", &data)
        .env_remove("DATABASE_URL")
        .env_remove("BEATMAPS_DIR")
        .env("DOMAIN", GATEWAY_DOMAIN)
        .env("TLS_DOMAIN", GATEWAY_DOMAIN)
        .env("TLS_DOMAINS", GATEWAY_DOMAIN)
        .env("TLS_PORT", port.to_string())
        .env("TLS_ENABLED", "1")
        .env("GATEWAY_MODE", "1")
        .env("OSU_ST_LOCAL", "0")
        .env("OSU_ST_FC_LEADERBOARD", if config.fc_leaderboard { "1" } else { "0" })
        .env(
            "OSU_ST_LOCAL_LEADERBOARD_BY_PP",
            if config.local_leaderboard_by_pp { "1" } else { "0" },
        )
        .env("GATEWAY_PROFILES", serde_json::to_string(&profiles)?)
        .env("OSU_ST_MANAGED", "1")
        .env("GATEWAY_PROFILE_REVISION", &revision)
        .env("ADMIN_TOKEN", &revision)
        .env("OSU_AUTO_EXIT", if auto_exit { "1" } else { "0" })
        .env("OSU_GAME_EXE", "osu!.exe")
        .env(
            "OSU_ST_TRAINER_GAME_DIR",
            config.game_dir().unwrap_or_default(),
        )
        .env(
            "OSU_ST_REPLAY_GAME_DIR",
            if auto_exit && config.import_local_replays {
                config.game_dir().unwrap_or_default()
            } else {
                PathBuf::new()
            },
        )
        .env("OSU_ST_UPDATE_TRACE", crate::update_restart::trace_path())
        .env("OSU_SONGS_DIR", config.songs_dir().unwrap_or_default())
        .env("OSU_API_CLIENT_ID", config.direct.client_id.trim())
        .env("OSU_API_CLIENT_SECRET", config.direct.client_secret.trim())
        .env("OSU_DIRECT_MIRROR", mirror_template(config))
        .env(
            "OSU_DIRECT_MIRROR_AUTO",
            if config.mirror.selected == MirrorId::Auto { "1" } else { "0" },
        )
        .env(
            "OSU_DIRECT_MIRROR_FALLBACKS",
            concat!(
            "https://osu.direct/api/d/{id}|https://beatconnect.io/b/{id}|",
            "https://dl.sayobot.cn/beatmaps/download/{variant}/{id}|",
            "https://mirror.hinamizawa.ai/api/v1/hinai/d/{id}{novideo}|https://catboy.best/d/{id}",
        ),
        )
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process::hide_console(&mut command);

    drop(port_guard);
    drop(http_guard);
    let mut child = command
        .spawn()
        .with_context(|| format!("cannot start {}", exe.display()))?;
    let pid = child.id();
    let accounts_written = child
        .stdin
        .take()
        .context("missing gateway input")
        .and_then(|mut input| {
            serde_json::to_writer(&mut input, &accounts)?;
            input.flush()?;
            Ok(())
        });
    if let Err(error) = accounts_written {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error.context("cannot supply profile sessions to the gateway"));
    }
    let (tx, rx) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = tx.send(format!("[stderr] {line}"));
            }
        });
    }

    let mut gateway = GatewayProcess {
        child,
        pid,
        auto_exit,
        profile_name: target.name.clone(),
        port,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && gateway.child.try_wait()?.is_none() {
        if let Ok(response) = client
            .get(&status_url)
            .header("x-admin-token", &revision)
            .send()
        {
            if let Ok(status) = response.json::<GatewayStatus>() {
                if status.name == "osu-direct-gateway"
                    && status.gateway_contract == 19
                    && status.gateway_profile_revision == revision
                {
                    return Ok((gateway, rx));
                }
                bail!("unexpected gateway contract from {status_url}");
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
    gateway.stop();
    let last_line = rx.iter().last().unwrap_or_default();
    bail!(
        "osu-direct-gateway did not become ready on port {}. {last_line}",
        port
    )
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn launches_the_v1_gateway_and_routes_verification_over_tls() -> Result<()> {
        let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let original = project.join("crates/gateway/prebuilt/osu-gate.exe");
        let fixture = std::env::temp_dir().join(format!("osu-st-v1-launch-{}", std::process::id()));
        std::env::set_var("OSU_ST_HOME", &fixture);
        std::env::set_var("OSU_ST_GATEWAY", original.canonicalize()?);
        let result = (|| -> Result<()> {
            cert::ensure_ca()?;
            let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
                .local_addr()?
                .port();
            let config = AppConfig::default();
            let domain = GATEWAY_DOMAIN;
            let (_gateway, _log) = spawn_on_port(&config, true, port)?;
            let host = format!("osu.{domain}");
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .resolve(&host, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
                .add_root_certificate(reqwest::Certificate::from_pem(&fs::read(
                    cert::paths().ca_cert,
                )?)?)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(3))
                .build()?;
            let response = client
                .get(format!(
                    "https://{host}:{port}/client-verifications/create?challenge=fixture%2Btest"
                ))
                .send()?;
            assert_eq!(response.status(), reqwest::StatusCode::FOUND);
            assert_eq!(
                response.headers()["location"],
                "https://osu.ppy.sh/client-verifications/create?challenge=fixture%2Btest"
            );
            Ok(())
        })();
        std::env::remove_var("OSU_ST_GATEWAY");
        std::env::remove_var("OSU_ST_HOME");
        let cleanup = fs::remove_dir_all(fixture);
        result?;
        cleanup?;
        Ok(())
    }
}
