mod akatsuki;
mod api;
mod autostop;
mod beatmaps;
mod config;
mod crypto;
mod db;
mod local_server;
mod mirror_health;
mod models;
mod osu_api;
mod osu_api_queue;
mod packets;
mod pp;
mod public_beatmaps;
mod replay_import;
mod song_index;
mod state;
mod tls;

use std::path::Path;

use anyhow::Context;

use crate::config::Config;
use crate::state::AppState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("osu_local=info,tower_http=warn"))
        .add_directive("osu_st_leaderboard_timing=info".parse()?)
        .add_directive("osu_st_mirror=info".parse()?);
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("check-osu-api") {
        let count = osu_api::check_connection()?;
        println!("osu! API connection OK; ranked results on first page: {count}");
        return Ok(());
    }

    if args.first().map(String::as_str) == Some("ensure-tls") {
        let config = Config::from_env();
        let files =
            tls::ensure_cert_for_domains(&config.data_dir.join("tls"), &config.tls_domains)?;
        println!("{}", files.ca.display());
        return Ok(());
    }

    let config = Config::from_env();
    if config.gateway_mode && std::env::var("OSU_ST_MANAGED").as_deref() == Ok("1") {
        api::gateway::initialize_managed_gateway(config.gateway_profiles.len())?;
    }
    if args.first().map(String::as_str) == Some("local-summary") {
        let mode = args.get(1).and_then(|arg| arg.parse().ok()).unwrap_or(0);
        println!("{}", local_server::summary(&config, mode).await?);
        return Ok(());
    }
    let pool = db::connect(&config).await?;

    match args.first().map(String::as_str) {
        Some("local-recalculate") => local_server::prepare_score_modes(&config, &pool).await,
        Some("local-register") | Some("local-login") => {
            let (name, hash): (String, String) = serde_json::from_reader(std::io::stdin().lock())
                .context("read local player login")?;
            if args[0] == "local-register" {
                local_server::register_player(&pool, &name, &hash).await?;
            } else {
                local_server::check_player(&pool, &name, &hash).await?;
            }
            Ok(())
        }
        Some("import") => {
            let dir = args
                .get(1)
                .context("usage: osu-local import <dir-with-.osu-files>")?;
            let (imported, skipped) = beatmaps::import_dir(&pool, &config, Path::new(dir)).await?;
            println!("imported {imported}, skipped {skipped}");
            beatmaps::sync_akatsuki_statuses(&pool, &config, false).await?;
            Ok(())
        }
        Some("sync-status") => {
            let force = args.iter().any(|arg| arg == "--force");
            beatmaps::sync_akatsuki_statuses(&pool, &config, force).await?;
            Ok(())
        }
        Some("create-user") | Some("user") => {
            let usage = "usage: osu-local create-user <name> <password> [email]";
            let name = args.get(1).context(usage)?;
            let password = args.get(2).context(usage)?;
            let email = args.get(3).map(String::as_str).unwrap_or("");
            create_user(&pool, name, password, email).await?;
            Ok(())
        }
        Some("help") | Some("--help") | Some("-h") => {
            print_usage();
            Ok(())
        }
        _ => serve(config, pool).await,
    }
}

fn print_usage() {
    println!(
        "osu-local\n\n\
         usage:\n  \
         osu-local                       run the server\n  \
         osu-local import <dir>          import .osu files\n  \
         osu-local sync-status [--force] refresh beatmap statuses from Akatsuki\n  \
         osu-local check-osu-api        test official osu! API credentials\n  \
         osu-local create-user <name> <password> [email]\n\n\
         env: APP_HOST, APP_PORT, DOMAIN, DATABASE_URL, DATA_DIR, BEATMAPS_DIR"
    );
}

async fn serve(config: Config, pool: sqlx::SqlitePool) -> anyhow::Result<()> {
    if config.managed_local {
        local_server::prepare(&config, &pool).await?;
        local_server::index_songs(config.clone(), pool.clone());
    }
    api::gateway::prepare_initial_profile().await?;
    if config.auto_exit {
        replay_import::flush(&config).await;
    }
    autostop::spawn(&config);

    if !config.gateway_mode && !config.managed_local && config.beatmaps_dir.is_dir() {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM maps")
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
        if count == 0 {
            match beatmaps::import_dir(&pool, &config, &config.beatmaps_dir).await {
                Ok((imported, skipped)) => {
                    tracing::info!("auto-imported {imported} beatmaps ({skipped} skipped)")
                }
                Err(err) => tracing::warn!("beatmap auto-import failed: {err}"),
            }
        }
    }

    if !config.gateway_mode && !config.managed_local {
        if let Err(err) = beatmaps::normalize_filenames(&pool, &config).await {
            tracing::warn!("beatmap filename normalisation failed: {err}");
        }
    }

    let addr = config.bind_addr();
    let state = AppState::new(config.clone(), pool);
    let status_pool = state.pool.clone();
    let status_config = config.clone();
    let app = if config.gateway_mode {
        api::gateway_router(state)
    } else {
        api::router(state)
    }
    .layer(tower_http::trace::TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;

    tracing::info!("osu-local listening on http://{addr}");
    println!("osu-local listening on http://{addr}");

    // osu!stable dials bancho on port 80 even when -devserver includes a port,
    // so also answer there when it is free. That makes both shortcuts work:
    // `-devserver 127.0.0.1:8080` and `-devserver 127.0.0.1`.
    if config.port != 80 {
        match tokio::net::TcpListener::bind(("127.0.0.1", 80)).await {
            Ok(alt) => {
                tracing::info!("also listening on http://127.0.0.1:80 (osu!stable bancho)");
                println!("osu-local also listening on http://127.0.0.1:80");
                let alt_app = app.clone();
                tokio::spawn(async move {
                    if let Err(err) = axum::serve(alt, alt_app).await {
                        tracing::warn!("port 80 listener stopped: {err}");
                    }
                });
            }
            Err(err) => {
                tracing::warn!(
                    "port 80 is busy ({err}); osu!stable may need -devserver with the port"
                );
            }
        }
    }

    // osu!stable reaches bancho over HTTPS on 443 using `<sub>.<domain>` hosts,
    // so plain HTTP alone is never contacted by the client. See src/tls.rs.
    if config.tls_enabled {
        let dir = config.data_dir.join("tls");
        match tls::ensure_cert_for_domains(&dir, &config.tls_domains) {
            Ok(files) => {
                let addr: std::net::SocketAddr = format!("{}:{}", config.host, config.tls_port)
                    .parse()
                    .context("invalid TLS bind address")?;
                let tls_app = app.clone();
                tracing::info!(
                    "https listening on https://{addr} (domain {}, trust {})",
                    config.tls_domain,
                    files.ca.display()
                );
                println!("osu-local https listening on https://{addr}");
                tokio::spawn(async move {
                    if let Err(err) = tls::serve(addr, tls_app, &files).await {
                        tracing::warn!("https listener stopped: {err}");
                    }
                });
            }
            Err(err) => tracing::warn!("TLS disabled: {err}"),
        }
    }

    if !config.gateway_mode && !config.managed_local {
        tokio::spawn(async move {
            if let Err(error) =
                beatmaps::sync_akatsuki_statuses(&status_pool, &status_config, false).await
            {
                tracing::warn!(%error, "Akatsuki beatmap status sync failed");
            }
        });
    }

    axum::serve(listener, app).await.context("server error")?;
    Ok(())
}

async fn create_user(
    pool: &sqlx::SqlitePool,
    name: &str,
    password: &str,
    email: &str,
) -> anyhow::Result<()> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("username must not be empty");
    }
    let safe_username = name.to_lowercase().replace(' ', "_");

    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM users WHERE lower(safe_username) = lower(?)")
            .bind(&safe_username)
            .fetch_optional(pool)
            .await?;
    if exists.is_some() {
        anyhow::bail!("user {name} already exists");
    }

    // The osu! client sends the md5 of the plaintext password, so the bcrypt
    // hash must be computed over that md5.
    let password_md5 = format!("{:x}", md5::compute(password.as_bytes()));
    let password_hash = bcrypt::hash(password_md5, 10)?;

    let id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM users")
        .fetch_one(pool)
        .await?;

    sqlx::query(
        "INSERT INTO users (id, username, safe_username, email, password_hash, priv, country, created_at) \
         VALUES (?, ?, ?, ?, ?, 1, 'XX', ?)",
    )
    .bind(id)
    .bind(name)
    .bind(&safe_username)
    .bind(email)
    .bind(password_hash)
    .bind(chrono::Utc::now().timestamp())
    .execute(pool)
    .await?;

    for mode in 0..4 {
        sqlx::query("INSERT OR IGNORE INTO stats (userid, mode) VALUES (?, ?)")
            .bind(id)
            .bind(mode)
            .execute(pool)
            .await?;
    }

    println!("created user {name} (id {id})");
    Ok(())
}
