use serde::Deserialize;
use std::{sync::LazyLock, time::Duration};

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(6))
        .user_agent("osu-local/0.1")
        .build()
});

#[derive(Deserialize)]
struct BeatmapLookup {
    ranked: i64,
}

/// Fetches Akatsuki's legacy beatmap status by the online osu! beatmap ID.
/// Their values match bancho's internal status values: 2..=5; all other
/// statuses are represented locally as pending (0).
pub fn ranked_status(beatmap_id: i64) -> Result<i64, String> {
    if beatmap_id <= 0 {
        return Err("invalid beatmap id".into());
    }
    Ok(lookup_status("beatmap_id", &beatmap_id.to_string())?.unwrap_or(0))
}

pub fn local_ranked_status(checksum: &str, beatmap_id: i64) -> anyhow::Result<Option<i64>> {
    let primary = service_status(checksum, beatmap_id);
    if let Ok(Some(status)) = primary {
        return Ok(Some(status));
    }

    let base =
        std::env::var("AKATSUKI_PUBLIC_API_BASE").unwrap_or_else(|_| "https://akatsuki.gg".into());
    match crate::public_beatmaps::ranked_status(&base, checksum, beatmap_id) {
        Ok(Some(status)) => Ok(Some(status)),
        Ok(None) => primary.map_err(anyhow::Error::msg),
        Err(error) => Err(error.context(match primary {
            Ok(None) => "Akatsuki beatmap service did not find the difficulty".to_owned(),
            Err(error) => error,
            Ok(Some(_)) => unreachable!("successful primary lookup already returned"),
        })),
    }
}

fn service_status(checksum: &str, beatmap_id: i64) -> Result<Option<i64>, String> {
    if let Some(status) = lookup_status("beatmap_md5", checksum)? {
        return Ok(Some(status));
    }
    if beatmap_id > 0 {
        return lookup_status("beatmap_id", &beatmap_id.to_string());
    }
    Ok(None)
}

fn lookup_status(parameter: &str, value: &str) -> Result<Option<i64>, String> {
    // Beatmap lookup belongs to Akatsuki's beatmaps-service host. The main
    // akatsuki.gg host routes /api to a separate public API and returns 404
    // for this lookup path, which previously cached every map as Pending.
    let base = std::env::var("AKATSUKI_API_BASE")
        .unwrap_or_else(|_| "https://beatmaps.akatsuki.gg".to_string());
    let url = format!(
        "{}/api/akatsuki/v1/beatmaps/lookup?{parameter}={value}",
        base.trim_end_matches('/')
    );
    match AGENT.get(&url).call() {
        Ok(response) => {
            let beatmap: BeatmapLookup = response
                .into_json()
                .map_err(|error| format!("Akatsuki response: {error}"))?;
            Ok(Some(match beatmap.ranked {
                2..=5 => beatmap.ranked,
                _ => 0,
            }))
        }
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(error) => Err(format!("Akatsuki lookup failed: {error}")),
    }
}
