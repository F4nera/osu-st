use std::collections::HashMap;

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use chrono::DateTime;
use st_core::profile::GatewayProfile;

use crate::meta::SetMeta;
use crate::osu_api::Beatmapset;
use crate::state::AppState;

const TEXT: &str = "text/plain; charset=utf-8";

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    let mut response = Response::new(Body::from(body.into()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(TEXT));
    response
}

/// `GET /web/osu-search.php` — osu!direct search through the official API v2.
///
/// The response follows the osu!stable protocol: the first line is the number
/// of results, every following line describes one beatmapset, and `-1` as the
/// first line means an error.
pub async fn search(state: &AppState, query: &HashMap<String, String>) -> Response {
    if !state.api.configured() {
        state
            .log
            .warn("direct: search requested but OSU_ST_OAUTH_ID/OSU_ST_OAUTH_SECRET are empty");
        return text(StatusCode::OK, "-1\nosu!direct is not configured");
    }

    let raw_query = query.get("q").map(String::as_str).unwrap_or("").trim();
    let (search, sort) = search_query(raw_query);
    // osu!direct counts pages from zero and shows 100 results per page, while
    // the osu! API returns 50. One direct page therefore spans two API pages.
    let page = query
        .get("p")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let mode = query
        .get("m")
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|mode| (0..=3).contains(mode));
    let status = status_from_r(query.get("r").map(String::as_str));
    let first_api_page = page.saturating_mul(2).saturating_add(1);

    match state
        .api
        .search(search, mode, status, sort, first_api_page)
        .await
    {
        Ok(first) => {
            let mut sets = first.beatmapsets;
            let first_full = sets.len() >= API_PAGE_SIZE;
            // A full first API page means the direct page is not complete yet.
            let mut more = first_full;
            if first_full {
                match state
                    .api
                    .search(search, mode, status, sort, first_api_page + 1)
                    .await
                {
                    Ok(second) => {
                        more = second.beatmapsets.len() >= API_PAGE_SIZE;
                        sets.extend(second.beatmapsets);
                    }
                    Err(err) => state
                        .log
                        .warn(format!("direct: second search page failed: {err:#}")),
                }
            }
            let sets = dedup_sets(sets);
            let meta = state.meta.enrich(&sets).await;
            state.meta.prefetch_posts(&sets).await;
            state.log.info(format!(
                "direct: search q={:?} page={} -> {} sets{}",
                search,
                page,
                sets.len(),
                if more { " (more)" } else { "" }
            ));
            // osu!direct understands `count + 1` as "ask for the next page".
            let count = if more { sets.len() + 1 } else { sets.len() };
            let mut body = count.to_string();
            for set in &sets {
                body.push('\n');
                body.push_str(&search_line(
                    set,
                    meta.get(&set.id).copied().unwrap_or_default(),
                ));
            }
            text(StatusCode::OK, body)
        }
        Err(err) => {
            state.log.warn(format!("direct: search failed: {err:#}"));
            text(StatusCode::OK, format!("-1\n{err:#}"))
        }
    }
}

/// `GET /web/osu-search-set.php?s=<set id>` — metadata for a single set.
pub async fn set_info(state: &AppState, query: &HashMap<String, String>) -> Response {
    if !state.api.configured() {
        return text(StatusCode::OK, "-1\nosu!direct is not configured");
    }

    let set_id = query.get("s").and_then(|value| value.parse::<u32>().ok());
    let beatmap_id = query.get("b").and_then(|value| value.parse::<u32>().ok());
    let checksum = query
        .get("c")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty());

    let result = match (set_id, beatmap_id, checksum) {
        (Some(id), _, _) => state.api.beatmapset(id).await,
        (None, Some(id), _) => match state.api.beatmap(id).await {
            Ok(beatmap) => state.api.beatmapset(beatmap.beatmapset_id).await,
            Err(err) => Err(err),
        },
        (None, None, Some(checksum)) => match state.api.beatmap_by_checksum(checksum).await {
            Ok(beatmap) => state.api.beatmapset(beatmap.beatmapset_id).await,
            Err(err) => Err(err),
        },
        _ => {
            return text(StatusCode::BAD_REQUEST, "-1\nmissing set id");
        }
    };

    match result {
        Ok(set) => {
            let meta = state.meta.enrich(std::slice::from_ref(&set)).await;
            let mut meta = meta.get(&set.id).copied().unwrap_or_default();
            meta.post_id = state.meta.post_id(&set).await;
            state.log.info(format!(
                "direct: set info {} ({})",
                set.id,
                set.display_title()
            ));
            text(StatusCode::OK, set_info_line(&set, meta))
        }
        Err(err) => {
            state.log.warn(format!("direct: set info failed: {err:#}"));
            text(StatusCode::OK, format!("-1\n{err:#}"))
        }
    }
}

/// `GET /d/<set id>` or `/d/<set id>n` — downloads from the selected mirror
/// with fallbacks.
pub async fn download(state: &AppState, set_id: u32, no_video: bool) -> Response {
    let candidates: Vec<_> = state
        .config
        .mirror
        .candidates(set_id, no_video)
        .into_iter()
        .filter(|(_, url)| url.starts_with("http://") || url.starts_with("https://"))
        .collect();

    if candidates.is_empty() {
        state
            .log
            .warn("direct: no valid mirror template configured");
        return text(StatusCode::INTERNAL_SERVER_ERROR, "no mirror configured");
    }

    for (mirror, url) in candidates {
        match state
            .download
            .get(&url)
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
        {
            Ok(upstream) if upstream.status().is_success() => {
                state.log.info(format!(
                    "direct: set {set_id} ({}) via {}",
                    if no_video { "no video" } else { "full" },
                    mirror.label()
                ));
                let content_type = upstream
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream"));
                let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
                *response.status_mut() = StatusCode::OK;
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, content_type);
                response.headers_mut().insert(
                    header::CONTENT_DISPOSITION,
                    HeaderValue::from_str(&format!("attachment; filename=\"set-{set_id}.osz\""))
                        .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
                );
                return response;
            }
            Ok(upstream) => {
                state.log.warn(format!(
                    "direct: mirror {} returned {} for set {set_id}",
                    mirror.label(),
                    upstream.status()
                ));
            }
            Err(err) => {
                state.log.warn(format!(
                    "direct: mirror {} failed for set {set_id}: {err}",
                    mirror.label()
                ));
            }
        }
    }

    text(StatusCode::BAD_GATEWAY, "all mirrors failed")
}

/// Local avatar for the configured or detected user id.
///
/// Returns `None` when the request should be proxied to the remote server.
pub async fn avatar(state: &AppState, profile: &GatewayProfile, path: &str) -> Option<Response> {
    let id: u32 = path.trim_start_matches('/').parse().ok()?;
    let expected = profile
        .display
        .avatar_user_id
        .or(state.user_id(&profile.domain).await);
    if expected != Some(id) {
        return None;
    }
    let file = profile.display.avatar.as_deref()?;
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) => {
            state
                .log
                .warn(format!("direct: cannot read local avatar {file}: {err}"));
            return None;
        }
    };
    let content_type = match std::path::Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/jpeg",
    };
    state
        .log
        .info(format!("direct: local avatar for user {id}"));
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    Some(response)
}

pub fn parse_download_path(path: &str) -> Option<(u32, bool)> {
    let raw = path.strip_prefix("/d/")?.trim_end_matches('/');
    let (digits, no_video) = match raw.strip_suffix('n') {
        Some(digits) => (digits, true),
        None => (raw, false),
    };
    let id = digits.parse::<u32>().ok()?;
    Some((id, no_video))
}

fn search_line(set: &Beatmapset, meta: SetMeta) -> String {
    let artist = clean(set.display_artist());
    let title = clean(set.display_title());
    let creator = clean(&set.creator);
    let file_name = clean(&format!("{artist} - {title}.osz"));

    let mut maps: Vec<&crate::osu_api::Beatmap> = set.beatmaps.iter().collect();
    maps.sort_by(|left, right| left.difficulty_rating.total_cmp(&right.difficulty_rating));
    let versions = maps
        .iter()
        .map(|map| format!("{}@{}", clean(&map.version), mode_int(&map.mode)))
        .collect::<Vec<_>>()
        .join(",");

    // osu!direct search line:
    // filename|artist|title|creator|status|rating|last_update|set_id|topic_id|
    // has_video|has_storyboard|filesize|filesize_novid|versions|post_id
    format!(
        "{}|{}|{}|{}|{}|{:.1}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        file_name,
        artist,
        title,
        creator,
        direct_status(&set.status),
        set.rating,
        format_date(set.last_updated.as_deref()),
        set.id,
        set.topic_id(),
        if set.video { 1 } else { 0 },
        if set.storyboard { 1 } else { 0 },
        meta.size,
        meta.size_novid,
        versions,
        meta.post_id,
    )
}

fn set_info_line(set: &Beatmapset, meta: SetMeta) -> String {
    let artist = clean(set.display_artist());
    let title = clean(set.display_title());
    let creator = clean(&set.creator);

    // osu!direct set info line:
    // file.osz|artist|title|creator|status|rating|last_update|set_id|topic_id|
    // has_video|has_storyboard|filesize|filesize_novid
    format!(
        "{}.osz|{}|{}|{}|{}|{:.1}|{}|{}|{}|{}|{}|{}|{}",
        set.id,
        artist,
        title,
        creator,
        direct_status(&set.status),
        set.rating,
        format_date(set.last_updated.as_deref()),
        set.id,
        set.topic_id(),
        if set.video { 1 } else { 0 },
        if set.storyboard { 1 } else { 0 },
        meta.size,
        meta.size_novid,
    )
}

/// The osu! API page size (osu!direct shows 100 results per page).
const API_PAGE_SIZE: usize = 50;

/// Removes duplicate beatmapsets that can appear when the two API pages
/// overlap, keeping the original API order.
fn dedup_sets(sets: Vec<Beatmapset>) -> Vec<Beatmapset> {
    let mut seen = std::collections::HashSet::with_capacity(sets.len());
    sets.into_iter().filter(|set| seen.insert(set.id)).collect()
}

/// `Newest`, `Top Rated` and `Most Played` are sort orders, not search terms.
fn search_query(raw: &str) -> (&str, Option<&'static str>) {
    match raw {
        "Newest" => ("", Some("ranked_desc")),
        "Top Rated" | "Top+Rated" => ("", Some("rating_desc")),
        "Most Played" | "Most+Played" => ("", Some("plays_desc")),
        _ => (raw, None),
    }
}

/// `r` is the osu!direct display mode, not the osu! API status.
fn status_from_r(value: Option<&str>) -> Option<&'static str> {
    match value {
        // 0 = ranked + approved, 1 = ranked only, 6 = approved, 7 = played before
        Some("0") | Some("1") | Some("6") | Some("7") => Some("ranked"),
        Some("2") => Some("pending"),
        Some("3") => Some("qualified"),
        Some("5") => Some("graveyard"),
        Some("8") => Some("loved"),
        // 4 = all statuses
        _ => None,
    }
}

/// Server-side ranked status used by osu!stable (same values as getscores).
fn direct_status(status: &str) -> i32 {
    match status {
        "ranked" => 2,
        "approved" => 3,
        "qualified" => 4,
        "loved" => 5,
        _ => 0,
    }
}

fn mode_int(mode: &str) -> u8 {
    match mode {
        "taiko" => 1,
        "fruits" | "catch" => 2,
        "mania" => 3,
        _ => 0,
    }
}

fn format_date(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "0000-00-00 00:00:00".to_string();
    };
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return date.format("%Y-%m-%d %H:%M:%S").to_string();
    }
    value.replace('T', " ").chars().take(19).collect()
}

fn clean(value: &str) -> String {
    value.replace('|', "-").replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osu_api::Beatmap;

    fn sample_set() -> Beatmapset {
        Beatmapset {
            id: 774,
            artist: "xi".to_string(),
            title: "FREEDOM DiVE".to_string(),
            creator: "Nakagawa-Kanon".to_string(),
            status: "ranked".to_string(),
            rating: 9.2,
            last_updated: Some("2024-01-02T03:04:05+00:00".to_string()),
            video: true,
            storyboard: false,
            legacy_thread_url: Some("https://osu.ppy.sh/forum/t/379565".to_string()),
            beatmaps: vec![
                Beatmap {
                    id: 1,
                    beatmapset_id: 774,
                    difficulty_rating: 6.5,
                    mode: "osu".to_string(),
                    version: "FOUR DIMENSIONS".to_string(),
                },
                Beatmap {
                    id: 2,
                    beatmapset_id: 774,
                    difficulty_rating: 4.0,
                    mode: "taiko".to_string(),
                    version: "Inner Oni".to_string(),
                },
            ],
            ..Beatmapset::default()
        }
    }

    #[test]
    fn parses_download_paths() {
        assert_eq!(parse_download_path("/d/123"), Some((123, false)));
        assert_eq!(parse_download_path("/d/123n"), Some((123, true)));
        assert_eq!(parse_download_path("/d/abc"), None);
        assert_eq!(parse_download_path("/web/x"), None);
    }

    #[test]
    fn formats_search_lines_like_osu_direct() {
        let line = search_line(
            &sample_set(),
            SetMeta {
                size: 2_048,
                size_novid: 1_024,
                post_id: 1234,
            },
        );
        let fields: Vec<&str> = line.split('|').collect();
        assert_eq!(fields.len(), 15);
        assert_eq!(fields[0], "xi - FREEDOM DiVE.osz");
        assert_eq!(fields[4], "2");
        assert_eq!(fields[5], "9.2");
        assert_eq!(fields[7], "774");
        assert_eq!(fields[8], "379565");
        assert_eq!(fields[11], "2048");
        assert_eq!(fields[12], "1024");
        assert_eq!(fields[13], "Inner Oni@1,FOUR DIMENSIONS@0");
        assert_eq!(fields[14], "1234");
    }

    #[test]
    fn formats_set_info_lines_like_osu_direct() {
        let line = set_info_line(
            &sample_set(),
            SetMeta {
                size: 2_048,
                size_novid: 1_024,
                post_id: 0,
            },
        );
        let fields: Vec<&str> = line.split('|').collect();
        assert_eq!(fields.len(), 13);
        assert_eq!(fields[0], "774.osz");
        assert_eq!(fields[4], "2");
        assert_eq!(fields[5], "9.2");
        assert_eq!(fields[7], "774");
        assert_eq!(fields[8], "379565");
        assert_eq!(fields[11], "2048");
        assert_eq!(fields[12], "1024");
    }

    #[test]
    fn unknown_metadata_is_reported_as_zero() {
        let line = search_line(&sample_set(), SetMeta::default());
        let fields: Vec<&str> = line.split('|').collect();
        assert_eq!(fields[11], "0");
        assert_eq!(fields[12], "0");
        assert_eq!(fields[14], "0");
    }

    #[test]
    fn removes_duplicate_sets_from_overlapping_pages() {
        let mut first = sample_set();
        first.id = 1;
        let mut second = sample_set();
        second.id = 2;
        let mut duplicate = sample_set();
        duplicate.id = 1;

        let sets = dedup_sets(vec![first, second, duplicate]);
        let ids: Vec<u32> = sets.iter().map(|set| set.id).collect();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    fn maps_direct_display_modes() {
        assert_eq!(status_from_r(Some("0")), Some("ranked"));
        assert_eq!(status_from_r(Some("2")), Some("pending"));
        assert_eq!(status_from_r(Some("3")), Some("qualified"));
        assert_eq!(status_from_r(Some("4")), None);
        assert_eq!(status_from_r(Some("8")), Some("loved"));
        assert_eq!(search_query("Top Rated").1, Some("rating_desc"));
        assert_eq!(search_query("hello").0, "hello");
    }
}
