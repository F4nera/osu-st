use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use st_core::profile::Service;

use osu_local::direct;
use osu_local::proxy;
use osu_local::scores;
use osu_local::state::{AppState, CurrentMap};
use osu_local::RuntimeConfig;

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("osu-gate: fatal: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> anyhow::Result<()> {
    let config = RuntimeConfig::from_env()?;
    let state = AppState::new(config.clone())?;
    let log = state.log.clone();

    log.info(format!(
        "osu!ST gateway {} starting (port {})",
        env!("CARGO_PKG_VERSION"),
        config.port
    ));
    for profile in &config.profiles {
        log.info(format!(
            "profile {} -> {} ({}), direct host osu.{}",
            profile.domain, profile.server.base_domain, profile.server.name, profile.domain
        ));
    }
    if !state.api.configured() {
        log.warn("osu!direct disabled: OAuth Client ID/Secret are not set");
    }

    if config.watch_game {
        spawn_game_watchdog(&state);
    }
    spawn_watchdog(&state, config.parent_pid, "manager");

    // `!pp` needs an MD5 index of every `.osu` file. Building it reads the
    // whole Songs folder, so do it once in the background after startup.
    if config.songs.is_some() {
        let warm = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            warm.map_index().await;
        });
    }

    let app = Router::new().fallback(handle).with_state(state.clone());

    let tls = RustlsConfig::from_pem_file(&config.cert, &config.key)
        .await
        .map_err(|err| {
            anyhow::anyhow!(
                "cannot load TLS certificate {} / {}: {err}",
                config.cert.display(),
                config.key.display()
            )
        })?;

    let addr = SocketAddr::from(([127, 0, 0, 1], config.port));
    if config.port != 80 {
        match tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 80))).await {
            Ok(http) => {
                let app = app.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    if let Err(err) = axum::serve(http, app).await {
                        log.warn(format!("HTTP listener stopped: {err}"));
                    }
                });
            }
            Err(err) => log.warn(format!("legacy HTTP port 80 unavailable: {err}")),
        }
    }
    let listener = axum_server::Handle::new();
    let ready = listener.clone();
    tokio::spawn(async move {
        if let Some(addr) = ready.listening().await {
            println!("OSU_ST_READY");
            let _ = std::io::stdout().flush();
            log.info(format!("listening on https://{addr}"));
        }
    });
    axum_server::bind_rustls(addr, tls)
        .handle(listener)
        .serve(app.into_make_service())
        .await?;
    Ok(())
}

async fn handle(State(state): State<AppState>, request: Request<Body>) -> Response {
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
    else {
        return (StatusCode::BAD_REQUEST, "missing Host header").into_response();
    };

    let Some((service, profile)) = state.resolve(&host) else {
        state.log.warn(format!("unknown Host: {host}"));
        return (StatusCode::MISDIRECTED_REQUEST, "unknown osu!ST profile").into_response();
    };

    let service = if service == Service::Api && !profile.server.overrides.contains_key("api") {
        Service::Web
    } else {
        service
    };
    let path = request.uri().path().to_string();
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();

    if service == Service::Web
        && request.method() == axum::http::Method::GET
        && path == "/client-verifications/create"
    {
        let upstream = profile.server.host_for(Service::Web);
        let target = format!(
            "https://{upstream}{}",
            request.uri().path_and_query().unwrap()
        );
        return (
            StatusCode::FOUND,
            [
                (header::LOCATION, target),
                (header::CACHE_CONTROL, "no-store".into()),
            ],
        )
            .into_response();
    }
    if !state.api.configured()
        && ((service == Service::Web
            && matches!(
                path.as_str(),
                "/web/osu-search.php" | "/web/osu-search-set.php"
            ))
            || (matches!(service, Service::Web | Service::Beatmaps) && path.starts_with("/d/")))
    {
        return proxy::forward(&state, &profile, service, request).await;
    }

    match (service, path.as_str()) {
        (Service::Web, "/web/osu-search.php") => direct::search(&state, &query).await,
        (Service::Web, "/web/osu-search-set.php") => direct::set_info(&state, &query).await,
        (Service::Web, "/web/osu-osz2-getscores.php") => {
            remember_map(&state, &profile, &query).await;
            let display = profile.display.nickname.clone();
            match player_name(&query, "us") {
                Some(username) if !display.trim().is_empty() => {
                    proxy::forward_rewrite(&state, &profile, service, request, move |body| {
                        scores::rewrite_getscores(body, &username, &display)
                    })
                    .await
                }
                _ => proxy::forward(&state, &profile, service, request).await,
            }
        }
        (Service::Web, "/web/osu-getreplay.php") => {
            let display = profile.display.nickname.clone();
            match player_name(&query, "u") {
                Some(username) if !display.trim().is_empty() => {
                    proxy::forward_rewrite(&state, &profile, service, request, move |body| {
                        scores::rewrite_replay(body, &username, &display)
                    })
                    .await
                }
                _ => proxy::forward(&state, &profile, service, request).await,
            }
        }
        (Service::Web, download) | (Service::Beatmaps, download) if download.starts_with("/d/") => {
            match direct::parse_download_path(download) {
                Some((set_id, no_video)) => direct::download(&state, set_id, no_video).await,
                None => (StatusCode::NOT_FOUND, "bad beatmapset id").into_response(),
            }
        }
        (Service::Avatars, avatar_path) => {
            if let Some(response) = direct::avatar(&state, &profile, avatar_path).await {
                response
            } else {
                proxy::forward(&state, &profile, service, request).await
            }
        }
        (Service::Bancho | Service::Bancho4 | Service::BanchoEvent, "/") => {
            proxy::forward_bancho(&state, &profile, service, request).await
        }
        _ => proxy::forward(&state, &profile, service, request).await,
    }
}

fn player_name(query: &HashMap<String, String>, key: &str) -> Option<String> {
    let value = query.get(key)?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Remembers the map the game is looking at so `!pp` can find its `.osu` file.
///
/// `osu-osz2-getscores.php` sends the beatmapset id in `i` and the `.osu` MD5
/// in `c`; the client never sends the beatmap id here.
async fn remember_map(
    state: &AppState,
    profile: &st_core::profile::GatewayProfile,
    query: &HashMap<String, String>,
) {
    if let Some(username) = player_name(query, "us") {
        state.set_username(&profile.domain, &username).await;
    }

    let Some(md5) = query
        .get("c")
        .map(|value| value.trim().to_ascii_lowercase())
    else {
        return;
    };
    if md5.len() != 32 || !md5.chars().all(|value| value.is_ascii_hexdigit()) {
        return;
    }
    let set_id = query
        .get("i")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let mode = query
        .get("m")
        .and_then(|value| value.parse::<u8>().ok())
        .unwrap_or(0);
    state
        .set_current_map(&profile.domain, CurrentMap { md5, set_id, mode })
        .await;
}

fn spawn_watchdog(state: &AppState, pid: Option<u32>, what: &'static str) {
    let Some(pid) = pid else {
        return;
    };
    let log = state.log.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if !st_core::process::is_alive(pid) {
                log.info(format!(
                    "watched {what} process {pid} exited, shutting down"
                ));
                std::process::exit(0);
            }
        }
    });
}

fn spawn_game_watchdog(state: &AppState) {
    let log = state.log.clone();
    tokio::spawn(async move {
        let mut last_seen = tokio::time::Instant::now();
        let mut seen_game = false;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match st_core::process::game_or_updater_running() {
                Ok(true) => {
                    seen_game = true;
                    last_seen = tokio::time::Instant::now();
                }
                Ok(false) => {
                    let grace = Duration::from_secs(if seen_game { 20 } else { 180 });
                    if last_seen.elapsed() >= grace {
                        log.info("osu! and its updater are closed, shutting down");
                        std::process::exit(0);
                    }
                }
                Err(_) => last_seen = tokio::time::Instant::now(),
            }
        }
    });
}
