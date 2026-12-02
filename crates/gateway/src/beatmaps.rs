use akatsuki_pp::{Beatmap as PpBeatmap, Difficulty};
use axum::body::Bytes;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::Config;

#[derive(Debug, Clone, Default)]
pub struct ParsedBeatmap {
    pub md5: String,
    pub akatsuki_id: i64,
    pub artist: String,
    pub title: String,
    pub version: String,
    pub creator: String,
    pub mode: i64,
    pub ar: f64,
    pub cs: f64,
    pub od: f64,
    pub hp: f64,
    pub bpm: f64,
    pub total_length: i64,
    pub max_combo: i64,
    pub diff: f64,
}

pub(crate) fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}:");
    text.lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .map(str::trim)
}

fn section<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let header = format!("[{name}]");
    let start = text.find(&header)? + header.len();
    let rest = &text[start..];
    let end = rest.find("\n[").unwrap_or(rest.len());
    Some(&rest[..end])
}

pub fn parse_osu(text: &str, bytes: &[u8]) -> ParsedBeatmap {
    let md5 = format!("{:x}", md5::compute(bytes));

    // osu! names files after the romanised Artist/Title fields, so those must
    // drive `filename` (and match bancho.py, which stores osu!api values).
    let artist = field(text, "Artist")
        .filter(|s| !s.is_empty())
        .or_else(|| field(text, "ArtistUnicode"))
        .unwrap_or("")
        .to_string();
    let title = field(text, "Title")
        .filter(|s| !s.is_empty())
        .or_else(|| field(text, "TitleUnicode"))
        .unwrap_or("")
        .to_string();
    let version = field(text, "Version").unwrap_or("").to_string();
    let creator = field(text, "Creator").unwrap_or("").to_string();

    let mode = field(text, "Mode")
        .and_then(|m| m.parse::<i64>().ok())
        .unwrap_or(0);

    let num = |key: &str, default: f64| {
        field(text, key)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(default)
    };

    let ar = field(text, "ApproachRate")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or_else(|| num("OverallDifficulty", 5.0));
    let cs = num("CircleSize", 4.0);
    let od = num("OverallDifficulty", 5.0);
    let hp = num("HPDrainRate", 5.0);

    let mut bpm = 0.0;
    if let Some(timing) = section(text, "TimingPoints") {
        for line in timing.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            let parts: Vec<&str> = line.split(',').collect();
            if parts.len() > 1 {
                let uninherited = parts.get(6).map(|v| *v == "1").unwrap_or(true);
                if uninherited {
                    if let Ok(beat_len) = parts[1].parse::<f64>() {
                        if beat_len > 0.0 {
                            bpm = 60000.0 / beat_len;
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut total_length = 0i64;
    if let Some(objects) = section(text, "HitObjects") {
        for line in objects.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            let parts: Vec<&str> = line.split(',').collect();
            let start: i64 = parts.first().and_then(|v| v.parse().ok()).unwrap_or(0);
            let object_type: i64 = parts.get(3).and_then(|v| v.parse().ok()).unwrap_or(0);
            let mut end = start;
            if object_type & 128 != 0 {
                if let Some(end_time) = parts.get(5).and_then(|v| v.parse().ok()) {
                    end = end_time;
                }
            } else if object_type & 2 != 0 {
                // slider: rough end time is not known without the curve, keep start
            }
            total_length = total_length.max(end);
        }
    }

    let (max_combo, diff) = match PpBeatmap::from_bytes(bytes) {
        Ok(map) => {
            let attrs = Difficulty::new().lazer(false).calculate(&map);
            (attrs.max_combo() as i64, attrs.stars())
        }
        Err(_) => (0, 0.0),
    };

    ParsedBeatmap {
        md5,
        akatsuki_id: field(text, "BeatmapID")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0),
        artist,
        title,
        version,
        creator,
        mode,
        ar,
        cs,
        od,
        hp,
        bpm,
        total_length,
        max_combo,
        diff,
    }
}

pub async fn import_dir(
    pool: &SqlitePool,
    config: &Config,
    dir: &Path,
) -> anyhow::Result<(usize, usize)> {
    let root = dir.to_owned();
    let files = tokio::task::spawn_blocking(move || crate::song_index::scan(&root)).await??;
    let known: HashSet<String> = sqlx::query_scalar("SELECT md5 FROM maps")
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    let cached: HashSet<String> = std::fs::read_dir(config.data_dir.join("osu"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension().is_some_and(|ext| ext == "osu"))
                .then(|| path.file_stem()?.to_str().map(str::to_owned))
                .flatten()
        })
        .collect();
    let total = files.len();
    let files: Vec<_> = files.into_iter()
        .filter(|(_, checksum)| !known.contains(checksum) || !cached.contains(checksum))
        .map(|(path, _)| path)
        .collect();

    let mut imported = 0usize;
    let mut skipped = total - files.len();
    println!("osu-local-import-progress {skipped} {total}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .max(1);
    let mut completed = skipped;
    for batch in files.chunks(workers) {
        // Bound parallel file reads and difficulty calculations; store one map at a time.
        let mut tasks = tokio::task::JoinSet::new();
        for path in batch.iter().cloned() {
            let pool = pool.clone();
            let config = config.clone();
            tasks.spawn(async move {
                let bytes = tokio::task::spawn_blocking(move || std::fs::read(path).ok()).await?;
                match bytes.filter(|bytes| !bytes.is_empty()) {
                    Some(bytes) => import_bytes(&pool, &config, bytes).await,
                    None => Ok(false),
                }
            });
        }
        while let Some(result) = tasks.join_next().await {
            if result?? {
                imported += 1;
            } else {
                skipped += 1;
            }
        }
        completed += batch.len();
        if completed % 100 < workers || completed == total {
            println!("osu-local-import-progress {completed} {total}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
    }

    Ok((imported, skipped))
}

static IMPORT_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn import_bytes(
    pool: &SqlitePool,
    config: &Config,
    bytes: Vec<u8>,
) -> anyhow::Result<bool> {
    let checksum = format!("{:x}", md5::compute(&bytes));
    if is_indexed(pool, &checksum).await? {
        let path = osu_file_path(config, &checksum);
        if !path.is_file() {
            tokio::task::spawn_blocking(move || write_osu_file(&path, &bytes)).await??;
        }
        return Ok(false);
    }
    let Some((bytes, parsed)) = tokio::task::spawn_blocking(move || {
        let text = std::str::from_utf8(&bytes).ok()?;
        let parsed = parse_osu(text, &bytes);
        Some((bytes, parsed))
    })
    .await?
    else {
        return Ok(false);
    };
    store_map(pool, config, bytes, parsed).await
}

async fn is_indexed(pool: &SqlitePool, checksum: &str) -> anyhow::Result<bool> {
    Ok(
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM maps WHERE md5 = ?)")
            .bind(checksum)
            .fetch_one(pool)
            .await?,
    )
}

pub async fn ensure_local_map(pool: &SqlitePool, config: &Config, checksum: &str, set_id: i64) {
    if !config.managed_local || !crate::local_server::valid_checksum(checksum) {
        return;
    }
    if !osu_file_path(config, checksum).is_file()
        || matches!(is_indexed(pool, checksum).await, Ok(false))
    {
        let songs = config.songs_dir.clone();
        let wanted = checksum.to_owned();
        let bytes = tokio::task::spawn_blocking(move || {
            let map = crate::pp::find_installed_map(&songs, set_id, &wanted).ok()?;
            let bytes = std::fs::read(map.path).ok()?;
            (format!("{:x}", md5::compute(&bytes)).eq_ignore_ascii_case(&wanted)).then_some(bytes)
        })
        .await;
        if let Ok(Some(bytes)) = bytes {
            if let Err(error) = import_bytes(pool, config, bytes).await {
                tracing::warn!(%error, "could not index a selected local map");
            }
        }
    }
    if let Err(error) = crate::local_server::retry_map_pp(config, pool, checksum).await {
        tracing::warn!(%error, %checksum, "could not retry PP recalculation for local map");
    }
}

async fn store_map(
    pool: &SqlitePool,
    config: &Config,
    bytes: Vec<u8>,
    parsed: ParsedBeatmap,
) -> anyhow::Result<bool> {
    let _writer = IMPORT_WRITE.lock().await;
    if is_indexed(pool, &parsed.md5).await? {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    let existing_set: Option<i64> = sqlx::query_scalar(
        "SELECT set_id FROM maps WHERE artist = ? AND title = ? AND creator = ? LIMIT 1",
    )
    .bind(&parsed.artist)
    .bind(&parsed.title)
    .bind(&parsed.creator)
    .fetch_optional(&mut *tx)
    .await?;
    let set_id = if let Some(id) = existing_set {
        id
    } else {
        let id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM mapsets")
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO mapsets (id, creator) VALUES (?, ?)")
            .bind(id)
            .bind(&parsed.creator)
            .execute(&mut *tx)
            .await?;
        id
    };
    let map_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM maps")
        .fetch_one(&mut *tx)
        .await?;
    let filename = client_filename(
        &parsed.artist,
        &parsed.title,
        &parsed.creator,
        &parsed.version,
    );
    let path = osu_file_path(config, &parsed.md5);
    tokio::task::spawn_blocking(move || write_osu_file(&path, &bytes)).await??;

    sqlx::query(
            "INSERT INTO maps (md5, id, set_id, status, akatsuki_id, artist, title, version, creator, filename, \
             last_update, total_length, max_combo, plays, passes, mode, bpm, cs, ar, od, hp, diff, submit_date) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&parsed.md5)
        .bind(map_id)
        .bind(set_id)
        .bind(if config.managed_local && config.local_status_source.is_empty() { 2 } else { 0 })
        .bind(parsed.akatsuki_id)
        .bind(&parsed.artist)
        .bind(&parsed.title)
        .bind(&parsed.version)
        .bind(&parsed.creator)
        .bind(&filename)
        .bind(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string())
        .bind(parsed.total_length)
        .bind(parsed.max_combo)
        .bind(parsed.mode)
        .bind(parsed.bpm)
        .bind(parsed.cs)
        .bind(parsed.ar)
        .bind(parsed.od)
        .bind(parsed.hp)
        .bind(parsed.diff)
        .bind(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string())
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(true)
}

/// Import only the `.osu` files from a downloaded official `.osz` archive.
/// Audio and image assets are returned to the game client but are not retained
/// by the server; the cached beatmap files are enough for status checks and PP.
pub async fn import_osz_bytes(
    pool: &SqlitePool,
    config: &Config,
    official_set_id: i64,
    status: i64,
    archive: Bytes,
) -> anyhow::Result<usize> {
    let parsed_files = tokio::task::spawn_blocking(move || extract_osu_files(archive)).await??;
    if parsed_files.is_empty() {
        anyhow::bail!("downloaded beatmapset contains no readable .osu files");
    }

    let osu_dir = config.data_dir.join("osu");
    std::fs::create_dir_all(&osu_dir)?;
    let now = chrono::Utc::now();
    let now_timestamp = now.timestamp();
    let now_string = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let _writer = IMPORT_WRITE.lock().await;
    let status = if config.managed_local {
        if config.local_status_source.is_empty() {
            2
        } else {
            0
        }
    } else {
        status
    };
    let mut transaction = pool.begin().await?;

    let mut local_set_id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM mapsets WHERE official_set_id = ? LIMIT 1")
            .bind(official_set_id)
            .fetch_optional(&mut *transaction)
            .await?;

    if local_set_id.is_none() {
        // A set may have been imported from disk before the online Direct
        // download. Attach it when one of its maps has the same MD5.
        for (_, parsed) in &parsed_files {
            let matching_set: Option<i64> = sqlx::query_scalar(
                "SELECT maps.set_id FROM maps \
                 JOIN mapsets ON mapsets.id = maps.set_id \
                 WHERE maps.md5 = ? AND (mapsets.official_set_id IS NULL OR mapsets.official_set_id = ?) \
                 LIMIT 1",
            )
            .bind(&parsed.md5)
            .bind(official_set_id)
            .fetch_optional(&mut *transaction)
            .await?;
            if matching_set.is_some() {
                local_set_id = matching_set;
                break;
            }
        }
    }

    let local_set_id = match local_set_id {
        Some(id) => id,
        None => {
            let max_mapset: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM mapsets")
                .fetch_one(&mut *transaction)
                .await?;
            let max_map: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(set_id), 0) FROM maps")
                .fetch_one(&mut *transaction)
                .await?;
            let id = max_mapset.max(max_map) + 1;
            let creator = parsed_files
                .first()
                .map(|(_, parsed)| parsed.creator.as_str())
                .unwrap_or_default();
            sqlx::query("INSERT INTO mapsets (id, creator, official_set_id) VALUES (?, ?, ?)")
                .bind(id)
                .bind(creator)
                .bind(official_set_id)
                .execute(&mut *transaction)
                .await?;
            id
        }
    };

    // A locally imported map can be associated with its official set without
    // changing its local set ID (which may already be referenced by favourites).
    sqlx::query("UPDATE mapsets SET official_set_id = ? WHERE id = ? AND official_set_id IS NULL")
        .bind(official_set_id)
        .bind(local_set_id)
        .execute(&mut *transaction)
        .await?;

    let mut inserted = 0usize;
    let mut ineligible_existing = Vec::new();
    let mut local_beatmaps = Vec::new();
    for (bytes, parsed) in parsed_files {
        let existing: Option<(i64, i64)> =
            sqlx::query_as("SELECT id, frozen FROM maps WHERE md5 = ? LIMIT 1")
                .bind(&parsed.md5)
                .fetch_optional(&mut *transaction)
                .await?;

        let filename = client_filename(
            &parsed.artist,
            &parsed.title,
            &parsed.creator,
            &parsed.version,
        );
        write_osu_file(&osu_dir.join(format!("{}.osu", parsed.md5)), &bytes)?;
        if config.managed_local {
            local_beatmaps.push(parsed.md5.clone());
        }

        if let Some((_map_id, frozen)) = existing {
            if frozen == 0 && !config.managed_local {
                sqlx::query(
                    "UPDATE maps SET status = ?, status_checked_at = ?, akatsuki_id = ?, \
                     filename = ?, last_update = ? WHERE md5 = ? AND frozen = 0",
                )
                .bind(status)
                .bind(now_timestamp)
                .bind(parsed.akatsuki_id)
                .bind(filename)
                .bind(&now_string)
                .bind(&parsed.md5)
                .execute(&mut *transaction)
                .await?;
                if !matches!(status, 2 | 3) {
                    ineligible_existing.push(parsed.md5.clone());
                }
            }
            continue;
        }

        let map_id = if !config.managed_local && parsed.akatsuki_id > 0 {
            parsed.akatsuki_id
        } else {
            sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM maps")
                .fetch_one(&mut *transaction)
                .await?
        };
        sqlx::query(
            "INSERT INTO maps (md5, id, set_id, status, akatsuki_id, artist, title, version, creator, filename, \
             last_update, total_length, max_combo, plays, passes, mode, bpm, cs, ar, od, hp, diff, submit_date, \
             status_checked_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&parsed.md5)
        .bind(map_id)
        .bind(local_set_id)
        .bind(status)
        .bind(parsed.akatsuki_id)
        .bind(&parsed.artist)
        .bind(&parsed.title)
        .bind(&parsed.version)
        .bind(&parsed.creator)
        .bind(filename)
        .bind(&now_string)
        .bind(parsed.total_length)
        .bind(parsed.max_combo)
        .bind(parsed.mode)
        .bind(parsed.bpm)
        .bind(parsed.cs)
        .bind(parsed.ar)
        .bind(parsed.od)
        .bind(parsed.hp)
        .bind(parsed.diff)
        .bind(&now_string)
        .bind(now_timestamp)
        .execute(&mut *transaction)
        .await?;
        inserted += 1;
    }

    transaction.commit().await?;
    for md5 in ineligible_existing {
        clear_ineligible_score_pp(pool, &md5).await?;
    }
    drop(_writer);
    for checksum in local_beatmaps {
        if let Err(error) = crate::local_server::retry_map_pp(config, pool, &checksum).await {
            tracing::warn!(%error, %checksum, "could not retry PP recalculation for downloaded map");
        }
    }
    Ok(inserted)
}

fn extract_osu_files(archive: Bytes) -> anyhow::Result<Vec<(Vec<u8>, ParsedBeatmap)>> {
    use std::io::Read;

    const MAX_FILES: usize = 500;
    const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;
    const MAX_TOTAL_SIZE: usize = 100 * 1024 * 1024;

    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
    let mut parsed = Vec::new();
    let mut total_size = 0usize;
    for index in 0..zip.len() {
        if parsed.len() >= MAX_FILES {
            anyhow::bail!("beatmapset contains too many .osu files");
        }
        let mut entry = zip.by_index(index)?;
        if !entry
            .name()
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".osu"))
        {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .by_ref()
            .take(MAX_FILE_SIZE + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_SIZE {
            continue;
        }
        total_size = total_size.saturating_add(bytes.len());
        if total_size > MAX_TOTAL_SIZE {
            anyhow::bail!("beatmapset .osu files exceed the extraction size limit");
        }
        let text = String::from_utf8_lossy(&bytes);
        let map = parse_osu(&text, &bytes);
        if !map.md5.is_empty() {
            parsed.push((bytes, map));
        }
    }
    Ok(parsed)
}

async fn clear_ineligible_score_pp(pool: &SqlitePool, md5: &str) -> anyhow::Result<()> {
    let affected_stats: Vec<(i64, i64)> =
        sqlx::query_as("SELECT DISTINCT userid, mode FROM scores WHERE map_md5 = ? AND status = 2")
            .bind(md5)
            .fetch_all(pool)
            .await?;

    sqlx::query(
        "UPDATE scores SET pp = 0, \
         status = CASE WHEN status = 2 THEN 1 ELSE status END \
         WHERE map_md5 = ? AND (status = 2 OR pp <> 0)",
    )
    .bind(md5)
    .execute(pool)
    .await?;

    for (user_id, mode) in affected_stats {
        let _ = crate::api::web::recompute_stats(pool, user_id, mode).await;
    }
    Ok(())
}

/// Refresh cached statuses from Akatsuki. Concurrency defaults to eight and can
/// be set with `AKATSUKI_CONCURRENCY` (clamped to 1..=16). Successful results
/// are cached for 24 hours; moderator overrides are never overwritten.
pub async fn sync_akatsuki_statuses(
    pool: &SqlitePool,
    config: &Config,
    force: bool,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp();
    let cutoff = now - 24 * 60 * 60;
    let rows: Vec<(String, i64)> = if force {
        sqlx::query_as("SELECT md5, akatsuki_id FROM maps WHERE frozen = 0")
            .fetch_all(pool)
            .await?
    } else {
        sqlx::query_as(
            "SELECT md5, akatsuki_id FROM maps \
             WHERE frozen = 0 AND (status_checked_at <= ? OR \
               (status NOT IN (2, 3) AND EXISTS (\
                 SELECT 1 FROM scores WHERE scores.map_md5 = maps.md5 \
                   AND (scores.status = 2 OR scores.pp <> 0))))",
        )
        .bind(cutoff)
        .fetch_all(pool)
        .await?
    };
    let total = rows.len();
    println!("osu-local-status-progress 0 {total}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let mut lookups: HashMap<i64, Vec<String>> = HashMap::new();
    let mut missing_ids = 0usize;

    for (md5, mut akatsuki_id) in rows {
        if akatsuki_id <= 0 {
            let path = osu_file_path(config, &md5);
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(text) = String::from_utf8(bytes) {
                    akatsuki_id = field(&text, "BeatmapID")
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0);
                    if akatsuki_id > 0 {
                        sqlx::query("UPDATE maps SET akatsuki_id = ? WHERE md5 = ?")
                            .bind(akatsuki_id)
                            .bind(&md5)
                            .execute(pool)
                            .await?;
                    }
                }
            }
        }
        if akatsuki_id <= 0 {
            missing_ids += 1;
            sqlx::query(
                "UPDATE maps SET status = 0, status_checked_at = ? WHERE md5 = ? AND frozen = 0",
            )
            .bind(now)
            .bind(md5)
            .execute(pool)
            .await?;
            continue;
        }
        lookups.entry(akatsuki_id).or_default().push(md5);
    }

    let mut completed = missing_ids;
    let mut updated = 0usize;
    let mut failed = 0usize;
    let concurrency = std::env::var("AKATSUKI_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(8)
        .clamp(1, 16);
    let lookups: Vec<_> = lookups.into_iter().collect();
    for chunk in lookups.chunks(concurrency) {
        let mut tasks = tokio::task::JoinSet::new();
        for (id, maps) in chunk {
            let id = *id;
            let maps = maps.clone();
            tasks.spawn_blocking(move || {
                let result = crate::akatsuki::ranked_status(id);
                (id, maps, result)
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((id, maps, Ok(status))) => {
                    completed += maps.len();
                    let map_count = maps.len();
                    sqlx::query(
                        "UPDATE maps SET status = ?, status_checked_at = ? \
                         WHERE akatsuki_id = ? AND frozen = 0",
                    )
                    .bind(status)
                    .bind(now)
                    .bind(id)
                    .execute(pool)
                    .await?;
                    if !matches!(status, 2 | 3) {
                        for md5 in &maps {
                            clear_ineligible_score_pp(pool, md5).await?;
                        }
                    }
                    updated += map_count;
                }
                Ok((id, maps, Err(error))) => {
                    completed += maps.len();
                    failed += 1;
                    let retry_at = now - 24 * 60 * 60 + 30 * 60;
                    sqlx::query(
                        "UPDATE maps SET status = CASE WHEN status_checked_at = 0 THEN 0 ELSE status END, \
                         status_checked_at = ? WHERE akatsuki_id = ? AND frozen = 0",
                    )
                    .bind(retry_at)
                    .bind(id)
                    .execute(pool)
                    .await?;
                    if failed <= 3 {
                        tracing::warn!(beatmap_id = id, map_count = maps.len(), %error, "Akatsuki status lookup failed");
                    }
                }
                Err(error) => {
                    failed += 1;
                    tracing::warn!(%error, "Akatsuki status worker failed");
                }
            }
            if completed % 25 == 0 || completed == total {
                println!("osu-local-status-progress {completed} {total}");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
        }
    }
    if completed < total {
        println!("osu-local-status-progress {total} {total}");
    }
    println!("Akatsuki statuses: updated {updated}, missing IDs {missing_ids}, failed {failed}");
    Ok(())
}

/// Fix rows imported before the filename fix: they stored on-disk names like
/// `1028484.osu` or names built from Unicode metadata, while the client asks
/// about `{Artist} - {Title} ({Creator}) [{Version}].osu` (romanised fields).
/// Re-reads metadata from the stored .osu copies.
pub async fn normalize_filenames(pool: &SqlitePool, config: &Config) -> anyhow::Result<()> {
    let rows: Vec<(String, String, String, String, String, String)> =
        sqlx::query_as("SELECT md5, artist, title, creator, version, filename FROM maps")
            .fetch_all(pool)
            .await?;
    for (md5, artist, title, creator, version, filename) in rows {
        // Already consistent with the stored metadata: nothing to re-read.
        if filename == client_filename(&artist, &title, &creator, &version) {
            continue;
        }
        let Ok(bytes) = std::fs::read(osu_file_path(config, &md5)) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let get = |key: &str, fallback: &str| {
            field(&text, key)
                .filter(|s| !s.is_empty())
                .or_else(|| field(&text, fallback))
                .unwrap_or("")
                .to_string()
        };
        let artist = get("Artist", "ArtistUnicode");
        let title = get("Title", "TitleUnicode");
        let creator = field(&text, "Creator").unwrap_or("").to_string();
        let version = field(&text, "Version").unwrap_or("").to_string();
        let filename = client_filename(&artist, &title, &creator, &version);
        sqlx::query(
            "UPDATE maps SET filename = ?, artist = ?, title = ? \
             WHERE md5 = ? AND (filename != ? OR artist != ? OR title != ?)",
        )
        .bind(&filename)
        .bind(&artist)
        .bind(&title)
        .bind(&md5)
        .bind(&filename)
        .bind(&artist)
        .bind(&title)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Filename the osu! client uses when requesting beatmap info, matching
/// bancho.py's `IGNORED_BEATMAP_CHARS` (chars invalid in Windows filenames).
pub fn client_filename(artist: &str, title: &str, creator: &str, version: &str) -> String {
    format!("{artist} - {title} ({creator}) [{version}].osu")
        .chars()
        .filter(|c| !matches!(c, ':' | '\\' | '/' | '*' | '<' | '>' | '?' | '"' | '|'))
        .collect()
}

fn write_osu_file(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    st_core::session::write_atomic_bytes(path, bytes)
}

pub fn osu_file_path(config: &Config, map_md5: &str) -> PathBuf {
    config.data_dir.join("osu").join(format!("{map_md5}.osu"))
}

/// Build an .osz archive for a beatmapset from the imported .osu files.
pub fn build_osz(config: &Config, maps: &[(String, String)]) -> Option<Vec<u8>> {
    use std::io::Write;

    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (md5, filename) in maps {
            let path = osu_file_path(config, md5);
            let bytes = std::fs::read(path).ok()?;
            if zip.start_file(filename.as_str(), options).is_err() {
                continue;
            }
            let _ = zip.write_all(&bytes);
        }
        zip.finish().ok()?;
    }
    Some(cursor.into_inner())
}
