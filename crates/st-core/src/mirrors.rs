use serde::{Deserialize, Serialize};

/// Beatmap mirrors supported by the Direct downloader.
///
/// The selected mirror is tried first, then every other mirror is used as a
/// fallback. A custom template must contain `{id}`; `{variant}` is replaced
/// with `full`/`novideo` and `{novideo}` with `n`/empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorId {
    Auto,
    #[default]
    OsuDirect,
    Beatconnect,
    Sayobot,
    Hinamizawa,
    Catboy,
    Custom,
}

impl MirrorId {
    pub const ALL: [MirrorId; 7] = [
        MirrorId::Auto,
        MirrorId::OsuDirect,
        MirrorId::Beatconnect,
        MirrorId::Sayobot,
        MirrorId::Hinamizawa,
        MirrorId::Catboy,
        MirrorId::Custom,
    ];

    pub fn key(self) -> &'static str {
        match self {
            MirrorId::Auto => "auto",
            MirrorId::OsuDirect => "osu_direct",
            MirrorId::Beatconnect => "beatconnect",
            MirrorId::Sayobot => "sayobot",
            MirrorId::Hinamizawa => "hinamizawa",
            MirrorId::Catboy => "catboy",
            MirrorId::Custom => "custom",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            MirrorId::Auto => "Auto",
            MirrorId::OsuDirect => "osu.direct",
            MirrorId::Beatconnect => "Beatconnect",
            MirrorId::Sayobot => "Sayobot",
            MirrorId::Hinamizawa => "Hinamizawa",
            MirrorId::Catboy => "Catboy",
            MirrorId::Custom => "Custom template",
        }
    }

    pub fn template(self) -> &'static str {
        match self {
            MirrorId::Auto => "",
            MirrorId::OsuDirect => "https://osu.direct/api/d/{id}",
            MirrorId::Beatconnect => "https://beatconnect.io/b/{id}",
            MirrorId::Sayobot => "https://dl.sayobot.cn/beatmaps/download/{variant}/{id}",
            MirrorId::Hinamizawa => "https://mirror.hinamizawa.ai/d/{id}?proxy=true",
            MirrorId::Catboy => "https://catboy.best/d/{id}{novideo}",
            MirrorId::Custom => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorSettings {
    pub selected: MirrorId,
    /// Used when `selected == MirrorId::Custom`.
    #[serde(default)]
    pub custom_template: String,
}

impl Default for MirrorSettings {
    fn default() -> Self {
        Self {
            selected: MirrorId::OsuDirect,
            custom_template: String::new(),
        }
    }
}

impl MirrorSettings {
    pub fn selected_template(&self) -> &str {
        if self.selected == MirrorId::Custom {
            &self.custom_template
        } else {
            self.selected.template()
        }
    }

    pub fn custom_is_valid(&self) -> bool {
        self.selected != MirrorId::Custom
            || (self.custom_template.contains("{id}")
                && self.custom_template.trim().starts_with("https://"))
    }

    /// Download URLs in the order they should be attempted.
    pub fn candidates(&self, set_id: u32, no_video: bool) -> Vec<(MirrorId, String)> {
        let mut order = Vec::with_capacity(MirrorId::ALL.len());
        order.push(self.selected);
        for mirror in MirrorId::ALL {
            if mirror != self.selected {
                order.push(mirror);
            }
        }

        let mut result = Vec::new();
        for mirror in order {
            let template = if mirror == MirrorId::Custom {
                self.custom_template.as_str()
            } else {
                mirror.template()
            };
            if template.is_empty() || !template.contains("{id}") {
                continue;
            }
            result.push((mirror, expand(template, set_id, no_video)));
        }
        result
    }
}

pub fn expand(template: &str, set_id: u32, no_video: bool) -> String {
    template
        .replace("{id}", &set_id.to_string())
        .replace("{variant}", if no_video { "novideo" } else { "full" })
        .replace("{novideo}", if no_video { "n" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_custom_template() {
        assert_eq!(
            expand("https://example.test/{id}/{variant}{novideo}", 42, true),
            "https://example.test/42/novideon"
        );
    }

    #[test]
    fn selected_mirror_goes_first() {
        let settings = MirrorSettings {
            selected: MirrorId::Catboy,
            custom_template: String::new(),
        };
        let candidates = settings.candidates(7, false);
        assert_eq!(candidates[0].0, MirrorId::Catboy);
        assert_eq!(candidates[0].1, "https://catboy.best/d/7");
        assert!(candidates.len() > 1);
    }
}
