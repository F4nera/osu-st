use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const UNIX_TICKS: i64 = 621_355_968_000_000_000;
const FILETIME_OFFSET: i64 = 504_911_232_000_000_000;
const RELAX: i64 = 1 << 7;
const AUTOPILOT: i64 = 1 << 13;
const TARGET_PRACTICE: i64 = 1 << 23;

pub struct Replay<'a> {
    pub version: &'a str,
    pub beatmap: &'a str,
    pub username: &'a str,
    pub counts: [i64; 6],
    pub score: i64,
    pub combo: i64,
    pub perfect: bool,
    pub mods: i64,
    pub ticks: i64,
    pub frames: &'a [u8],
}

impl Replay<'_> {
    fn encode(&self, replay_hash: &str) -> Option<Vec<u8>> {
        let version: u32 = self
            .version
            .trim_start_matches('b')
            .get(..8)?
            .parse()
            .ok()?;
        // Stable sends the LZMA stream as a separate multipart field.
        if self.frames.len() <= 13 || self.frames[0] >= 225 || self.mods & TARGET_PRACTICE != 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(self.frames.len() + 180);
        bytes.push(0); // osu!standard
        bytes.extend(version.to_le_bytes());
        write_string(&mut bytes, self.beatmap);
        write_string(&mut bytes, self.username);
        write_string(&mut bytes, replay_hash);
        for count in self.counts {
            bytes.extend(u16::try_from(count).ok()?.to_le_bytes());
        }
        bytes.extend(i32::try_from(self.score).ok()?.to_le_bytes());
        bytes.extend(u16::try_from(self.combo).ok()?.to_le_bytes());
        bytes.push(u8::from(self.perfect));
        bytes.extend(u32::try_from(self.mods).ok()?.to_le_bytes());
        bytes.push(0); // The submission does not contain a life graph.
        bytes.extend(self.ticks.to_le_bytes());
        bytes.extend(i32::try_from(self.frames.len()).ok()?.to_le_bytes());
        bytes.extend_from_slice(self.frames);
        bytes.extend(0_i64.to_le_bytes()); // Local replay, no online score ID.
        Some(bytes)
    }
}

fn write_string(bytes: &mut Vec<u8>, value: &str) {
    write_byte_string(bytes, value.as_bytes());
}

fn write_byte_string(bytes: &mut Vec<u8>, value: &[u8]) {
    if value.is_empty() {
        bytes.push(0);
        return;
    }
    bytes.push(0x0b);
    let mut length = value.len();
    while length >= 128 {
        bytes.push((length as u8 & 127) | 128);
        length >>= 7;
    }
    bytes.push(length as u8);
    bytes.extend_from_slice(value);
}

pub fn timestamp(raw: &str, received: chrono::DateTime<chrono::Utc>) -> i64 {
    use chrono::Timelike as _;

    let played_at = chrono::NaiveDateTime::parse_from_str(raw, "%y%m%d%H%M%S")
        .map(|date| {
            let time = date.and_utc();
            time.with_nanosecond(received.nanosecond()).unwrap_or(time)
        })
        .or_else(|_| {
            chrono::DateTime::parse_from_rfc3339(raw).map(|date| date.with_timezone(&chrono::Utc))
        })
        .unwrap_or(received);
    UNIX_TICKS
        + played_at.timestamp() * 10_000_000
        + i64::from(played_at.timestamp_subsec_nanos() / 100)
}

fn queue_dir(data_dir: &Path, user_id: i64) -> PathBuf {
    data_dir.join("replay-import").join(user_id.to_string())
}

fn encode_pending(replay: &Replay<'_>) -> Option<(String, Vec<u8>)> {
    if replay.mods & (RELAX | AUTOPILOT) == 0
        || !crate::local_server::valid_checksum(replay.beatmap)
    {
        return None;
    }

    let mut digest = md5::Context::new();
    digest.consume(replay.beatmap);
    digest.consume(replay.username);
    digest.consume(replay.ticks.to_le_bytes());
    digest.consume(replay.score.to_le_bytes());
    digest.consume(replay.mods.to_le_bytes());
    digest.consume(replay.frames);
    let hash = format!("{:x}", digest.finalize());
    let bytes = replay.encode(&hash)?;
    let file_time = replay.ticks - FILETIME_OFFSET;
    Some((format!("{}-{file_time}-{hash}.osr", replay.beatmap), bytes))
}

pub async fn stage(
    conn: &mut sqlx::SqliteConnection,
    score_id: i64,
    user_id: i64,
    replay: &Replay<'_>,
) -> Result<(), sqlx::Error> {
    let Some((filename, bytes)) = encode_pending(replay) else {
        tracing::debug!("local replay import skipped a score with unsupported replay data");
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO local_replay_queue (score_id, userid, filename, data) VALUES (?, ?, ?, ?)",
    )
    .bind(score_id)
    .bind(user_id)
    .bind(filename)
    .bind(bytes)
    .execute(conn)
    .await?;
    Ok(())
}

fn export_pending(
    data_dir: &Path,
    user_id: i64,
    filename: &str,
    bytes: &[u8],
) -> std::io::Result<bool> {
    let name = Path::new(filename);
    let hash = name
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.rsplit_once('-'))
        .map(|(_, hash)| hash)
        .filter(|hash| crate::local_server::valid_checksum(hash));
    let Some(hash) =
        hash.filter(|_| name.file_name().and_then(|name| name.to_str()) == Some(filename))
    else {
        return Err(std::io::Error::other("invalid local replay filename"));
    };
    let dir = queue_dir(data_dir, user_id);
    if dir.join(format!("{hash}.done")).is_file() {
        return Ok(true);
    }
    fs::create_dir_all(&dir)?;
    let path = dir.join(filename);
    if read_snapshot(&path)?.as_deref() != Some(bytes) {
        let temp = path.with_extension(format!("{}.pending", rand::random::<u64>()));
        write_new(&temp, bytes)?;
        if let Err(error) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    }
    Ok(false)
}

async fn export_outbox(data_dir: &Path) -> anyhow::Result<()> {
    use sqlx::{sqlite::SqliteConnectOptions, Connection as _, SqliteConnection};
    let path = data_dir.join("osu.db");
    if !path.is_file() {
        return Ok(());
    }
    let mut conn =
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path)).await?;
    let has_outbox: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'local_replay_queue')",
    ).fetch_one(&mut conn).await?;
    if !has_outbox {
        return Ok(());
    }
    let rows: Vec<(i64, i64, String, Vec<u8>)> = sqlx::query_as(
        "SELECT score_id, userid, filename, data FROM local_replay_queue ORDER BY score_id",
    )
    .fetch_all(&mut conn)
    .await?;
    for (id, user, name, bytes) in rows {
        match export_pending(data_dir, user, &name, &bytes) {
            Ok(true) => {
                sqlx::query("DELETE FROM local_replay_queue WHERE score_id = ?")
                    .bind(id)
                    .execute(&mut conn)
                    .await?;
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, id, "could not export queued local replay"),
        }
    }
    Ok(())
}

fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Option<&'a [u8]> {
    let (value, rest) = bytes.split_at_checked(count)?;
    *bytes = rest;
    Some(value)
}

fn score_db_string<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    match take(bytes, 1)?[0] {
        0 => Some(&[]),
        0x0b => {
            let mut size = 0_u32;
            for shift in (0..32).step_by(7) {
                let byte = take(bytes, 1)?[0];
                if shift == 28 && byte > 15 {
                    return None;
                }
                size |= u32::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    return take(bytes, size as usize);
                }
            }
            None
        }
        _ => None,
    }
}

fn score_db_number(bytes: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take(bytes, 4)?.try_into().ok()?))
}

struct ScoreGroup<'a> {
    beatmap: &'a [u8],
    scores: Vec<std::borrow::Cow<'a, [u8]>>,
}

struct ScoreDatabase<'a> {
    version: u32,
    groups: Vec<ScoreGroup<'a>>,
    hashes: HashSet<Vec<u8>>,
}

impl<'a> ScoreDatabase<'a> {
    fn parse(mut bytes: &'a [u8]) -> Option<Self> {
        let version = score_db_number(&mut bytes)?;
        let group_count = score_db_number(&mut bytes)?;
        let mut groups = Vec::new();
        let mut hashes = HashSet::new();
        for _ in 0..group_count {
            let beatmap = score_db_string(&mut bytes)?;
            let score_count = score_db_number(&mut bytes)?;
            let mut scores = Vec::new();
            for _ in 0..score_count {
                let start = bytes;
                take(&mut bytes, 5)?; // Mode and client version
                score_db_string(&mut bytes)?; // Beatmap checksum
                score_db_string(&mut bytes)?; // Player name
                hashes.insert(score_db_string(&mut bytes)?.to_vec());
                take(&mut bytes, 19)?; // Hit counts, score, combo and perfect flag
                let mods = score_db_number(&mut bytes)?;
                score_db_string(&mut bytes)?; // Life graph placeholder
                take(&mut bytes, 8)?; // Timestamp
                if score_db_number(&mut bytes)? != u32::MAX {
                    return None;
                }
                take(&mut bytes, 8)?; // Online score ID
                if i64::from(mods) & TARGET_PRACTICE != 0 {
                    take(&mut bytes, 8)?;
                }
                scores.push(std::borrow::Cow::Borrowed(
                    &start[..start.len() - bytes.len()],
                ));
            }
            groups.push(ScoreGroup { beatmap, scores });
        }
        bytes.is_empty().then_some(Self {
            version,
            groups,
            hashes,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = self.version.to_le_bytes().to_vec();
        bytes.extend((self.groups.len() as u32).to_le_bytes());
        for group in &self.groups {
            write_byte_string(&mut bytes, group.beatmap);
            bytes.extend((group.scores.len() as u32).to_le_bytes());
            for score in &group.scores {
                bytes.extend_from_slice(score);
            }
        }
        bytes
    }
}

struct PendingScore {
    source: PathBuf,
    hash: String,
    beatmap: String,
    replay_name: String,
    replay: Vec<u8>,
    record: Vec<u8>,
}

impl PendingScore {
    fn read(path: PathBuf) -> Option<Self> {
        let stem = path.file_stem()?.to_str()?;
        let (replay_stem, hash) = stem.rsplit_once('-')?;
        let (beatmap, file_time) = replay_stem.split_once('-')?;
        if !crate::local_server::valid_checksum(hash)
            || !crate::local_server::valid_checksum(beatmap)
        {
            return None;
        }
        let file_time: i64 = file_time.parse().ok()?;
        let replay = fs::read(&path).ok()?;
        let mut rest = replay.as_slice();
        if take(&mut rest, 5)?[0] != 0 || score_db_string(&mut rest)? != beatmap.as_bytes() {
            return None;
        }
        score_db_string(&mut rest)?; // Player name
        if score_db_string(&mut rest)? != hash.as_bytes() {
            return None;
        }
        take(&mut rest, 19)?;
        let mods = i64::from(score_db_number(&mut rest)?);
        if mods & (RELAX | AUTOPILOT) == 0 || mods & TARGET_PRACTICE != 0 {
            return None;
        }
        score_db_string(&mut rest)?;
        let ticks = i64::from_le_bytes(take(&mut rest, 8)?.try_into().ok()?);
        if ticks.checked_sub(FILETIME_OFFSET)? != file_time {
            return None;
        }

        let mut record = replay[..replay.len() - rest.len()].to_vec();
        let length = score_db_number(&mut rest)? as usize;
        let frames = take(&mut rest, length)?;
        if frames.len() <= 13 || frames[0] >= 225 || rest != [0; 8] {
            return None;
        }
        // scores.db keeps the replay header and references frames in Data/r.
        record.extend_from_slice(&u32::MAX.to_le_bytes());
        record.extend_from_slice(rest);
        Some(Self {
            hash: hash.to_owned(),
            beatmap: beatmap.to_owned(),
            replay_name: format!("{replay_stem}.osr"),
            source: path,
            replay,
            record,
        })
    }

    fn acknowledge(&self) -> std::io::Result<()> {
        let parent = self
            .source
            .parent()
            .ok_or_else(|| std::io::Error::other("missing replay queue directory"))?;
        fs::write(parent.join(format!("{}.done", self.hash)), [])?;
        match fs::remove_file(&self.source) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

fn may_write(game: &Path) -> std::io::Result<bool> {
    Ok(game.join("osu!.exe").is_file() && !st_core::process::game_or_updater_running()?)
}

fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    if let Err(error) = file.write_all(data).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn read_snapshot(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn queue_entries(root: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
}

fn open_sync_lock(backups: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0);
    }
    options.open(backups.join("sync.lock"))
}

fn sync_scores_if_ready(
    game: &Path,
    pending: &[PendingScore],
    backups: &Path,
    ready: impl Fn() -> std::io::Result<bool>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    if pending.is_empty() || !ready()? {
        return Ok(());
    }

    fs::create_dir_all(backups)?;
    let _sync_lock = open_sync_lock(backups)?;
    let db_path = game.join("scores.db");
    let Some(original) = read_snapshot(&db_path)? else {
        // Stable initializes its own database. Leave the queue pending until then.
        return Ok(());
    };
    let mut database = ScoreDatabase::parse(&original)
        .context("unrecognized or incomplete osu!stable scores.db")?;
    let replay_dir = game.join("Data/r");
    let stage_id = format!(
        "{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    );
    let mut added = 0;
    let mut confirmed = Vec::new();
    for score in pending {
        if database.hashes.contains(score.hash.as_bytes()) {
            confirmed.push(score);
            continue;
        }
        if !ready()? {
            return Ok(());
        }
        fs::create_dir_all(&replay_dir)?;
        let path = replay_dir.join(&score.replay_name);
        if let Some(existing) = read_snapshot(&path)? {
            if existing != score.replay {
                tracing::warn!(file = %score.replay_name, "local replay filename already in use");
                continue;
            }
        } else {
            // Install the replay first. If the database update is interrupted,
            // the next sync can reuse this complete file and finish the entry.
            let stage = path.with_extension(format!("{stage_id}.pending"));
            write_new(&stage, &score.replay)?;
            let result = ready().and_then(|ready| {
                if ready {
                    fs::hard_link(&stage, &path)
                } else {
                    Ok(())
                }
            });
            let _ = fs::remove_file(&stage);
            result?;
            if !path.is_file() {
                return Ok(());
            }
        }

        let beatmap = score.beatmap.as_bytes();
        let entry = std::borrow::Cow::Borrowed(score.record.as_slice());
        if let Some(group) = database
            .groups
            .iter_mut()
            .find(|group| group.beatmap == beatmap)
        {
            group.scores.push(entry);
        } else {
            database.groups.push(ScoreGroup {
                beatmap,
                scores: vec![entry],
            });
        }
        database.hashes.insert(score.hash.as_bytes().to_vec());
        confirmed.push(score);
        added += 1;
    }

    if added > 0 {
        if !ready()? {
            return Ok(());
        }
        let digest = md5::compute(&original);
        let backup = backups.join(format!("scores-{digest:x}.db"));
        if !backup.is_file() {
            write_new(&backup, &original)?;
        }
        anyhow::ensure!(
            fs::read(&backup)? == original,
            "could not verify the scores.db backup"
        );
        let stage = game.join(format!("osu-st-scores-{stage_id}.pending"));
        write_new(&stage, &database.encode())?;
        let result = (|| -> anyhow::Result<bool> {
            if !ready()? || fs::read(&db_path)? != original {
                return Ok(false);
            }
            fs::rename(&stage, &db_path).context("could not replace osu!stable scores.db")?;
            Ok(true)
        })();
        let _ = fs::remove_file(&stage);
        if !result? {
            return Ok(());
        }
        tracing::info!(added, "saved RX/AP scores to osu!stable local records");
    }
    for score in confirmed {
        score.acknowledge()?;
    }
    Ok(())
}

pub async fn flush(config: &crate::config::Config) {
    let Some(game) = config.replay_game_dir.as_ref() else {
        return;
    };
    let data_dirs: Vec<_> = if config.gateway_mode {
        config
            .gateway_profiles
            .iter()
            .filter(|profile| profile.is_local)
            .map(|profile| st_core::paths::local_server_dir(&profile.id))
            .collect()
    } else if config.managed_local {
        vec![config.data_dir.clone()]
    } else {
        return;
    };
    for dir in &data_dirs {
        if let Err(error) = export_outbox(dir).await {
            tracing::warn!(%error, "could not read local replay queue");
        }
    }
    let pending: Vec<_> = data_dirs
        .iter()
        .flat_map(|dir| queue_entries(&dir.join("replay-import")))
        .filter(|profile| profile.file_type().is_ok_and(|kind| kind.is_dir()))
        .flat_map(|profile| queue_entries(&profile.path()))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "osr"))
        .filter_map(PendingScore::read)
        .collect();
    let backups = st_core::paths::app_dir().join("replay-import-backups");
    if let Err(error) = sync_scores_if_ready(game, &pending, &backups, || may_write(game)) {
        tracing::warn!(%error, "could not sync local RX/AP scores; retrying on the next launch");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_scores_sync_preserves_vanilla_and_deduplicates_rx_ap() -> anyhow::Result<()> {
        use sqlx::{sqlite::SqliteConnectOptions, Connection as _, SqliteConnection};

        let home = std::env::temp_dir().join(format!(
            "osu-st-scores-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        fs::create_dir(&home)?;
        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let home = TestDir(home);
        let game = home.0.join("game");
        let backups = home.0.join("backups");
        let queue = home.0.join("queue");
        fs::create_dir(&game)?;
        fs::create_dir(&queue)?;
        fs::write(game.join("osu!.exe"), [])?;
        let initial = [20261118_u32.to_le_bytes(), 0_u32.to_le_bytes()].concat();
        let db_path = game.join("scores.db");
        let mut original = ScoreDatabase::parse(&initial).unwrap();
        let beatmap = "0493f48d6330125c9e7d92f4d0eb179e";
        let other_map = "f1b8cfb47bf82791e65dca487ea5be4d";
        let vanilla_hash = "ef7d0cd993cf719d7a8a43a299730bd1";
        let frames = [0x5d; 14];
        let mut replay = Replay {
            version: "b20261118",
            beatmap,
            username: "test",
            counts: [100, 0, 0, 0, 0, 0],
            score: 10000,
            combo: 100,
            perfect: true,
            mods: 0,
            ticks: UNIX_TICKS + 10_000_000,
            frames: &frames,
        };
        let mut vanilla = replay.encode(vanilla_hash).unwrap();
        vanilla.truncate(vanilla.len() - 4 - frames.len() - 8);
        vanilla.extend_from_slice(&u32::MAX.to_le_bytes());
        vanilla.extend_from_slice(&0_i64.to_le_bytes());
        original.groups.push(ScoreGroup {
            beatmap: beatmap.as_bytes(),
            scores: vec![std::borrow::Cow::Borrowed(&vanilla)],
        });
        let original = original.encode();
        fs::write(&db_path, &original)?;
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(queue.join("osu.db"))
                .create_if_missing(true),
        )
        .await?;
        sqlx::query("CREATE TABLE scores (id INTEGER PRIMARY KEY, userid INTEGER)")
            .execute(&mut db)
            .await?;
        sqlx::raw_sql(include_str!("../migrations/0012_local_score_recovery.sql"))
            .execute(&mut db)
            .await?;
        replay.mods = RELAX;
        replay.ticks += 10;
        let mut aborted = db.begin().await?;
        stage(&mut aborted, 1, 1, &replay).await?;
        aborted.rollback().await?;
        export_outbox(&queue).await?;
        assert!(!queue_dir(&queue, 1).exists());
        let mut committed = db.begin().await?;
        stage(&mut committed, 1, 1, &replay).await?;
        replay.mods = AUTOPILOT;
        replay.ticks += 10;
        replay.beatmap = other_map;
        stage(&mut committed, 2, 1, &replay).await?;
        committed.commit().await?;
        export_outbox(&queue).await?;
        let pending_jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM local_replay_queue")
            .fetch_one(&mut db)
            .await?;
        assert_eq!(pending_jobs, 2);

        let pending: Vec<_> = queue_entries(&queue_dir(&queue, 1))
            .map(|entry| PendingScore::read(entry.path()).unwrap())
            .collect();
        assert_eq!(pending.len(), 2);
        // Use the fixture regardless of whether a real client is running.
        let ready = || Ok(true);
        sync_scores_if_ready(&game, &pending, &backups, ready)?;
        let updated = fs::read(&db_path)?;
        let parsed = ScoreDatabase::parse(&updated).unwrap();
        assert_eq!(parsed.groups.len(), 2);
        assert_eq!(parsed.groups[0].scores.len(), 2);
        assert_eq!(parsed.groups[0].scores[0].as_ref(), vanilla);
        for score in &pending {
            assert!(parsed.hashes.contains(score.hash.as_bytes()));
            assert_eq!(
                fs::read(game.join("Data/r").join(&score.replay_name))?,
                score.replay
            );
            assert!(!score.source.exists());
        }
        assert_eq!(
            fs::read(backups.join(format!("scores-{:x}.db", md5::compute(&original))))?,
            original,
        );
        sync_scores_if_ready(&game, &pending, &backups, ready)?;
        assert_eq!(fs::read(&db_path)?, updated);
        export_outbox(&queue).await?;
        let remaining_jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM local_replay_queue")
            .fetch_one(&mut db)
            .await?;
        assert_eq!(remaining_jobs, 0);
        db.close().await?;
        Ok(())
    }
}
