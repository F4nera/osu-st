mod beatmap;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use tokio::sync::Semaphore;
use zip::write::SimpleFileOptions;

use super::chat;
use crate::api::bancho_scores::{selected_map, SelectedMap};
use beatmap::{Options, TrainingMap};

const HELP: &str =
    "Пример: !train rate=1.2 ar=9.5 od=8 cs=4 hp=5. Можно указать bpm=220, pitch или nospinners.";
static JOB: Semaphore = Semaphore::const_new(1);
static REPLIES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

pub(super) fn take_reply(profile: &str) -> Vec<u8> {
    REPLIES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .remove(profile)
        .map_or_else(Vec::new, |reply| chat::chat_packet(&reply))
}

pub(super) fn start(profile: &str, argument: &str) -> Vec<u8> {
    let options = match Options::parse(argument) {
        Ok(options) => options,
        Err(error) => return chat::chat_packet(&format!("{error} {HELP}")),
    };
    let Some(map) = selected_map(profile) else {
        return chat::chat_packet(
            "Сначала выбери установленную карту и открой её сетевой лидерборд.",
        );
    };
    let Ok(permit) = JOB.try_acquire() else {
        return chat::chat_packet("Предыдущая тренировочная карта ещё готовится.");
    };
    let profile = profile.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let config = crate::config::Config::from_env();
        let directory = st_core::paths::app_dir().join("trainer");
        let reply = match export(&config.songs_dir, &directory, &map, &options) {
            Ok((archive, version)) => match open_archive(&archive) {
                Ok(()) => format!(
                    "Готово: {version}. Запрошен импорт в osu! Если карта не появилась, открой {}",
                    archive.display()
                ),
                Err(error) => {
                    tracing::warn!(%error, "could not start training archive import");
                    format!(
                        "Готово: {version}. Открой архив для импорта: {}",
                        archive.display()
                    )
                }
            },
            Err(error) => format!("Не удалось создать тренировочную карту: {error:#}"),
        };
        REPLIES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap()
            .insert(profile, reply);
    });
    chat::chat_packet("Готовлю тренировочную карту…")
}

fn open_archive(archive: &Path) -> Result<()> {
    let game_dir = std::env::var_os("OSU_ST_TRAINER_GAME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("путь к osu! не задан")?;
    if !st_core::process::game_client_running()?
        || game_dir.join(".require_update").is_file()
        || game_dir.join("help.txt").is_file()
    {
        bail!("osu! закрыта или ожидает обновления");
    }
    // Stable forwards the whole remaining command line as a single file path.
    Command::new(game_dir.join("osu!.exe"))
        .current_dir(&game_dir)
        .arg(archive)
        .spawn()?;
    Ok(())
}

fn export(
    songs: &Path,
    output: &Path,
    selection: &SelectedMap,
    options: &Options,
) -> Result<(PathBuf, String)> {
    let source = crate::pp::find_installed_map(songs, selection.set_id, &selection.checksum)
        .map_err(anyhow::Error::msg)?;
    let folder = source
        .path
        .parent()
        .context("у карты нет папки")?
        .canonicalize()?;
    let text = fs::read_to_string(&source.path).context("не удалось прочитать .osu")?;
    let map = TrainingMap::build(&text, options)?;
    let source_entry = map.source_audio.replace('\\', "/");
    if !safe_entry(&source_entry) {
        bail!("некорректный путь к аудиофайлу карты");
    }
    let original_audio = folder
        .join(&source_entry)
        .canonicalize()
        .context("аудиофайл карты не найден")?;
    if !original_audio.starts_with(&folder) || !original_audio.is_file() {
        bail!("аудиофайл должен находиться в папке карты");
    }

    fs::create_dir_all(output)?;
    let name = format!(
        "osusttrainer-{}-{:016x}",
        &selection.checksum[..8],
        rand::random::<u64>()
    );
    let archive = output.join(format!("{name}.osz"));
    let stage = TemporaryFile(output.join(format!("{name}.part")));
    let converted = TemporaryFile(output.join(format!("{name}.mp3")));
    let renamed_audio = map.converted_audio.is_some();
    if renamed_audio {
        transcode(&original_audio, &converted.0, map.rate, options.pitch)?;
    }

    let mut zip = zip::ZipWriter::new(File::create_new(&stage.0)?);
    let compressed =
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    // Stable can reuse an existing database entry when imported names collide.
    zip.start_file(map.filename(), compressed)?;
    zip.write_all(map.text.as_bytes())?;
    let (audio_entry, audio_path) = if let Some(audio) = map.converted_audio.as_deref() {
        (audio, &converted.0)
    } else {
        (source_entry.as_str(), &original_audio)
    };
    zip.start_file(audio_entry, stored)?;
    let mut total_bytes = copy_asset(audio_path, &mut zip, 0)?;
    let mut pending = vec![folder.clone()];
    while let Some(dir) = pending.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let path = item.path();
            let relative = path.strip_prefix(&folder)?;
            let kind = item.file_type()?;
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let entry = relative.to_string_lossy().replace('\\', "/");
            if !safe_entry(&entry)
                || entry.eq_ignore_ascii_case(&source_entry)
                || entry.eq_ignore_ascii_case(audio_entry)
            {
                continue;
            }
            let extension = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !matches!(
                extension.as_str(),
                "mp3"
                    | "ogg"
                    | "wav"
                    | "flac"
                    | "m4a"
                    | "jpg"
                    | "jpeg"
                    | "png"
                    | "bmp"
                    | "gif"
                    | "webp"
                    | "tga"
                    | "webm"
                    | "mp4"
                    | "avi"
                    | "mkv"
                    | "wmv"
                    | "mpg"
                    | "mpeg"
                    | "osb"
            ) {
                continue;
            }
            if renamed_audio
                && matches!(
                    extension.as_str(),
                    "webm" | "mp4" | "avi" | "mkv" | "wmv" | "mpg" | "mpeg" | "osb"
                )
            {
                continue;
            }
            zip.start_file(entry, stored)?;
            total_bytes = copy_asset(&path, &mut zip, total_bytes)?;
        }
    }
    zip.finish()?.sync_all()?;
    fs::rename(&stage.0, &archive)?;
    Ok((archive, map.version))
}

fn safe_entry(entry: &str) -> bool {
    !entry.contains(':')
        && entry
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn copy_asset(path: &Path, destination: &mut impl Write, used: u64) -> Result<u64> {
    const LIMIT: u64 = 512 * 1024 * 1024;
    let remaining = LIMIT.saturating_sub(used);
    let file = File::open(path)?;
    if file.metadata()?.len() > remaining {
        bail!("ресурсы карты превышают 512 МиБ");
    }
    let copied = io::copy(&mut io::Read::take(file, remaining + 1), destination)?;
    if copied > remaining {
        bail!("ресурсы карты превышают 512 МиБ");
    }
    Ok(used + copied)
}

fn transcode(input: &Path, output: &Path, rate: f64, change_pitch: bool) -> Result<()> {
    let filter = if change_pitch {
        format!(
            "aresample=44100,asetrate={},aresample=44100",
            (44100.0 * rate).round() as u32
        )
    } else {
        format!("atempo={rate:.8}")
    };
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(input)
        .args([
            "-vn",
            "-map",
            "0:a:0",
            "-af",
            &filter,
            "-codec:a",
            "libmp3lame",
            "-q:a",
            "2",
        ])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    st_core::process::hide_console(&mut command);
    let result = command
        .output()
        .context("для изменения скорости нужен ffmpeg в PATH")?;
    if !result.status.success() {
        tracing::warn!(error = %String::from_utf8_lossy(&result.stderr), "training audio conversion failed");
        bail!("FFmpeg не смог обработать аудио карты");
    }
    Ok(())
}

struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
