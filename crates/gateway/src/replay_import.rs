use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bancho_protocol::structures::Action;

use crate::state::{AppState, Session};

const UNIX_TICKS: i64 = 621_355_968_000_000_000;
const FILETIME_OFFSET: i64 = 504_911_232_000_000_000;
const RELAX: i64 = 1 << 7;
const AUTOPILOT: i64 = 1 << 13;
const TARGET_PRACTICE: i64 = 1 << 23;
const IMPORT_INTERVAL: Duration = Duration::from_secs(8);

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
    bytes.push(0x0b);
    let mut length = value.len();
    while length >= 128 {
        bytes.push((length as u8 & 127) | 128);
        length >>= 7;
    }
    bytes.push(length as u8);
    bytes.extend_from_slice(value.as_bytes());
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

pub fn enqueue(data_dir: &Path, user_id: i64, replay: &Replay<'_>) -> std::io::Result<()> {
    if replay.mods & (RELAX | AUTOPILOT) == 0
        || !crate::local_server::valid_checksum(replay.beatmap)
    {
        return Ok(());
    }

    let mut digest = md5::Context::new();
    digest.consume(replay.beatmap);
    digest.consume(replay.score.to_le_bytes());
    digest.consume(replay.mods.to_le_bytes());
    digest.consume(replay.frames);
    let hash = format!("{:x}", digest.finalize());
    let dir = queue_dir(data_dir, user_id);
    if dir.join(format!("{hash}.done")).is_file() {
        return Ok(());
    }
    let Some(bytes) = replay.encode(&hash) else {
        tracing::debug!("local replay import skipped a score with unsupported replay data");
        return Ok(());
    };

    let file_time = replay.ticks - FILETIME_OFFSET;
    let path = dir.join(format!("{}-{file_time}-{hash}.osr", replay.beatmap));
    fs::create_dir_all(&dir)?;
    let temp = path.with_extension("pending");
    fs::write(&temp, bytes)?;
    fs::rename(&temp, &path)
}

#[derive(Default)]
pub struct Importer {
    state: std::sync::Arc<Mutex<ImportState>>,
}

#[derive(Default)]
struct ImportState {
    last_check: Option<Instant>,
    attempted: HashSet<PathBuf>,
    running: bool,
}

pub async fn poll(state: &AppState, session: &Session) {
    let Some(game) = state.config.replay_game_dir.as_ref() else {
        return;
    };
    if !state.config.managed_local
        || session.status.lock().await.action != Action::Idle
        || chrono::Utc::now()
            .timestamp()
            .saturating_sub(session.login_time)
            < 10
    {
        return;
    }
    let import = state.replay_import.state.clone();
    {
        let mut guard = import.lock().unwrap();
        if guard.running
            || guard
                .last_check
                .is_some_and(|last| last.elapsed() < IMPORT_INTERVAL)
        {
            return;
        }
        guard.last_check = Some(Instant::now());
        guard.running = true;
    }
    let game = game.clone();
    let queue = queue_dir(&state.config.data_dir, session.user_id.into());
    tokio::task::spawn_blocking(move || {
        let result = import_one(&game, &queue, &import);
        import.lock().unwrap().running = false;
        if let Err(error) = result {
            tracing::warn!(%error, "could not import a local osu! replay");
        }
    });
}

fn pending_replay(
    game: &Path,
    queue: &Path,
    attempted: &HashSet<PathBuf>,
) -> std::io::Result<Option<PathBuf>> {
    let mut files = match fs::read_dir(queue) {
        Ok(files) => files
            .filter_map(Result::ok)
            .map(|file| file.path())
            .collect::<Vec<_>>(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    files.sort_unstable();
    for path in files {
        if path.extension().and_then(|ext| ext.to_str()) != Some("osr") {
            continue;
        }
        let Some((map_and_time, hash)) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.rsplit_once('-'))
        else {
            continue;
        };
        let receipt = queue.join(format!("{hash}.done"));
        if receipt.is_file()
            || game
                .join("Data/r")
                .join(format!("{map_and_time}.osr"))
                .is_file()
        {
            if !receipt.is_file() {
                fs::write(&receipt, [])?;
            }
            fs::remove_file(&path)?;
        } else if !attempted.contains(&path) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

#[cfg(windows)]
fn import_one(game: &Path, queue: &Path, import: &Mutex<ImportState>) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

    let Some(path) = pending_replay(game, queue, &import.lock().unwrap().attempted)? else {
        return Ok(());
    };
    let exe = game.join("osu!.exe");
    let Some(pid) = crate::autostop::process_id("osu!.exe") else {
        return Ok(());
    };
    if !st_core::process::is_executable(pid, &exe)
        || crate::autostop::process_id("osu!updater.exe").is_some()
        || game.join(".require_update").exists()
        || game.join("help.txt").exists()
    {
        return Ok(());
    }

    // With an active stable client, this invokes its normal single-instance file import.
    // Keep ownership of the helper so a concurrent exit cannot start a second game.
    let mut command = Command::new(exe);
    command
        .current_dir(game)
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    st_core::process::hide_console(&mut command);
    let mut child = command.spawn()?;
    import.lock().unwrap().attempted.insert(path);
    let expires = Instant::now() + Duration::from_secs(8);
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if !st_core::process::is_alive(pid) || Instant::now() >= expires {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[cfg(not(windows))]
fn import_one(_game: &Path, _queue: &Path, _import: &Mutex<ImportState>) -> std::io::Result<()> {
    Ok(())
}
