use std::fmt::Write as _;

use anyhow::{anyhow, bail, Context, Result};

const DIFFICULTY: [(&str, &str); 4] = [
    ("ar", "ApproachRate"),
    ("od", "OverallDifficulty"),
    ("cs", "CircleSize"),
    ("hp", "HPDrainRate"),
];

#[derive(Default)]
pub struct Options {
    speed: Option<Speed>,
    difficulty: [Option<f64>; DIFFICULTY.len()],
    pub pitch: bool,
    no_spinners: bool,
}

enum Speed {
    Rate(f64),
    Bpm(f64),
}

impl Options {
    pub fn parse(argument: &str) -> Result<Self> {
        let mut options = Self::default();
        for token in argument.split_whitespace() {
            let token = token.to_ascii_lowercase();
            if token == "pitch" {
                options.pitch = true;
            } else if token == "nospinners" {
                options.no_spinners = true;
            } else if let Some((key, value)) = token.split_once('=') {
                match key {
                    "rate" => options.set_speed(Speed::Rate(number(value, 0.5, 2.0)?))?,
                    "bpm" => options.set_speed(Speed::Bpm(number(value, 1.0, 1000.0)?))?,
                    _ => {
                        let index = DIFFICULTY
                            .iter()
                            .position(|(name, _)| *name == key)
                            .ok_or_else(|| anyhow!("Неизвестный параметр {key}."))?;
                        options.difficulty[index] = Some(number(value, 0.0, 10.0)?);
                    }
                }
            } else {
                bail!("Неизвестный параметр {token}.");
            }
        }
        if options.speed.is_none()
            && !options.no_spinners
            && options.difficulty.iter().all(Option::is_none)
        {
            bail!("Укажи параметры тренировки.");
        }
        Ok(options)
    }

    fn set_speed(&mut self, speed: Speed) -> Result<()> {
        if self.speed.is_some() {
            bail!("Укажи одну скорость: множитель или BPM.");
        }
        self.speed = Some(speed);
        Ok(())
    }
}

fn number(value: &str, low: f64, high: f64) -> Result<f64> {
    let number: f64 = value.replace(',', ".").parse().context("ожидалось число")?;
    if !(low..=high).contains(&number) {
        bail!("Значение должно быть от {low} до {high}.");
    }
    Ok(number)
}

pub struct TrainingMap {
    pub text: String,
    pub source_audio: String,
    pub converted_audio: Option<String>,
    pub rate: f64,
    pub version: String,
}

struct Document<'a> {
    header: Vec<&'a str>,
    sections: Vec<(&'a str, Vec<String>)>,
}

impl<'a> Document<'a> {
    fn parse(text: &'a str) -> Self {
        let mut doc = Self {
            header: Vec::new(),
            sections: Vec::new(),
        };
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim_end();
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                doc.sections.push((name, Vec::new()));
            } else if let Some((_, section)) = doc.sections.last_mut() {
                section.push(line.to_owned());
            } else {
                doc.header.push(line);
            }
        }
        doc
    }

    fn section(&mut self, name: &str) -> Result<&mut Vec<String>> {
        self.sections
            .iter_mut()
            .find(|(section, _)| *section == name)
            .map(|(_, lines)| lines)
            .with_context(|| format!("в .osu отсутствует [{name}]"))
    }

    fn serialize(self) -> String {
        let mut output = self.header.join("\n");
        output.push('\n');
        for (name, lines) in self.sections {
            let _ = writeln!(output, "[{name}]");
            for line in lines {
                let _ = writeln!(output, "{line}");
            }
        }
        output
    }
}

impl TrainingMap {
    pub fn filename(&self) -> String {
        format!("osusttrainer-{:x}.osu", md5::compute(&self.text))
    }

    pub fn build(text: &str, options: &Options) -> Result<Self> {
        let mut doc = Document::parse(text);
        let file_version: u32 = doc
            .header
            .first()
            .and_then(|line| line.strip_prefix("osu file format v"))
            .and_then(|number| number.parse().ok())
            .context("неизвестный формат .osu")?;
        let rate = match options.speed {
            Some(Speed::Rate(rate)) => rate,
            Some(Speed::Bpm(bpm)) => {
                let base = doc
                    .section("TimingPoints")?
                    .iter()
                    .filter(|line| data_line(line))
                    .find_map(|line| {
                        let fields: Vec<_> = line.split(',').map(str::trim).collect();
                        let beat_length: f64 = fields.get(1)?.parse().ok()?;
                        (beat_length.is_finite()
                            && beat_length > 0.0
                            && fields.get(6) != Some(&"0"))
                        .then_some(beat_length)
                    })
                    .context("у карты нет основного BPM")?;
                bpm * base / 60_000.0
            }
            None => 1.0,
        };
        if !(0.5..=2.0).contains(&rate) {
            bail!("По этому BPM множитель выходит за пределы 0.5–2x.");
        }
        if rate != 1.0 && file_version < 5 {
            bail!("Изменение скорости доступно для .osu версии 5 и новее.");
        }

        let converted_audio = (rate != 1.0).then(|| {
            let key = format!(
                "{:x}:{:016x}:{}",
                md5::compute(text),
                rate.to_bits(),
                options.pitch
            );
            format!("osusttrainer-audio-{:x}.mp3", md5::compute(key))
        });
        let general = doc.section("General")?;
        let source_audio = field(general, "AudioFilename")
            .filter(|value| !value.is_empty())
            .context("у карты не указан AudioFilename")?
            .to_owned();
        if let Some(audio) = &converted_audio {
            set(general, "AudioFilename", audio);
            for key in ["AudioLeadIn", "PreviewTime"] {
                if let Some(value) = field(general, key).and_then(|value| value.parse::<i64>().ok())
                {
                    if value >= 0 {
                        set(general, key, &format!("{:.0}", value as f64 / rate));
                    }
                }
            }
        }

        let metadata = doc.section("Metadata")?;
        let mut version = format!("{} · ST", field(metadata, "Version").unwrap_or("Training"));
        if rate != 1.0 {
            let _ = write!(version, " {:.3}x", rate);
        }
        for ((key, _), value) in DIFFICULTY.iter().zip(options.difficulty) {
            if let Some(value) = value {
                let _ = write!(version, " {}{value}", key.to_ascii_uppercase());
            }
        }
        if options.no_spinners {
            version.push_str(" NoSpinners");
        }
        if rate != 1.0 && options.pitch {
            version.push_str(" Pitch");
        }
        set(metadata, "Version", &version);
        let tags = format!(
            "{} osusttrainer",
            field(metadata, "Tags").unwrap_or_default()
        );
        set(metadata, "Tags", tags.trim());
        set(metadata, "BeatmapID", "0");
        set(metadata, "BeatmapSetID", "-1");

        let difficulty = doc.section("Difficulty")?;
        for ((_, name), value) in DIFFICULTY.iter().zip(options.difficulty) {
            if let Some(value) = value {
                set(difficulty, name, &value.to_string());
            }
        }
        if rate != 1.0 {
            scale_timing(doc.section("TimingPoints")?, rate)?;
            if let Ok(events) = doc.section("Events") {
                scale_events(events, rate)?;
            }
        }
        scale_objects(doc.section("HitObjects")?, rate, options.no_spinners)?;
        Ok(Self {
            text: doc.serialize(),
            source_audio,
            converted_audio,
            rate,
            version,
        })
    }
}

fn field<'a>(lines: &'a [String], key: &str) -> Option<&'a str> {
    lines.iter().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key).then(|| value.trim())
    })
}

fn set(lines: &mut Vec<String>, key: &str, value: &str) {
    let replacement = format!("{key}:{value}");
    if let Some(line) = lines.iter_mut().find(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.trim() == key)
    }) {
        *line = replacement;
    } else {
        lines.push(replacement);
    }
}

fn data_line(line: &str) -> bool {
    !line.trim().is_empty() && !line.trim_start().starts_with("//")
}

fn scale_time(value: &str, rate: f64, decimal: bool) -> Result<String> {
    let time: f64 = value.trim().parse().context("некорректный тайминг")?;
    if !time.is_finite() {
        bail!("некорректный тайминг");
    }
    Ok(if decimal {
        format!("{:.6}", time / rate)
    } else {
        format!("{:.0}", time / rate)
    })
}

fn scale_timing(lines: &mut [String], rate: f64) -> Result<()> {
    for line in lines.iter_mut().filter(|line| data_line(line)) {
        let mut fields: Vec<String> = line.split(',').map(str::to_owned).collect();
        if fields.len() < 2 {
            bail!("некорректная точка тайминга");
        }
        fields[0] = scale_time(&fields[0], rate, true)?;
        let beat_length: f64 = fields[1].trim().parse().context("некорректный BPM")?;
        if beat_length > 0.0 && !fields.get(6).is_some_and(|field| field.trim() == "0") {
            fields[1] = scale_time(&fields[1], rate, true)?;
        }
        *line = fields.join(",");
    }
    Ok(())
}

fn scale_events(lines: &mut Vec<String>, rate: f64) -> Result<()> {
    let mut output = Vec::new();
    for line in lines.drain(..) {
        let kind = line.split(',').next().unwrap_or_default().trim();
        match kind {
            "0" | "Background" => output.push(line),
            "2" | "Break" => {
                let mut fields: Vec<_> = line.split(',').map(str::to_owned).collect();
                if fields.len() < 3 {
                    bail!("некорректная пауза карты");
                }
                fields[1] = scale_time(&fields[1], rate, false)?;
                fields[2] = scale_time(&fields[2], rate, false)?;
                output.push(fields.join(","));
            }
            _ if !data_line(&line) => output.push(line),
            _ => {}
        }
    }
    *lines = output;
    Ok(())
}

fn scale_objects(lines: &mut Vec<String>, rate: f64, no_spinners: bool) -> Result<()> {
    if rate == 1.0 && !no_spinners {
        return Ok(());
    }
    let mut output = Vec::new();
    let mut objects = 0;
    for line in lines.drain(..) {
        if !data_line(&line) {
            output.push(line);
            continue;
        }
        let mut fields: Vec<_> = line.split(',').map(str::to_owned).collect();
        let kind: u32 = fields
            .get(3)
            .context("некорректный объект")?
            .trim()
            .parse()?;
        if kind & 8 != 0 && no_spinners {
            continue;
        }
        if rate != 1.0 {
            fields[2] = scale_time(&fields[2], rate, false)?;
            if kind & 8 != 0 {
                let end = fields.get_mut(5).context("у спиннера нет конца")?;
                *end = scale_time(end, rate, false)?;
            } else if kind & 128 != 0 {
                let end = fields.get_mut(5).context("у длинной ноты нет конца")?;
                let (time, sample) = end.split_once(':').unwrap_or((end, ""));
                let time = scale_time(time, rate, false)?;
                *end = if sample.is_empty() {
                    time
                } else {
                    format!("{time}:{sample}")
                };
            }
        }
        objects += 1;
        output.push(fields.join(","));
    }
    if objects == 0 {
        bail!("в тренировочной карте не осталось объектов");
    }
    *lines = output;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "osu file format v14\n[General]\nAudioFilename:song.mp3\nPreviewTime:1200\n[Metadata]\nVersion:Normal\nBeatmapID:50\nBeatmapSetID:40\n[Difficulty]\nApproachRate:8\n[Events]\n0,0,\"background.jpg\",0,0\n2,1200,2400\nVideo,0,\"video.mp4\"\n[TimingPoints]\n-120,600,4,0,0,100,1,0\n600,-50,4,0,0,100,0,0\n[HitObjects]\n64,64,600,1,0,0:0:0:0:\n64,64,1200,8,0,1800\n64,64,1800,128,0,2400:0:0:0:0:\n";

    #[test]
    fn changes_timing_and_preserves_slider_velocity_and_unmodified_resources() -> Result<()> {
        let options = Options::parse("bpm=200 ar=9,5 cs=4 nospinners")?;
        let map = TrainingMap::build(SOURCE, &options)?;
        assert_eq!(map.rate, 2.0);
        assert_eq!(map.source_audio, "song.mp3");
        for expected in [
            "PreviewTime:600",
            "BeatmapID:0",
            "BeatmapSetID:-1",
            "ApproachRate:9.5",
            "2,600,1200",
            "-60.000000,300.000000",
            "300.000000,-50",
            "64,64,300,1",
            "64,64,900,128,0,1200:",
            "background.jpg",
        ] {
            assert!(map.text.contains(expected), "{expected}");
        }
        assert!(map.text.contains(&format!(
            "AudioFilename:{}",
            map.converted_audio.as_deref().unwrap()
        )));
        assert!(!map.text.contains("video.mp4"));
        assert!(!map.text.contains(",8,0,"));
        assert_eq!(
            TrainingMap::build(SOURCE, &Options::parse("rate=1.2")?)?.rate,
            1.2
        );
        assert!(Options::parse("1.2x").is_err());
        assert!(Options::parse("rate=1.2 bpm=220").is_err());
        Ok(())
    }

    #[test]
    fn training_variants_have_distinct_beatmap_filenames() -> Result<()> {
        let build = |args| TrainingMap::build(SOURCE, &Options::parse(args)?);
        let speed_only = build("rate=1.3")?;
        let ar10 = build("rate=1.3 ar=10")?;
        let slower_ar10 = build("rate=1.2 ar=10")?;
        let pitched = build("rate=1.3 ar=10 pitch")?;

        assert_ne!(speed_only.filename(), ar10.filename());
        assert_ne!(ar10.filename(), slower_ar10.filename());
        assert_eq!(speed_only.converted_audio, ar10.converted_audio);
        assert_ne!(ar10.converted_audio, slower_ar10.converted_audio);
        assert_ne!(ar10.converted_audio, pitched.converted_audio);
        assert_eq!(ar10.filename(), build("ar=10 rate=1.3")?.filename());
        Ok(())
    }
}
