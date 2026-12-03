use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{QueryBuilder, SqliteConnection, SqlitePool};

use crate::{api::web, config::Config, osu_api, osu_api_queue::Work, state::AppState};

pub static SCORE_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const SCORE_DATA_VERSION: i64 = 5;
static LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
type MapLookupKey = (PathBuf, String, String);
type MapLookupLocks = HashMap<MapLookupKey, Weak<tokio::sync::Mutex<()>>>;
static MAP_LOOKUPS: OnceLock<Mutex<MapLookupLocks>> = OnceLock::new();

pub async fn prepare(config: &Config, pool: &SqlitePool) -> Result<()> {
    let (name, password, avatar): (String, String, Option<String>) =
        serde_json::from_reader(std::io::stdin().lock()).context("read local player settings")?;
    let hash = format!("{:x}", md5::compute(password));
    prepare_player(config, pool, &name, &hash, avatar.as_deref()).await
}

pub fn score_mode(mode: i64, mods: i64) -> i64 {
    match (mode, mods) {
        (0, mods) if mods & (1 << 7) != 0 => 4,
        (0, mods) if mods & (1 << 13) != 0 => 8,
        _ => mode,
    }
}

fn safe_username(name: &str) -> String {
    name.trim().to_lowercase().replace(' ', "_")
}

fn validate_login(name: &str, secret: &str) -> Result<()> {
    anyhow::ensure!(
        !name.trim().is_empty() && !name.contains(['\r', '\n']) && valid_checksum(secret),
        "invalid local player settings"
    );
    Ok(())
}

pub async fn register_player(pool: &SqlitePool, name: &str, secret: &str) -> Result<i64> {
    validate_login(name, secret)?;
    let password = bcrypt::hash(secret, 10)?;
    let result = sqlx::query_scalar(
        "INSERT INTO users (id, username, safe_username, password_hash, priv, created_at)
         VALUES ((SELECT MAX(COALESCE(MAX(id), 1), 1) + 1 FROM users), ?, ?, ?, 1, ?) RETURNING id",
    )
    .bind(name.trim())
    .bind(safe_username(name))
    .bind(password)
    .bind(chrono::Utc::now().timestamp())
    .fetch_one(pool)
    .await;
    match result {
        Err(error)
            if error
                .as_database_error()
                .is_some_and(|db| db.is_unique_violation()) =>
        {
            anyhow::bail!("A player with this nickname already exists");
        }
        other => Ok(other?),
    }
}

pub async fn check_player(pool: &SqlitePool, name: &str, secret: &str) -> Result<i64> {
    validate_login(name, secret)?;
    let user: Option<(i64, String)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE safe_username = ?")
            .bind(safe_username(name))
            .fetch_optional(pool)
            .await?;
    if let Some((id, hash)) = user {
        if bcrypt::verify(secret, &hash)? {
            return Ok(id);
        }
    }
    anyhow::bail!("Incorrect local nickname or password")
}

#[derive(sqlx::FromRow)]
struct StoredScore {
    id: i64,
    userid: i64,
    map_md5: String,
    mode: i64,
    mods: i64,
    max_combo: i64,
    n300: i64,
    n100: i64,
    n50: i64,
    ngeki: i64,
    nkatu: i64,
    nmiss: i64,
}

const SCORE_FIELDS: &str =
    "SELECT id, userid, map_md5, mode, mods, max_combo, n300, n100, n50, ngeki, nkatu, nmiss FROM scores";

async fn recalculate_score(
    conn: &mut SqliteConnection,
    score: &StoredScore,
    path: &Path,
) -> Result<bool> {
    let params = crate::pp::ScoreParams {
        mode: score.mode,
        mods: score.mods as u32,
        max_combo: score.max_combo.max(0) as u32,
        n300: score.n300.max(0) as u32,
        n100: score.n100.max(0) as u32,
        n50: score.n50.max(0) as u32,
        ngeki: score.ngeki.max(0) as u32,
        nkatu: score.nkatu.max(0) as u32,
        nmiss: score.nmiss.max(0) as u32,
    };
    let path = path.to_owned();
    let result = tokio::task::spawn_blocking(move || crate::pp::calculate(&path, &params)).await?;
    if let Some(result) = result {
        let acc = web::accuracy(
            score.mode % 4,
            score.n300,
            score.n100,
            score.n50,
            score.ngeki,
            score.nkatu,
            score.nmiss,
        );
        sqlx::query(
            "UPDATE scores SET pp = ?, acc = ?, grade = ?, pp_recalc_pending = 0 WHERE id = ?",
        )
        .bind(result.pp)
        .bind(acc)
        .bind(web::grade_for(acc, score.mods, true))
        .bind(score.id)
        .execute(conn)
        .await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

async fn pick_best_scores(conn: &mut SqliteConnection, checksum: Option<&str>, mode: Option<i64>) -> Result<()> {
    let mut query = QueryBuilder::new(
        "WITH ranked AS (
            SELECT id, ROW_NUMBER() OVER (
                PARTITION BY userid, map_md5, mode
                ORDER BY pp DESC, score DESC, id
            ) AS position FROM scores WHERE status IN (1, 2)",
    );
    if let Some(checksum) = checksum {
        query.push(" AND map_md5 = ").push_bind(checksum);
    }
    if let Some(mode) = mode {
        query.push(" AND mode = ").push_bind(mode);
    }
    query.push(
        ") UPDATE scores SET status = CASE WHEN ranked.position = 1 THEN 2 ELSE 1 END
          FROM ranked WHERE scores.id = ranked.id",
    );
    query.build().execute(conn).await?;
    Ok(())
}

pub async fn retry_map_pp(config: &Config, pool: &SqlitePool, checksum: &str) -> Result<()> {
    let path = crate::beatmaps::osu_file_path(config, checksum);
    if !path.is_file() {
        return Ok(());
    }
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM scores WHERE pp_recalc_pending = 1 AND map_md5 = ?)",
    )
    .bind(checksum)
    .fetch_one(pool)
    .await?;
    if !pending {
        return Ok(());
    }
    let _guard = SCORE_WRITE.lock().await;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let scores: Vec<StoredScore> = sqlx::query_as(&format!(
        "{SCORE_FIELDS} WHERE pp_recalc_pending = 1 AND map_md5 = ? AND status IN (1, 2)",
    ))
    .bind(checksum)
    .fetch_all(&mut *tx)
    .await?;
    let mut affected = HashSet::new();
    let mut updated = 0;
    for score in scores {
        if recalculate_score(&mut tx, &score, &path).await? {
            affected.insert((score.userid, score.mode));
            updated += 1;
        }
    }
    if updated > 0 {
        pick_best_scores(&mut tx, Some(checksum), None).await?;
        for (userid, mode) in affected {
            web::store_recomputed_stats(&mut tx, userid, mode, true).await?;
        }
    }
    tx.commit().await?;
    if updated > 0 {
        tracing::info!(%checksum, updated, "recalculated previously skipped local scores");
    }
    Ok(())
}

pub async fn prepare_score_modes(config: &Config, pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *tx)
        .await?;
    if version >= SCORE_DATA_VERSION {
        tx.commit().await?;
        return Ok(());
    }
    if version == 4 {
        upgrade_ranked_scores(&mut tx).await?;
        tx.commit().await?;
        return Ok(());
    }

    let relax_only = version >= 3;
    let has_scores: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM scores WHERE status IN (1, 2) AND (NOT ? OR mode = 4))",
    )
    .bind(relax_only)
    .fetch_one(&mut *tx)
    .await?;
    if has_scores {
        let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%f");
        let backup = config
            .data_dir
            .join(format!("osu-before-stable-pp-{stamp}.db"));
        // BEGIN IMMEDIATE prevents concurrent writes while this separate
        // connection copies the committed SQLite snapshot, including WAL data.
        sqlx::query("VACUUM INTO ?")
            .bind(backup.to_string_lossy().as_ref())
            .execute(pool)
            .await
            .context("back up local scores before recalculating PP")?;
    }

    if version < 1 {
        sqlx::query(
            "UPDATE scores SET mode = CASE WHEN mods & 128 != 0 THEN 4 ELSE 8 END
             WHERE mode = 0 AND mods & (128 | 8192) != 0",
        )
        .execute(&mut *tx)
        .await?;
    }

    let scores: Vec<StoredScore> = sqlx::query_as(&format!(
        "{SCORE_FIELDS} WHERE status IN (1, 2) AND (NOT ? OR mode = 4) ORDER BY map_md5, id",
    ))
    .bind(relax_only)
    .fetch_all(&mut *tx)
    .await?;
    let mut updated = 0;
    let mut skipped = 0;
    for score in scores {
        let mut path = crate::beatmaps::osu_file_path(config, &score.map_md5);
        if !path.is_file() {
            if let Some(installed) = crate::song_index::lookup(&config.songs_dir, &score.map_md5) {
                path = installed;
            }
        }
        if recalculate_score(&mut tx, &score, &path).await? {
            updated += 1;
        } else {
            sqlx::query("UPDATE scores SET pp_recalc_pending = 1 WHERE id = ?")
                .bind(score.id)
                .execute(&mut *tx)
                .await?;
            skipped += 1;
        }
    }

    if relax_only {
        if has_scores {
            pick_best_scores(&mut tx, None, Some(4)).await?;
            let players: Vec<i64> = sqlx::query_scalar(
                "SELECT DISTINCT userid FROM scores WHERE mode = 4 AND status IN (1, 2)",
            )
            .fetch_all(&mut *tx)
            .await?;
            for id in players {
                web::store_recomputed_stats(&mut tx, id, 4, true).await?;
            }
        }
    } else {
        pick_best_scores(&mut tx, None, None).await?;
        let players: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, 0 FROM users UNION SELECT DISTINCT userid, mode FROM scores",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (id, mode) in players {
            web::store_recomputed_stats(&mut tx, id, mode, true).await?;
        }
    }
    upgrade_ranked_scores(&mut tx).await?;
    tx.commit().await?;
    if has_scores {
        tracing::info!(
            updated,
            skipped,
            "recalculated local stable score performance"
        );
        if skipped > 0 {
            tracing::warn!(
                skipped,
                "scheduled PP recalculation for scores whose beatmap is unavailable"
            );
        }
    }
    Ok(())
}

async fn upgrade_ranked_scores(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query(
        "WITH best AS (
             SELECT s.userid, s.mode, MAX(s.score) AS score
             FROM scores s JOIN maps m ON m.md5 = s.map_md5
             WHERE s.status IN (1, 2) AND m.status IN (2, 3)
             GROUP BY s.userid, s.mode, s.map_md5
         ), totals AS (
             SELECT userid, mode, SUM(score) AS score FROM best GROUP BY userid, mode
         )
         UPDATE stats SET rscore = COALESCE((
             SELECT totals.score FROM totals WHERE totals.userid = stats.userid AND totals.mode = stats.mode
         ), 0)",
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query(&format!("PRAGMA user_version = {SCORE_DATA_VERSION}"))
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn prepare_player(
    config: &Config,
    pool: &SqlitePool,
    name: &str,
    secret: &str,
    avatar: Option<&str>,
) -> Result<()> {
    let id = match check_player(pool, name, secret).await {
        Ok(id) => id,
        Err(error) => {
            // Previous releases could save a Local profile before initializing
            // its database. Bootstrap only an empty legacy database.
            let has_users: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users)")
                .fetch_one(pool)
                .await?;
            if has_users {
                return Err(error);
            }
            register_player(pool, name, secret).await?
        }
    };
    prepare_score_modes(config, pool).await?;
    sqlx::query(
        "INSERT OR IGNORE INTO channels (name, topic) VALUES ('#osu!ST', 'osu!ST В· !help')",
    )
    .execute(pool)
    .await?;

    let avatars = config.data_dir.join("avatars");
    std::fs::create_dir_all(&avatars)?;
    let chosen = avatar.map(read_avatar).transpose();
    if let Err(error) = &chosen {
        tracing::warn!(%error, "could not read local player avatar");
    }
    for extension in ["png", "jpg"] {
        if chosen.is_err() {
            break;
        }
        let dest = avatars.join(format!("{id}.{extension}"));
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
    let _guard = SCORE_WRITE.lock().await;
    let mut tx = pool.begin().await?;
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
    .execute(&mut *tx)
    .await?;
    let players: Vec<(i64, i64)> = sqlx::query_as("SELECT DISTINCT userid, mode FROM scores")
        .fetch_all(&mut *tx)
        .await?;
    for (id, mode) in players {
        web::store_recomputed_stats(&mut tx, id, mode, true).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub fn index_songs(config: Config, pool: SqlitePool) {
    tokio::spawn(async move {
        if config.songs_dir.is_dir() {
            match crate::beatmaps::import_dir(&pool, &config, &config.songs_dir).await {
                Ok((imported, skipped)) => {
                    tracing::info!(imported, skipped, "indexed local beatmaps")
                }
                Err(error) => tracing::warn!(%error, "local beatmap import failed"),
            }
            match sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT map_md5 FROM scores WHERE pp_recalc_pending = 1",
            )
            .fetch_all(&pool)
            .await
            {
                Ok(maps) => {
                    for checksum in maps {
                        if let Err(error) = retry_map_pp(&config, &pool, &checksum).await {
                            tracing::warn!(%error, %checksum, "could not retry local score recalculation");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "could not list pending local PP recalculations"),
            }
        }
    });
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
    refresh_map_status_with_cache(&state.config, &state.pool, md5).await;
}

/// Show the last confirmed status immediately while it is being refreshed.
pub async fn refresh_visible_map_status(state: &AppState, md5: &str) {
    let source = &state.config.local_status_source;
    if source.is_empty() || !valid_checksum(md5) {
        return;
    }
    let cached: Option<(bool, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT m.frozen, s.status, s.retry_at
         FROM maps m LEFT JOIN local_map_status s ON s.md5 = m.md5 AND s.source = ?
         WHERE m.md5 = ?",
    )
    .bind(source)
    .bind(md5)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or_default();
    let Some((frozen, status, retry_at)) = cached else {
        return;
    };
    if frozen || retry_at.is_some_and(|time| time > chrono::Utc::now().timestamp()) {
        return;
    }
    if status.is_some() {
        let config = state.config.clone();
        let pool = state.pool.clone();
        let md5 = md5.to_owned();
        tokio::spawn(async move {
            refresh_map_status_with_cache(&config, &pool, &md5).await;
        });
    } else {
        refresh_map_status(state, md5).await;
    }
}

async fn refresh_map_status_with_cache(config: &Config, pool: &SqlitePool, md5: &str) {
    let source = config.local_status_source.as_str();
    if source.is_empty() || !valid_checksum(md5) {
        return;
    }
    let md5 = md5.to_ascii_lowercase();
    let lock = {
        let mut locks = MAP_LOOKUPS.get_or_init(Mutex::default).lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let key = (config.data_dir.clone(), source.to_owned(), md5.clone());
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(key, Arc::downgrade(&lock));
            lock
        }
    };
    let _guard = lock.lock().await;
    if let Err(error) = refresh_status(pool, source, &md5).await {
        tracing::warn!(%source, %md5, %error, "local map status refresh failed");
    }
}

async fn refresh_status(pool: &SqlitePool, source: &str, md5: &str) -> Result<()> {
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
    if changed {
        update_map_players(&mut tx, md5).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn update_map_players(conn: &mut SqliteConnection, md5: &str) -> Result<()> {
    let players: Vec<(i64, i64)> =
        sqlx::query_as("SELECT DISTINCT userid, mode FROM scores WHERE map_md5 = ?")
            .bind(md5)
            .fetch_all(&mut *conn)
            .await?;
    for (id, mode) in players {
        web::store_recomputed_stats(conn, id, mode, true).await?;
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
            "РќРµ СѓРґР°Р»РѕСЃСЊ РёР·РјРµРЅРёС‚СЊ СЃС‚Р°С‚СѓСЃ РєР°СЂС‚С‹.".into()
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
        return Ok(
            "Р’С‹Р±РµСЂРё РєР°СЂС‚Сѓ РёР· Songs Рё РґРѕР¶РґРёСЃСЊ РµС‘ РёРЅРґРµРєСЃР°С†РёРё."
                .into(),
        );
    };
    let auto = argument.is_some_and(|arg| arg.eq_ignore_ascii_case("auto"));
    if let Some(arg) = argument {
        let mut tx = pool.begin().await?;
        let cached: Option<i64> = if auto && !source.is_empty() {
            sqlx::query_scalar("SELECT status FROM local_map_status WHERE md5 = ? AND source = ?")
                .bind(md5)
                .bind(source)
                .fetch_optional(&mut *tx)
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
            .execute(&mut *tx)
            .await?;
        update_map_players(&mut tx, md5).await?;
        tx.commit().await?;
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
                "{title} [{version}] вЂ” {source} РїРѕРєР° РЅРµ РїРѕРґС‚РІРµСЂРґРёР» СЃС‚Р°С‚СѓСЃ."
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
        "РІСЂСѓС‡РЅСѓСЋ"
    } else if source.is_empty() {
        "РІСЃРµ РєР°СЂС‚С‹ Ranked"
    } else {
        source
    };
    Ok(format!("{title} [{version}] вЂ” {label} ({origin})"))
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
    max_combo: i64,
    map_max_combo: Option<i64>,
    n300: i64,
    n100: i64,
    n50: i64,
    nmiss: i64,
    ngeki: i64,
    nkatu: i64,
    mods: i64,
    submitted_at: i64,
    #[serde(skip)]
    position: i64,
    #[sqlx(skip)]
    weight: f64,
}

pub(crate) fn score_weight(index: usize) -> f64 {
    0.95_f64.powi(index as i32)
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
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&pool)
        .await?;
    let pool = if version < SCORE_DATA_VERSION {
        pool.close().await;
        let pool = crate::db::connect(config).await?;
        prepare_score_modes(config, &pool).await?;
        pool
    } else {
        pool
    };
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
    let mut top: Vec<TopScore> = sqlx::query_as(
        "WITH top AS (
            SELECT s.userid, m.artist, m.title, m.version, s.grade, s.pp, s.acc, s.score, s.mods,
                   s.max_combo,
                   CASE WHEN m.mode = (s.mode % 4) AND m.max_combo >= s.max_combo
                        THEN NULLIF(m.max_combo, 0) END AS map_max_combo,
                   s.n300, s.n100, s.n50, s.nmiss, s.ngeki, s.nkatu, s.submitted_at,
                   ROW_NUMBER() OVER (PARTITION BY s.userid ORDER BY s.pp DESC, s.id) AS position
            FROM scores s JOIN maps m ON m.md5 = s.map_md5
            WHERE s.status = 2 AND s.mode = ? AND m.status IN (2, 3)
         )
         SELECT * FROM top WHERE position <= 100 ORDER BY userid, position",
    )
    .bind(mode)
    .fetch_all(&pool)
    .await?;
    for score in &mut top {
        score.weight = score_weight((score.position - 1) as usize);
    }
    Ok(serde_json::json!({"players": players, "top": top}).to_string())
}
