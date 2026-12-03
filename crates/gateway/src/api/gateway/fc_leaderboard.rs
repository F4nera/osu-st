use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::api::bancho_scores::{
    cache_get, cache_put, parse_query, selected_map_from_query, Cache, SelectedMap,
};
use crate::pp::{self, FullComboScore};

pub(super) fn selected_map(request: &Request) -> Option<(&'static Path, SelectedMap)> {
    if request.method() != Method::GET || request.uri().path() != "/web/osu-osz2-getscores.php" {
        return None;
    }

    static SONGS_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    let songs_dir = SONGS_DIR
        .get_or_init(|| {
            if std::env::var("OSU_ST_FC_LEADERBOARD").as_deref() == Ok("1") {
                std::env::var_os("OSU_SONGS_DIR")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
            } else {
                None
            }
        })
        .as_deref()?;
    let params = parse_query(request.uri().query()?);
    if params.get("v").map(String::as_str) != Some("2") {
        return None;
    }
    let map = selected_map_from_query(&params)?;
    (map.mode == Some(0)).then_some((songs_dir, map))
}

pub(super) async fn add_full_combo(
    response: Response,
    songs_dir: &'static Path,
    map: SelectedMap,
) -> Response {
    if response.status() != StatusCode::OK
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
    {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, super::BODY_LIMIT).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if let Some(board) = std::str::from_utf8(&bytes)
        .ok()
        .and_then(Leaderboard::parse)
    {
        let mods = map.mods;
        if let Some(score) = full_combo(songs_dir, map).await {
            let row = fc_row(&score, mods, chrono::Utc::now().timestamp());
            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.remove(header::ETAG);
            parts.headers.remove(header::LAST_MODIFIED);
            parts
                .headers
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return Response::from_parts(parts, Body::from(board.with_first_row(&row)));
        }
    }
    Response::from_parts(parts, Body::from(bytes))
}

async fn full_combo(songs_dir: &'static Path, map: SelectedMap) -> Option<FullComboScore> {
    static CACHE: OnceLock<Cache<(String, u32), FullComboScore>> = OnceLock::new();
    let cache = CACHE.get_or_init(Cache::default);
    let key = (map.checksum.clone(), map.mods);
    if let Some(score) = cache_get(cache, &key) {
        return Some(score);
    }

    let score = tokio::task::spawn_blocking(move || {
        let installed = pp::find_installed_map(songs_dir, map.set_id, &map.checksum).ok()?;
        pp::perfect_osu_score(&installed.path, map.mods)
    })
    .await
    .ok()??;
    cache_put(cache, key, score, Duration::from_secs(30 * 60));
    Some(score)
}

fn fc_row(score: &FullComboScore, mods: u32, timestamp: i64) -> String {
    format!(
        "0|FC · {:.2}pp|{}|{}|0|0|{}|0|0|0|1|{mods}|0|0|{timestamp}|0",
        score.pp,
        score.pp.round() as i64,
        score.combo,
        score.n300,
    )
}

struct Leaderboard<'a> {
    header: Vec<&'a str>,
    count: u32,
    offset: &'a str,
    title: &'a str,
    rating: &'a str,
    personal: &'a str,
    rows: Option<&'a str>,
}

impl<'a> Leaderboard<'a> {
    fn parse(body: &'a str) -> Option<Self> {
        let mut lines = body.splitn(6, '\n');
        let header: Vec<_> = lines.next()?.split('|').collect();
        if header.first()?.parse::<i32>().ok()? < 2
            || !matches!(header.get(1), Some(&"true" | &"false"))
        {
            return None;
        }
        let count = header.get(4)?.parse::<u32>().ok()?.checked_add(1)?;
        Some(Self {
            header,
            count,
            offset: lines.next()?,
            title: lines.next()?,
            rating: lines.next()?,
            personal: lines.next().unwrap_or_default(),
            rows: lines.next(),
        })
    }

    fn with_first_row(self, row: &str) -> String {
        let count = self.count.to_string();
        let header = self
            .header
            .iter()
            .enumerate()
            .map(|(index, field)| if index == 4 { count.as_str() } else { *field })
            .collect::<Vec<_>>()
            .join("|");
        let mut body = format!(
            "{header}\n{}\n{}\n{}\n{}\n{row}",
            self.offset, self.title, self.rating, self.personal,
        );
        if let Some(rows) = self.rows {
            body.push('\n');
            body.push_str(rows);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_rank_zero_with_pp_and_selected_mods_before_real_scores() {
        let score = FullComboScore {
            pp: 246.37,
            combo: 598,
            n300: 401,
        };
        let row = fc_row(&score, 8 | 64 | 128, 1000);
        let input = "2|false|3|4|1|0|\n0\nMap\n9.0\nPersonal best\nReal rank one";
        assert_eq!(
            Leaderboard::parse(input).unwrap().with_first_row(&row),
            "2|false|3|4|2|0|\n0\nMap\n9.0\nPersonal best\n0|FC · 246.37pp|246|598|0|0|401|0|0|0|1|200|0|0|1000|0\nReal rank one"
        );
        let empty = "2|false|3|4|0|0|\n0\nMap\n0.0\n";
        assert_eq!(
            Leaderboard::parse(empty).unwrap().with_first_row(&row),
            format!("2|false|3|4|1|0|\n0\nMap\n0.0\n\n{row}")
        );
        assert!(Leaderboard::parse("-1|false").is_none());
    }
}
