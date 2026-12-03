use akatsuki_pp::any::PerformanceAttributes;
use akatsuki_pp::model::mode::GameMode;
use akatsuki_pp::osu_2019::{self, OsuPP};
use akatsuki_pp::{Beatmap, Difficulty, GameMods, Performance};

const RELAX: u32 = 1 << 7;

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

fn relax_result(result: osu_2019::stars::OsuPerformanceAttributes) -> PerformanceResult {
    let round = |value: f64| {
        let value = (value as f32 * 100.0).round() / 100.0;
        if value.is_finite() {
            f64::from(value.max(0.0))
        } else {
            0.0
        }
    };
    PerformanceResult {
        pp: round(result.pp),
        stars: round(result.difficulty.stars),
    }
}

pub fn calculate(map_path: &std::path::Path, params: &ScoreParams) -> Option<PerformanceResult> {
    let mode = game_mode(params.mode)?;
    let mods = GameMods::from(params.mods);
    let map = Beatmap::from_path(map_path)
        .ok()?
        .convert(mode, &mods)
        .ok()?;

    // Akatsuki's standard Relax endpoint uses its dedicated legacy algorithm.
    if mode == GameMode::Osu && params.mods & RELAX != 0 {
        return Some(relax_result(
            OsuPP::from_map(&map)
                .mods(mods)
                .combo(params.max_combo)
                .misses(params.nmiss)
                .n300(params.n300)
                .n100(params.n100)
                .n50(params.n50)
                .calculate(),
        ));
    }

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

#[derive(Clone, Copy)]
pub struct FullComboScore {
    pub pp: f64,
    pub combo: u32,
    pub n300: usize,
}

pub fn perfect_osu_score(path: &std::path::Path, mods: u32) -> Option<FullComboScore> {
    let game_mods = GameMods::from(mods);
    let map = Beatmap::from_path(path)
        .ok()?
        .convert(GameMode::Osu, &game_mods)
        .ok()?;
    let n300 = map.hit_objects.len();
    if n300 == 0 {
        return None;
    }

    let (pp, combo) = if mods & RELAX != 0 {
        let attrs = OsuPP::from_map(&map)
            .mods(game_mods)
            .accuracy(100.0)
            .calculate();
        let combo = u32::try_from(attrs.difficulty.max_combo).ok()?;
        (relax_result(attrs).pp, combo)
    } else {
        let PerformanceAttributes::Osu(attrs) = Performance::new(&map)
            .lazer(false)
            .mods(game_mods)
            .accuracy(100.0)
            .calculate()
        else {
            return None;
        };
        (attrs.pp, attrs.difficulty.max_combo)
    };
    (pp.is_finite() && pp >= 0.0).then_some(FullComboScore { pp, combo, n300 })
}

/// Calculates difficulty once for all full-combo accuracy estimates.
pub fn full_combo(
    map_path: &std::path::Path,
    mode: Option<i64>,
    mods: u32,
    accuracies: &[f64],
) -> Option<Vec<PerformanceResult>> {
    let map = Beatmap::from_path(map_path).ok()?;
    let relax = mods & RELAX != 0;
    let mods = GameMods::from(mods);
    let map = if let Some(mode) = mode {
        map.convert(game_mode(mode)?, &mods).ok()?
    } else {
        map
    };
    if map.mode == GameMode::Osu && relax {
        let difficulty = osu_2019::stars::stars(&map, mods.clone(), None);
        return Some(
            accuracies
                .iter()
                .map(|accuracy| {
                    // A full combo with only 50s already has 16.67% accuracy.
                    let accuracy = accuracy.clamp(100.0 / 6.0, 100.0) as f32;
                    relax_result(
                        OsuPP::from_attributes(difficulty.clone())
                            .mods(mods.clone())
                            .accuracy(accuracy)
                            .calculate(),
                    )
                })
                .collect(),
        );
    }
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
