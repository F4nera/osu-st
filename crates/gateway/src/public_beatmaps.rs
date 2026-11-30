use std::{sync::LazyLock, time::Duration};

use anyhow::{Context, Result};
use serde::Deserialize;

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(6))
        .user_agent("osu!ST/2.0")
        .build()
});

#[derive(Deserialize)]
struct Beatmap {
    beatmap_id: i64,
    beatmap_md5: String,
    ranked: i64,
}

impl Beatmap {
    fn ranked_status(&self) -> i64 {
        match self.ranked {
            2..=5 => self.ranked,
            _ => 0,
        }
    }
}

#[derive(Deserialize)]
struct Beatmaps {
    beatmaps: Option<Vec<Beatmap>>,
}

pub fn ranked_status(base: &str, checksum: &str, beatmap_id: i64) -> Result<Option<i64>> {
    let url = format!("{}/api/v1/beatmaps", base.trim_end_matches('/'));
    let exact: Option<Beatmaps> = get(&url, "md5", checksum)?;
    if let Some(map) = exact.and_then(|reply| reply.beatmaps).and_then(|maps| {
        maps.into_iter()
            .find(|map| map.beatmap_md5.eq_ignore_ascii_case(checksum))
    }) {
        return Ok(Some(map.ranked_status()));
    }
    if beatmap_id <= 0 {
        return Ok(None);
    }
    let by_id: Option<Beatmap> = get(&url, "b", &beatmap_id.to_string())?;
    Ok(by_id
        .filter(|map| map.beatmap_id == beatmap_id)
        .map(|map| map.ranked_status()))
}

fn get<T: serde::de::DeserializeOwned>(url: &str, key: &str, value: &str) -> Result<Option<T>> {
    match AGENT
        .get(url)
        .query(key, value)
        .set("Accept", "application/json")
        .call()
    {
        Ok(response) => Ok(Some(
            response
                .into_json()
                .context("invalid public beatmap response")?,
        )),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(error) => Err(anyhow::anyhow!("public beatmap lookup failed: {error}")),
    }
}
