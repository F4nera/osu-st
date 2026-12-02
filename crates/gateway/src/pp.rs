use akatsuki_pp::model::mode::GameMode;
use akatsuki_pp::{Beatmap, Difficulty, GameMods, Performance};

#[derive(Debug, Clone, Copy)]
pub struct ScoreParams {
    pub mode: i64,
    pub mods: u32,
    pub max_combo: u32,
    pub n300: u32,
    pub n100: u32,
    pub n50: u32,
    pub ngeki: u32,
    pub nkatu: u32,
    pub nmiss: u32,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct PerformanceResult {
    pub pp: f64,
    pub stars: f64,
}

fn game_mode(mode: i64) -> Option<GameMode> {
    match mode {
        0 | 4 | 8 => Some(GameMode::Osu),
        1 => Some(GameMode::Taiko),
        2 => Some(GameMode::Catch),
        3 => Some(GameMode::Mania),
        _ => None,
    }
}

pub fn calculate(map_path: &std::path::Path, params: &ScoreParams) -> Option<PerformanceResult> {
    let mode = game_mode(params.mode)?;
    let mods = GameMods::from(params.mods);
    let map = Beatmap::from_path(map_path)
        .ok()?
        .convert(mode, &mods)
        .ok()?;

    // Legacy score submissions carry stable hit counts, without lazer slider judgements.
    let attrs = Performance::new(&map)
        .lazer(false)
        .mods(mods)
        .combo(params.max_combo)
        .n300(params.n300)
        .n100(params.n100)
        .n50(params.n50)
        .n_geki(params.ngeki)
        .n_katu(params.nkatu)
        .misses(params.nmiss)
        .calculate();
    let pp = attrs.pp();
    let pp = if pp.is_finite() { pp.max(0.0) } else { 0.0 };

    Some(PerformanceResult {
        pp,
        stars: attrs.stars(),
    })
}

pub fn stars(map_path: &std::path::Path, mods: u32) -> Option<f64> {
    let map = Beatmap::from_path(map_path).ok()?;
    Some(
        Difficulty::new()
            .lazer(false)
            .mods(GameMods::from(mods))
            .calculate(&map)
            .stars(),
    )
}

/// Calculates difficulty once for all full-combo accuracy estimates.
pub fn full_combo(
    map_path: &std::path::Path,
    mode: Option<i64>,
    mods: u32,
    accuracies: &[f64],
) -> Option<Vec<PerformanceResult>> {
    let map = Beatmap::from_path(map_path).ok()?;
    let mods = GameMods::from(mods);
    let map = if let Some(mode) = mode {
        map.convert(game_mode(mode)?, &mods).ok()?
    } else {
        map
    };
    let difficulty = Difficulty::new()
        .lazer(false)
        .mods(mods.clone())
        .calculate(&map);
    Some(
        accuracies
            .iter()
            .map(|accuracy| {
                let attrs = Performance::new(difficulty.clone())
                    .lazer(false)
                    .mods(mods.clone())
                    .accuracy(accuracy.clamp(1.0, 100.0))
                    .calculate();
                let pp = attrs.pp();
                PerformanceResult {
                    pp: if pp.is_finite() { pp.max(0.0) } else { 0.0 },
                    stars: attrs.stars(),
                }
            })
            .collect(),
    )
}

pub struct InstalledMap {
    pub path: std::path::PathBuf,
    pub beatmap_id: Option<i64>,
}

/// Find an installed difficulty in osu!'s Songs folder by the checksum the
/// selected legacy leaderboard request carries. No map data is downloaded.
pub fn find_installed_map(
    songs_dir: &std::path::Path,
    set_id: i64,
    checksum: &str,
) -> Result<InstalledMap, String> {
    let checksum = checksum.trim().to_ascii_lowercase();
    if checksum.len() != 32 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Открой лидерборд выбранной сложности и повтори !pp.".into());
    }
    if !songs_dir.is_dir() {
        return Err("Не найдена папка Songs. Проверь её путь в настройках приложения.".into());
    }

    if let Some(map) = crate::song_index::lookup(songs_dir, &checksum)
        .and_then(|path| read_matching_map(&path, &checksum))
    {
        return Ok(map);
    }
    let folders = std::fs::read_dir(songs_dir)
        .map_err(|error| format!("Не удалось прочитать папку Songs: {error}"))?;
    let id = set_id.to_string();
    let prefix = format!("{id} ");
    let mut other_dirs = Vec::new();
    for folder in folders.flatten().filter(|entry| entry.path().is_dir()) {
        let name = folder.file_name();
        let name = name.to_string_lossy();
        if set_id > 0 && (name == id || name.starts_with(&prefix)) {
            if let Some(map) = find_by_checksum(&folder.path(), &checksum) {
                crate::song_index::remember(songs_dir, &map.path, &checksum);
                return Ok(map);
            }
        } else {
            other_dirs.push(folder.path());
        }
    }
    for folder in std::iter::once(songs_dir.to_path_buf()).chain(other_dirs) {
        if let Some(map) = find_by_checksum(&folder, &checksum) {
            crate::song_index::remember(songs_dir, &map.path, &checksum);
            return Ok(map);
        }
    }

    Err("Эта сложность не найдена в локальной папке Songs. Установи карту и повтори !pp.".into())
}

fn find_by_checksum(folder: &std::path::Path, checksum: &str) -> Option<InstalledMap> {
    for file in std::fs::read_dir(folder).ok()?.flatten() {
        let map_path = file.path();
        if !map_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("osu"))
        {
            continue;
        }
        if let Some(map) = read_matching_map(&map_path, checksum) {
            return Some(map);
        }
    }
    None
}

fn read_matching_map(path: &std::path::Path, checksum: &str) -> Option<InstalledMap> {
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.len() == 0 || metadata.len() > 32 * 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if format!("{:x}", md5::compute(&bytes)) != checksum {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let beatmap_id = crate::beatmaps::field(&text, "BeatmapID")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|id| *id > 0);
    Some(InstalledMap {
        path: path.to_owned(),
        beatmap_id,
    })
}
