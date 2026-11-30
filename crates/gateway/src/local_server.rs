use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::{api::web, config::Config, osu_api, osu_api_queue::Work, state::AppState};

pub static SCORE_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static MAP_LOOKUPS: [tokio::sync::Mutex<()>; 16] =
    [const { tokio::sync::Mutex::const_new(()) }; 16];

pub async fn prepare(config: &Config, pool: &SqlitePool) -> Result<()> {
    let (name, password, avatar): (String, String, Option<String>) =
        serde_json::from_reader(std::io::stdin().lock()).context("read local player settings")?;
    anyhow::ensure!(
        !name.is_empty() && !name.contains(['\r', '\n']) && !password.is_empty(),
        "invalid local player settings"
    );
    let secret = format!("{:x}", md5::compute(password));
    let existing: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = 2")
            .fetch_optional(pool)
            .await?;
    let hash = match existing {
        Some(hash) if bcrypt::verify(&secret, &hash)? => hash,
        _ => bcrypt::hash(secret, 10)?,
    };
    sqlx::query(
        "INSERT INTO users (id, username, safe_username, password_hash, priv, created_at)
         VALUES (2, ?, ?, ?, 1, ?)
         ON CONFLICT(id) DO UPDATE SET username = excluded.username,
           safe_username = excluded.safe_username, password_hash = excluded.password_hash",
    )
    .bind(&name)
    .bind(name.to_lowercase().replace(' ', "_"))
    .bind(hash)
    .bind(chrono::Utc::now().timestamp())
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO channels (name, topic) VALUES ('#osu!ST', 'osu!ST · !help')",
    )
    .execute(pool)
    .await?;

    let avatars = config.data_dir.join("avatars");
    std::fs::create_dir_all(&avatars)?;
    let chosen = avatar.as_deref().map(read_avatar).transpose();
    if let Err(error) = &chosen {
        tracing::warn!(%error, "could not read local player avatar");
    }
    for extension in ["png", "jpg"] {
        if chosen.is_err() {
            break;
        }
        let dest = avatars.join(format!("2.{extension}"));
        if let Ok(Some((selected, bytes))) = &chosen {
            if selected == &extension {
                std::fs::write(&dest, bytes)?;
                continue;
            }
        }
        match std::fs::remove_file(dest) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    let default_status = if config.local_status_source.is_empty() {
        2
    } else {
        0
    };
    sqlx::query(
        "UPDATE maps SET status = COALESCE(
            (SELECT status FROM local_map_status WHERE md5 = maps.md5 AND source = ?), ?)
         WHERE frozen = 0 AND status <> COALESCE(
            (SELECT status FROM local_map_status WHERE md5 = maps.md5 AND source = ?), ?)",
    )
    .bind(&config.local_status_source)
    .bind(default_status)
    .bind(&config.local_status_source)
    .bind(default_status)
    .execute(pool)
    .await?;
    let players: Vec<(i64, i64)> = sqlx::query_as("SELECT DISTINCT userid, mode FROM scores")
        .fetch_all(pool)
        .await?;
    for (id, mode) in players {
        web::recompute_stats_with_policy(pool, id, mode, true).await;
    }
    Ok(())
}

fn read_avatar(path: &str) -> Result<(&'static str, Vec<u8>)> {
    let path = Path::new(path);
    anyhow::ensure!(
        std::fs::metadata(path)?.len() <= 10 * 1024 * 1024,
        "avatar is too large"
    );
    let bytes = std::fs::read(path)?;
    let extension = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else {
        anyhow::bail!("avatar must be PNG or JPEG");
    };
    Ok((extension, bytes))
}

pub fn valid_checksum(md5: &str) -> bool {
    md5.len() == 32 && md5.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub async fn refresh_map_status(state: &AppState, md5: &str) {
    let source = state.config.local_status_source.as_str();
    if source.is_empty() || !valid_checksum(md5) {
        return;
    }
    if let Err(error) = refresh_status(&state.pool, source, &md5.to_ascii_lowercase()).await {
        tracing::warn!(%source, %md5, %error, "local map status refresh failed");
    }
}

async fn refresh_status(pool: &SqlitePool, source: &str, md5: &str) -> Result<()> {
    let bucket = md5.as_bytes()[0] as usize % MAP_LOOKUPS.len();
    let _map_lookup = MAP_LOOKUPS[bucket].lock().await;
    let now = chrono::Utc::now().timestamp();
    // Reserve a retry window before issuing the request to coalesce lookups of
    // the same map and keep using the last confirmed value on network failure.
    let reserved = sqlx::query(
        "INSERT INTO local_map_status (md5, source, checked_at, retry_at)
         SELECT md5, ?, 0, ? FROM maps WHERE md5 = ? AND frozen = 0
         ON CONFLICT(md5, source) DO UPDATE SET retry_at = excluded.retry_at
         WHERE local_map_status.retry_at <= ?",
    )
    .bind(source)
    .bind(now + 60)
    .bind(md5)
    .bind(now)
    .execute(pool)
    .await?;
    if reserved.rows_affected() == 0 {
        return Ok(());
    }
    let beatmap_id: i64 = sqlx::query_scalar("SELECT akatsuki_id FROM maps WHERE md5 = ?")
        .bind(md5)
        .fetch_one(pool)
        .await?;
    let _permit = LOOKUPS.acquire().await?;
    let lookup_source = source.to_owned();
    let checksum = md5.to_owned();
    let lookup = tokio::task::spawn_blocking(move || match lookup_source.as_str() {
        "ppy.sh" => match osu_api::beatmap_info_by_checksum(&checksum, &Work::new(None)) {
            Ok(map) => Ok(Some(osu_api::status_code(&map.status))),
            Err(error) if error.to_string() == "osu! API request returned HTTP 404" => Ok(None),
            Err(error) => Err(error),
        },
        "akatsuki.gg" => crate::akatsuki::local_ranked_status(&checksum, beatmap_id),
        "ussr.pl" => {
            let base =
                std::env::var("REALISTIK_API_BASE").unwrap_or_else(|_| "https://ussr.pl".into());
            crate::public_beatmaps::ranked_status(&base, &checksum, beatmap_id)
        }
        _ => anyhow::bail!("unsupported beatmap status source"),
    })
    .await?;
    drop(_permit);
    let Some(result) = lookup? else {
        tracing::debug!(%source, %md5, beatmap_id, "map status not available from source");
        return Ok(());
    };

    let _guard = SCORE_WRITE.lock().await;
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE local_map_status SET status = ?, checked_at = ?, retry_at = ? WHERE md5 = ? AND source = ?")
        .bind(result).bind(now).bind(now + 3600).bind(md5).bind(source).execute(&mut *tx).await?;
    let changed =
        sqlx::query("UPDATE maps SET status = ? WHERE md5 = ? AND frozen = 0 AND status <> ?")
            .bind(result)
            .bind(md5)
            .bind(result)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            != 0;
    tx.commit().await?;
    if changed {
        update_map_players(pool, md5).await?;
    }
    Ok(())
}

async fn update_map_players(pool: &SqlitePool, md5: &str) -> Result<()> {
    let players: Vec<(i64, i64)> =
        sqlx::query_as("SELECT DISTINCT userid, mode FROM scores WHERE map_md5 = ?")
            .bind(md5)
            .fetch_all(pool)
            .await?;
    for (id, mode) in players {
        web::recompute_stats_with_policy(pool, id, mode, true).await;
    }
    Ok(())
}

pub async fn map_status(state: &AppState, md5: &str, argument: Option<&str>) -> String {
    if argument.is_none() {
        refresh_map_status(state, md5).await;
    }
    match change_map_status(state, md5, argument).await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(%error, "local map status command failed");
            "Не удалось изменить статус карты.".into()
        }
    }
}

async fn change_map_status(state: &AppState, md5: &str, argument: Option<&str>) -> Result<String> {
    let pool = &state.pool;
    let source = &state.config.local_status_source;
    let _guard = SCORE_WRITE.lock().await;
    let map: Option<(String, String, i64, bool)> =
        sqlx::query_as("SELECT title, version, status, frozen FROM maps WHERE md5 = ?")
            .bind(md5)
            .fetch_optional(pool)
            .await?;
    let Some((title, version, mut status, mut manual)) = map else {
        return Ok("Выбери карту из Songs и дождись её индексации.".into());
    };
    let auto = argument.is_some_and(|arg| arg.eq_ignore_ascii_case("auto"));
    if let Some(arg) = argument {
        let cached: Option<i64> = if auto && !source.is_empty() {
            sqlx::query_scalar("SELECT status FROM local_map_status WHERE md5 = ? AND source = ?")
                .bind(md5)
                .bind(source)
                .fetch_optional(pool)
                .await?
                .flatten()
        } else {
            None
        };
        status = match arg.to_ascii_lowercase().as_str() {
            "auto" => cached.unwrap_or(if source.is_empty() { 2 } else { 0 }),
            "ranked" => 2,
            "approved" => 3,
            "qualified" => 4,
            "loved" => 5,
            "pending" | "unranked" => 0,
            _ => return Ok("!status [ranked|approved|qualified|loved|pending|auto]".into()),
        };
        manual = !auto;
        sqlx::query("UPDATE maps SET status = ?, frozen = ? WHERE md5 = ?")
            .bind(status)
            .bind(manual)
            .bind(md5)
            .execute(pool)
            .await?;
        update_map_players(pool, md5).await?;
    }
    drop(_guard);
    if auto {
        refresh_map_status(state, md5).await;
        status = sqlx::query_scalar("SELECT status FROM maps WHERE md5 = ?")
            .bind(md5)
            .fetch_one(pool)
            .await?;
    }
    if !manual && !source.is_empty() {
        let confirmed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM local_map_status WHERE md5 = ? AND source = ? AND status IS NOT NULL)",
        ).bind(md5).bind(source).fetch_one(pool).await?;
        if !confirmed {
            return Ok(format!(
                "{title} [{version}] — {source} пока не подтвердил статус."
            ));
        }
    }
    let label = match status {
        2 => "Ranked",
        3 => "Approved",
        4 => "Qualified",
        5 => "Loved",
        _ => "Pending",
    };
    let origin = if manual {
        "вручную"
    } else if source.is_empty() {
        "все карты Ranked"
    } else {
        source
    };
    Ok(format!("{title} [{version}] — {label} ({origin})"))
}

#[derive(Serialize, sqlx::FromRow)]
struct Player {
    id: i64,
    username: String,
    pp: f64,
    acc: f64,
    plays: i64,
    playtime: i64,
    ranked_score: i64,
    total_score: i64,
    max_combo: i64,
    total_hits: i64,
    created_at: i64,
    latest_activity: i64,
}

#[derive(Serialize, sqlx::FromRow)]
struct TopScore {
    userid: i64,
    artist: String,
    title: String,
    version: String,
    grade: String,
    pp: f64,
    acc: f64,
    score: i64,
    mods: i64,
    submitted_at: i64,
}

pub async fn summary(config: &Config, mode: i64) -> Result<String> {
    let path = config.data_dir.join("osu.db");
    if !path.is_file() {
        return Ok(r#"{"players":[],"top":[]}"#.into());
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(path).read_only(true))
        .await?;
    let players: Vec<Player> = sqlx::query_as(
        "SELECT u.id, u.username, COALESCE(s.pp, 0.0) AS pp, COALESCE(s.acc, 0.0) AS acc,
           COALESCE(s.plays, 0) AS plays, COALESCE(s.playtime, 0) AS playtime,
           COALESCE(s.rscore, 0) AS ranked_score, COALESCE(s.tscore, 0) AS total_score,
           COALESCE(s.max_combo, 0) AS max_combo, COALESCE(s.total_hits, 0) AS total_hits,
           u.created_at, u.latest_activity
         FROM users u LEFT JOIN stats s ON s.userid = u.id AND s.mode = ?
         ORDER BY pp DESC, ranked_score DESC, u.id",
    )
    .bind(mode)
    .fetch_all(&pool)
    .await?;
    let top: Vec<TopScore> = sqlx::query_as(
        "SELECT s.userid, m.artist, m.title, m.version, s.grade, s.pp, s.acc, s.score, s.mods,
           s.submitted_at
         FROM scores s JOIN maps m ON m.md5 = s.map_md5
         WHERE s.status = 2 AND s.mode = ? AND m.status IN (2, 3)
         ORDER BY s.pp DESC, s.score DESC LIMIT 100",
    )
    .bind(mode)
    .fetch_all(&pool)
    .await?;
    Ok(serde_json::json!({"players": players, "top": top}).to_string())
}
