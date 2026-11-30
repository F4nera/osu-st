//! `!pp` support: a small index over the local Songs folder and PP
//! calculation through `rosu-pp`.
//!
//! The gateway never uploads anything for `!pp`; it reads the `.osu` file the
//! game already has and calculates the value locally. A missing map or file is
//! reported in chat instead of blocking the Bancho poll.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Metadata needed to display and calculate one difficulty.
#[derive(Clone, Debug)]
pub struct MapEntry {
    pub path: PathBuf,
    pub beatmap_id: u32,
    /// MD5 of the `.osu` file, i.e. the checksum the game sends in
    /// `osu-osz2-getscores.php?c=`.
    pub md5: String,
    pub title: String,
    pub version: String,
    pub creator: String,
    pub mode: u8,
}

/// A lazy index of every `.osu` file below the Songs folder.
///
/// Maps are indexed both by beatmap id and by file MD5. The game only tells us
/// the MD5 of the selected map, so that lookup is the one `!pp` uses.
#[derive(Default)]
pub struct MapIndex {
    by_id: HashMap<u32, Arc<MapEntry>>,
    by_md5: HashMap<String, Arc<MapEntry>>,
}

impl MapIndex {
    pub fn build(root: &Path) -> Self {
        let mut by_id = HashMap::new();
        let mut by_md5 = HashMap::new();
        walk(root, &mut by_id, &mut by_md5);
        Self { by_id, by_md5 }
    }

    pub fn get(&self, beatmap_id: u32) -> Option<&MapEntry> {
        self.by_id.get(&beatmap_id).map(Arc::as_ref)
    }

    pub fn by_md5(&self, md5: &str) -> Option<&MapEntry> {
        self.by_md5.get(&md5.to_ascii_lowercase()).map(Arc::as_ref)
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

fn walk(
    dir: &Path,
    by_id: &mut HashMap<u32, Arc<MapEntry>>,
    by_md5: &mut HashMap<String, Arc<MapEntry>>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, by_id, by_md5);
        } else if path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("osu"))
        {
            if let Some(map) = parse_map(&path) {
                let map = Arc::new(map);
                by_id.entry(map.beatmap_id).or_insert_with(|| map.clone());
                by_md5.entry(map.md5.clone()).or_insert(map);
            }
        }
    }
}

/// Guards against a pathologically large `.osu` file.
const MAX_MAP_BYTES: u64 = 8 * 1024 * 1024;

/// Reads an `.osu` file, hashes it and parses its metadata.
///
/// `BeatmapID` is in `[Metadata]` near the end, so the whole file is read
/// anyway for the checksum. Files without an id (old edits) are ignored.
fn parse_map(path: &Path) -> Option<MapEntry> {
    let file = fs::File::open(path).ok()?;
    let mut buffer = Vec::new();
    file.take(MAX_MAP_BYTES).read_to_end(&mut buffer).ok()?;
    if buffer.is_empty() {
        return None;
    }
    let md5 = format!("{:x}", md5::compute(&buffer));
    let text = String::from_utf8_lossy(&buffer);

    let mut beatmap_id = None;
    let mut title = String::new();
    let mut version = String::new();
    let mut creator = String::new();
    let mut mode = 0u8;

    for line in text.lines() {
        if let Some(value) = line.strip_prefix("BeatmapID:") {
            beatmap_id = value.trim().parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("Title:") {
            title = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("Version:") {
            version = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("Creator:") {
            creator = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("Mode:") {
            mode = value.trim().parse::<u8>().unwrap_or(0);
        }
    }

    let beatmap_id = beatmap_id?;
    if title.is_empty() {
        title = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("unknown map")
            .to_string();
    }
    if version.is_empty() {
        version = "?".to_string();
    }
    Some(MapEntry {
        path: path.to_path_buf(),
        beatmap_id,
        md5,
        title,
        version,
        creator,
        mode,
    })
}

/// Parsed `!pp` arguments.
#[derive(Clone, Debug, Default)]
pub struct PpArgs {
    pub accuracy: Option<f64>,
    pub combo: Option<u32>,
    pub misses: Option<u32>,
    pub mods: u32,
}

/// Parses the part after `!pp`.
///
/// Supported forms:
/// - `98.5%`, `98%`
/// - `+HDHR`, `HDDT`
/// - `500x` (combo)
/// - `2xmiss`, `2miss`, `2xm`
/// - `1x100`, `2x50` are accepted but only the accuracy/misses affect the
///   current calculation.
pub fn parse_args(raw: &str) -> Result<PpArgs, String> {
    let mut args = PpArgs::default();
    for token in raw.split_whitespace() {
        if token.eq_ignore_ascii_case("fc") {
            continue;
        }
        if let Some(value) = token.strip_suffix('%') {
            let accuracy = value
                .parse::<f64>()
                .map_err(|_| format!("неверная точность: {token}"))?;
            if !(0.0..=100.0).contains(&accuracy) {
                return Err("точность должна быть от 0 до 100%".to_string());
            }
            args.accuracy = Some(accuracy);
            continue;
        }
        if let Some(value) = token.strip_suffix("x100") {
            let _ = value.parse::<u32>();
            continue;
        }
        if let Some(value) = token.strip_suffix("x50") {
            let _ = value.parse::<u32>();
            continue;
        }
        if let Some(value) = token
            .strip_suffix("xmiss")
            .or_else(|| token.strip_suffix("xm"))
            .or_else(|| token.strip_suffix("miss"))
        {
            args.misses = Some(
                value
                    .parse::<u32>()
                    .map_err(|_| format!("неверное число промахов: {token}"))?,
            );
            continue;
        }
        if let Some(value) = token.strip_suffix('x') {
            args.combo = Some(
                value
                    .parse::<u32>()
                    .map_err(|_| format!("неверное комбо: {token}"))?,
            );
            continue;
        }
        if let Some(mods) = parse_mods(token) {
            args.mods = mods;
            continue;
        }
        return Err(format!(
            "не понимаю «{token}». Пример: !pp 98.5% +HDDT 500x 1xmiss"
        ));
    }
    Ok(args)
}

/// Converts an osu! mod acronym string (`HDHR`, `+HDDT`) to the bitmask used
/// by the game and `rosu-pp`.
pub fn parse_mods(token: &str) -> Option<u32> {
    let token = token.trim_start_matches('+').to_ascii_uppercase();
    if token.is_empty() {
        return None;
    }
    let mut rest = token.as_str();
    let mut bits = 0u32;
    while !rest.is_empty() {
        let found = MODS
            .iter()
            .find(|(code, _)| rest.starts_with(*code))
            .copied();
        let (code, value) = found?;
        bits |= value;
        rest = &rest[code.len()..];
    }
    Some(bits)
}

/// Human-readable mods for the reply, without duplicating `NC`/`PF` with
/// their implied base mods.
pub fn mods_label(mods: u32) -> String {
    let mut bits = mods;
    let mut out = String::new();
    if bits & 512 != 0 {
        out.push_str("NC");
        bits &= !(512 | 64);
    }
    if bits & 16384 != 0 {
        out.push_str("PF");
        bits &= !(16384 | 32);
    }
    for (code, value) in MODS {
        if *code == "NC" || *code == "PF" {
            continue;
        }
        if bits & value != 0 {
            out.push_str(code);
            bits &= !value;
        }
    }
    out
}

const MODS: &[(&str, u32)] = &[
    ("NF", 1),
    ("EZ", 2),
    ("HD", 8),
    ("HR", 16),
    ("SD", 32),
    ("DT", 64),
    ("RX", 128),
    ("HT", 256),
    ("NC", 512),
    ("FL", 1024),
    ("AT", 2048),
    ("SO", 4096),
    ("AP", 8192),
    ("PF", 16384),
    ("FI", 1_048_576),
    ("RN", 2_097_152),
    ("CN", 4_194_304),
    ("TP", 8_388_608),
    ("CO", 33_554_432),
    ("MR", 1_073_741_824),
];

/// Calculates PP for the selected difficulty.
pub fn calculate(entry: &MapEntry, args: &PpArgs) -> Result<String, String> {
    let map = rosu_pp::Beatmap::from_path(&entry.path)
        .map_err(|err| format!("не удалось прочитать .osu: {err:?}"))?;
    let difficulty = rosu_pp::Difficulty::new().mods(args.mods).calculate(&map);
    let stars = difficulty.stars();
    let mods = mods_label(args.mods);
    let header = if mods.is_empty() {
        format!("{} [{}]", entry.title, entry.version)
    } else {
        format!("{} [{}] +{mods}", entry.title, entry.version)
    };

    if let Some(accuracy) = args.accuracy {
        let mut performance = rosu_pp::Performance::new(difficulty)
            .mods(args.mods)
            .accuracy(accuracy);
        if let Some(combo) = args.combo {
            performance = performance.combo(combo);
        }
        if let Some(misses) = args.misses {
            performance = performance.misses(misses);
        }
        let pp = performance.calculate().pp();
        return Ok(format!(
            "{header}: {accuracy:.2}% = {pp:.0}pp ({stars:.2}★)"
        ));
    }

    let mut values = Vec::new();
    for accuracy in [100.0, 99.0, 98.0, 95.0] {
        let pp = rosu_pp::Performance::new(difficulty.clone())
            .mods(args.mods)
            .accuracy(accuracy)
            .calculate()
            .pp();
        values.push(format!("{accuracy:.0}% {pp:.0}pp"));
    }
    Ok(format!("{header} FC: {} ({stars:.2}★)", values.join(" | ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mods() {
        assert_eq!(parse_mods("+HDHR"), Some(24));
        assert_eq!(parse_mods("HDDT"), Some(8 | 64));
        assert_eq!(parse_mods("NC"), Some(512));
        assert_eq!(parse_mods("nope"), None);
        assert_eq!(mods_label(512 | 64), "NC");
        assert_eq!(mods_label(8 | 16), "HDHR");
    }

    #[test]
    fn parses_pp_arguments() {
        let args = parse_args("98.5% +HDDT 500x 2xmiss").unwrap();
        assert_eq!(args.accuracy, Some(98.5));
        assert_eq!(args.mods, 8 | 64);
        assert_eq!(args.combo, Some(500));
        assert_eq!(args.misses, Some(2));

        assert!(parse_args("oops").is_err());
        assert!(parse_args("101%").is_err());
    }

    #[test]
    fn reads_map_headers() {
        let dir = std::env::temp_dir().join(format!("osu-st-map-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.osu");
        let content = "osu file format v14\n\n[General]\nMode: 0\n\n[Metadata]\nTitle:Test Song\nVersion:Insane\nCreator:Mapper\nBeatmapID:12345\n";
        fs::write(&path, content).unwrap();

        let entry = parse_map(&path).unwrap();
        assert_eq!(entry.beatmap_id, 12345);
        assert_eq!(entry.title, "Test Song");
        assert_eq!(entry.version, "Insane");
        assert_eq!(entry.creator, "Mapper");
        assert_eq!(entry.md5, format!("{:x}", md5::compute(content)));

        let index = MapIndex::build(&dir);
        assert_eq!(index.get(12345).unwrap().title, "Test Song");
        assert_eq!(index.by_md5(&entry.md5).unwrap().beatmap_id, 12345);
        let _ = fs::remove_dir_all(&dir);
    }
}
