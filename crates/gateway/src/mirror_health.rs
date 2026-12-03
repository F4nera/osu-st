use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MISSING_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_MISSING_PER_MIRROR: usize = 128;
const SAMPLE_TTL: Duration = Duration::from_secs(30 * 60);
const EXPLORATION_PERIOD: u32 = 8;

pub type DownloadKey = (i64, bool);

pub enum Outcome {
    Success(Duration),
    Missing,
    Unavailable(Duration),
}

#[derive(Default)]
pub struct MirrorHealth {
    requests: u32,
    mirrors: HashMap<String, Mirror>,
}

#[derive(Default)]
struct Mirror {
    sample: Option<(Instant, Duration)>,
    unavailable_until: Option<Instant>,
    missing: HashMap<DownloadKey, Instant>,
}

pub fn state() -> &'static Mutex<MirrorHealth> {
    static STATE: OnceLock<Mutex<MirrorHealth>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

impl MirrorHealth {
    pub fn order(
        &mut self,
        mut templates: Vec<String>,
        key: DownloadKey,
        now: Instant,
    ) -> Vec<String> {
        templates.retain(|template| {
            let Some(mirror) = self.mirrors.get(template) else {
                return true;
            };
            !mirror.unavailable_until.is_some_and(|until| until > now)
                && !mirror.missing.get(&key).is_some_and(|until| *until > now)
        });
        if templates.is_empty() {
            return templates;
        }
        self.requests = self.requests.wrapping_add(1);
        let sample = |template: &String| {
            self.mirrors
                .get(template)?
                .sample
                .filter(|(at, _)| now.saturating_duration_since(*at) < SAMPLE_TTL)
        };
        // Occasionally learn from a different mirror through a normal download.
        if self.requests % EXPLORATION_PERIOD == 0 {
            templates.sort_by_key(|template| sample(template).map(|(at, _)| at));
        } else {
            templates
                .sort_by_key(|template| sample(template).map_or(Duration::MAX, |(_, time)| time));
        }
        templates
    }

    pub fn record(&mut self, template: &str, key: DownloadKey, now: Instant, outcome: Outcome) {
        let mirror = self.mirrors.entry(template.to_owned()).or_default();
        match outcome {
            Outcome::Success(time) => {
                let time = mirror
                    .sample
                    .filter(|(at, _)| now.saturating_duration_since(*at) < SAMPLE_TTL)
                    .map_or(time, |(_, previous)| previous * 3 / 4 + time / 4);
                mirror.sample = Some((now, time));
                mirror.missing.remove(&key);
            }
            Outcome::Missing => {
                mirror.missing.retain(|_, until| *until > now);
                if mirror.missing.len() >= MAX_MISSING_PER_MIRROR
                    && !mirror.missing.contains_key(&key)
                {
                    if let Some(key) = mirror
                        .missing
                        .iter()
                        .min_by_key(|(_, until)| *until)
                        .map(|(key, _)| *key)
                    {
                        mirror.missing.remove(&key);
                    }
                }
                mirror.missing.insert(key, now + MISSING_TTL);
            }
            Outcome::Unavailable(delay) => {
                let until = now.checked_add(delay).unwrap_or(now + SAMPLE_TTL);
                mirror.unavailable_until = mirror.unavailable_until.max(Some(until));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_from_downloads_and_keeps_map_misses_separate_from_outages() {
        let mut health = MirrorHealth::default();
        let now = Instant::now();
        let key = (42, false);
        let templates = || vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        health.record("a", key, now, Outcome::Success(Duration::from_secs(3)));
        health.record("b", key, now, Outcome::Success(Duration::from_secs(1)));
        assert_eq!(health.order(templates(), key, now), ["b", "a", "c"]);

        health.record("b", key, now, Outcome::Missing);
        assert_eq!(health.order(templates(), key, now), ["a", "c"]);
        assert_eq!(health.order(templates(), (42, true), now), ["b", "a", "c"]);

        health.record("b", key, now, Outcome::Unavailable(Duration::from_secs(45)));
        assert_eq!(health.order(templates(), (43, false), now), ["a", "c"]);
        let later = now + Duration::from_secs(46);
        assert_eq!(
            health.order(templates(), (43, false), later),
            ["b", "a", "c"]
        );
        assert_eq!(health.order(templates(), key, later), ["a", "c"]);
        let later = now + MISSING_TTL;
        assert_eq!(health.order(templates(), key, later), ["b", "a", "c"]);
        assert_eq!(health.order(templates(), key, later), ["c", "a", "b"]);
    }
}
