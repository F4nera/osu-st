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

pub fn calculate(map_path: &std::path::Path, params: &ScoreParams) -> Option<PerformanceResult> {
    let mode = match params.mode {
        0 | 4 | 8 => GameMode::Osu,
        1 => GameMode::Taiko,
        2 => GameMode::Catch,
        3 => GameMode::Mania,
        _ => return None,
    };
    let mods = GameMods::from(params.mods);
    let map = Beatmap::from_path(map_path).ok()?.convert(mode, &mods).ok()?;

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

/// Estimates performance for a full combo at a requested accuracy. This is
/// used by the local `!pp` command and never changes submitted scores.
pub fn full_combo(
    map_path: &std::path::Path,
    mods: u32,
    accuracy: f64,
) -> Option<PerformanceResult> {
    let map = Beatmap::from_path(map_path).ok()?;
    let attrs = Performance::new(&map)
        .lazer(false)
        .mods(GameMods::from(mods))
        .accuracy(accuracy.clamp(1.0, 100.0))
        .calculate();
    let pp = attrs.pp();
    Some(PerformanceResult {
        pp: if pp.is_finite() { pp.max(0.0) } else { 0.0 },
        stars: attrs.stars(),
    })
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

    let folders = std::fs::read_dir(songs_dir)
        .map_err(|error| format!("Не удалось прочитать папку Songs: {error}"))?;
    let id = set_id.to_string();
    let prefix = format!("{id} ");
    let mut other_dirs = Vec::new();
    for folder in folders.flatten().filter(|entry| entry.path().is_dir()) {
        let name = folder.file_name();
        let name = name.to_string_lossy();
        if set_id > 0 && (name == id || name.starts_with(&prefix)) {
            if let Some(path) = find_by_checksum(&folder.path(), &checksum) {
                return Ok(path);
            }
        } else {
            other_dirs.push(folder.path());
        }
    }
    for folder in std::iter::once(songs_dir.to_path_buf()).chain(other_dirs) {
        if let Some(path) = find_by_checksum(&folder, &checksum) {
            return Ok(path);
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
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        if metadata.len() == 0 || metadata.len() > 32 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&map_path) else {
            continue;
        };
        if format!("{:x}", md5::compute(&bytes)) == checksum {
            let text = String::from_utf8_lossy(&bytes);
            let beatmap_id = crate::beatmaps::field(&text, "BeatmapID")
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|id| *id > 0);
            return Some(InstalledMap {
                path: map_path,
                beatmap_id,
            });
        }
    }
    None
}
