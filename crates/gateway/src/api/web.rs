use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use sqlx::{QueryBuilder, SqliteConnection, SqlitePool};

use crate::beatmaps;
use crate::crypto::decrypt_score_data;
use crate::models::{Beatmap, Score, User, UserStats};
use crate::pp::{self, ScoreParams};
use crate::state::AppState;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const AUTH_TTL: i64 = 300;

fn text(body: impl Into<String>) -> Response {
    (StatusCode::OK, body.into()).into_response()
}

fn empty() -> Response {
    (StatusCode::OK, Vec::<u8>::new()).into_response()
}

fn unauthorized() -> Response {
    StatusCode::UNAUTHORIZED.into_response()
}

fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

async fn public_set_id(pool: &SqlitePool, map: &Beatmap) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT official_set_id FROM mapsets WHERE id = ? AND official_set_id IS NOT NULL LIMIT 1",
    )
    .bind(map.set_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(map.set_id)
}

fn file_response(bytes: Vec<u8>, content_type: &str, filename: Option<String>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Some(name) = filename {
        let safe = name.replace(['"', '\r', '\n'], "");
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    (StatusCode::OK, headers, bytes).into_response()
}

pub async fn proxy_external_assets(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        return not_found();
    }
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return not_found();
    };
    let hostname = host
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let domain = state.config.tls_domain.to_ascii_lowercase();
    let Some(subdomain) = hostname.strip_suffix(&format!(".{domain}")) else {
        return not_found();
    };
    if state.config.managed_local
        && (!matches!(subdomain, "b" | "assets")
            || request.uri().query().is_some()
            || !crate::osu_api::is_configured())
    {
        return not_found();
    }
    let upstream = match subdomain {
        "b" => "b.ppy.sh",
        "assets" => "assets.ppy.sh",
        "osu" => "osu.ppy.sh",
        "api" => "osu.ppy.sh",
        _ => return not_found(),
    };
    let path = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let Ok(location) = HeaderValue::from_str(&format!("https://{upstream}{path}")) else {
        return not_found();
    };
    let mut response = StatusCode::MOVED_PERMANENTLY.into_response();
    response.headers_mut().insert(header::LOCATION, location);
    response
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

pub async fn authenticate(state: &AppState, username: &str, password_md5: &str) -> Option<User> {
    let username = username.trim();
    let password_md5 = password_md5.trim();
    if username.is_empty() || password_md5.is_empty() {
        return None;
    }

    let key = format!("{}:{}", username.to_lowercase(), password_md5);
    if let Some((user_id, expires)) = state.auth_cache.read().await.get(&key).copied() {
        if expires > chrono::Utc::now().timestamp() {
            if let Ok(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
                .bind(user_id)
                .fetch_optional(&state.pool)
                .await
            {
                if let Some(user) = user {
                    return Some(user);
                }
            }
        }
    }

    let user = sqlx::query_as::<_, User>(
        "SELECT * FROM users WHERE lower(username) = lower(?) OR lower(safe_username) = lower(?) LIMIT 1",
    )
    .bind(username)
    .bind(username)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten()?;

    if !bcrypt::verify(password_md5, &user.password_hash).unwrap_or(false) {
        return None;
    }

    state
        .auth_cache
        .write()
        .await
        .insert(key, (user.id, chrono::Utc::now().timestamp() + AUTH_TTL));
    Some(user)
}

async fn find_user_by_password(state: &AppState, password_md5: &str) -> Option<User> {
    let password_md5 = password_md5.trim();
    if password_md5.is_empty() {
        return None;
    }

    let key = format!("pw:{password_md5}");
    if let Some((user_id, expires)) = state.auth_cache.read().await.get(&key).copied() {
        if expires > chrono::Utc::now().timestamp() {
            if let Ok(Some(user)) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
                .bind(user_id)
                .fetch_optional(&state.pool)
                .await
            {
                return Some(user);
            }
        }
    }

    let users = sqlx::query_as::<_, User>("SELECT * FROM users")
        .fetch_all(&state.pool)
        .await
        .ok()?;
    for user in users {
        if bcrypt::verify(password_md5, &user.password_hash).unwrap_or(false) {
            state
                .auth_cache
                .write()
                .await
                .insert(key, (user.id, chrono::Utc::now().timestamp() + AUTH_TTL));
            return Some(user);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Friends / favourites
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct AuthQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub h: String,
}

pub async fn get_friends(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuthQuery>,
) -> Response {
    let Some(user) = authenticate(&state, &query.u, &query.h).await else {
        return unauthorized();
    };
    let friends: Vec<i64> = sqlx::query_scalar(
        "SELECT user2 FROM relationships WHERE user1 = ? AND kind = 0 ORDER BY user2",
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    text(
        friends
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub async fn get_favourites(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuthQuery>,
) -> Response {
    let Some(user) = authenticate(&state, &query.u, &query.h).await else {
        return unauthorized();
    };
    let sets: Vec<i64> =
        sqlx::query_scalar("SELECT setid FROM favourites WHERE userid = ? ORDER BY setid DESC")
            .bind(user.id)
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default();
    text(
        sets.iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[derive(Debug, Deserialize, Default)]
pub struct AddFavouriteQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub h: String,
    #[serde(default)]
    pub a: i64,
}

pub async fn add_favourite(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AddFavouriteQuery>,
) -> Response {
    let Some(user) = authenticate(&state, &query.u, &query.h).await else {
        return unauthorized();
    };
    if query.a <= 0 {
        return text("Invalid beatmapset.");
    }
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM favourites WHERE userid = ? AND setid = ?")
            .bind(user.id)
            .bind(query.a)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
    if exists.is_some() {
        return text("You've already favourited this beatmap!");
    }
    let _ = sqlx::query("INSERT OR IGNORE INTO favourites (userid, setid) VALUES (?, ?)")
        .bind(user.id)
        .bind(query.a)
        .execute(&state.pool)
        .await;
    text("Added favourite!")
}

// ---------------------------------------------------------------------------
// osu!direct
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct SearchQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub h: String,
    #[serde(default)]
    pub r: i64,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub m: i64,
    #[serde(default)]
    pub p: i64,
}

fn fmt_float(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.1}")
    } else {
        "0.0".to_string()
    }
}

fn direct_diff_line(map: &crate::osu_api::OnlineBeatmap) -> String {
    format!(
        "[{}Р В Р’В Р В РІР‚В Р В РІР‚в„ўР вЂ™Р’В­Р В Р Р‹Р Р†Р вЂљРІвЂћСћ] {} {{cs: {} / od: {} / ar: {} / hp: {}}}@{}",
        format!("{:.2}", map.stars),
        direct_text_field(&map.version),
        fmt_float(map.cs),
        fmt_float(map.od),
        fmt_float(map.ar),
        fmt_float(map.hp),
        map.mode
    )
}

fn direct_text_field(value: &str) -> String {
    value.replace('|', "I")
}

fn direct_set_line(set: &crate::osu_api::OnlineSet, include_difficulties: bool) -> String {
    let diffs = if include_difficulties {
        set.beatmaps
            .iter()
            .map(direct_diff_line)
            .collect::<Vec<_>>()
            .join(",")
    } else {
        String::new()
    };
    let status = crate::osu_api::status_code(&set.status);
    if !include_difficulties {
        return format!(
            "{}.osz|{}|{}|{}|{}|10.0|{}|{}|0|0|0|0|0",
            set.id,
            direct_text_field(&set.artist),
            direct_text_field(&set.title),
            direct_text_field(&set.creator),
            status,
            set.last_updated,
            set.id,
        );
    }
    format!(
        "{}.osz|{}|{}|{}|{}|10.0|{}|{}|0|{}|0|0|0|{}",
        set.id,
        direct_text_field(&set.artist),
        direct_text_field(&set.title),
        direct_text_field(&set.creator),
        status,
        set.last_updated,
        set.id,
        if set.has_video { 1 } else { 0 },
        diffs,
    )
}

pub async fn search(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SearchQuery>,
) -> Response {
    if !state.config.gateway_mode && authenticate(&state, &query.u, &query.h).await.is_none() {
        return unauthorized();
    }

    let status = query.r;
    let mode = query.m;
    let search_query = query.q;
    let page = query.p;
    let result = tokio::task::spawn_blocking(move || {
        crate::osu_api::search(status, mode, &search_query, page)
    })
    .await;

    let sets = match result {
        Ok(Ok(sets)) => sets,
        Ok(Err(error)) => {
            tracing::warn!(%error, "osu! Direct library search failed");
            return text(format!(
                "-1\nFailed to retrieve the official osu! beatmap library: {error}"
            ));
        }
        Err(error) => {
            tracing::warn!(%error, "osu! Direct search worker failed");
            return text("-1\nBeatmap search worker failed.");
        }
    };

    let count = if sets.len() == 100 { 101 } else { sets.len() };
    let mut lines = Vec::with_capacity(sets.len() + 1);
    lines.push(count.to_string());
    lines.extend(sets.iter().map(|set| direct_set_line(set, true)));
    text(lines.join("\n"))
}

#[derive(Debug, Deserialize, Default)]
pub struct SearchSetQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub h: String,
    #[serde(default)]
    pub s: Option<i64>,
    #[serde(default)]
    pub b: Option<i64>,
    #[serde(default)]
    pub c: Option<String>,
}

pub async fn search_set(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SearchSetQuery>,
) -> Response {
    if !state.config.gateway_mode && authenticate(&state, &query.u, &query.h).await.is_none() {
        return unauthorized();
    }

    let remote = if !crate::osu_api::is_configured() {
        None
    } else if let Some(set_id) = query.s {
        tokio::task::spawn_blocking(move || crate::osu_api::get_set(set_id))
            .await
            .ok()
            .and_then(Result::ok)
    } else if let Some(map_id) = query.b {
        tokio::task::spawn_blocking(move || crate::osu_api::lookup_set(Some(map_id), None))
            .await
            .ok()
            .and_then(Result::ok)
    } else if let Some(checksum) = query.c.as_deref() {
        let checksum = checksum.to_string();
        tokio::task::spawn_blocking(move || crate::osu_api::lookup_set(None, Some(&checksum)))
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        None
    };

    if let Some(set) = remote {
        return text(direct_set_line(&set, false));
    }

    let map = if let Some(set_id) = query.s {
        sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE set_id = ? ORDER BY id LIMIT 1")
            .bind(set_id)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten()
    } else if let Some(map_id) = query.b {
        sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE id = ? LIMIT 1")
            .bind(map_id)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten()
    } else if let Some(md5) = query.c {
        sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE md5 = ? LIMIT 1")
            .bind(md5)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let Some(map) = map else {
        return empty();
    };
    let set_id = public_set_id(&state.pool, &map).await;

    let rating: f64 =
        sqlx::query_scalar("SELECT COALESCE(AVG(rating), 10.0) FROM ratings WHERE map_md5 = ?")
            .bind(&map.md5)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(10.0);

    text(format!(
        "{}.osz|{}|{}|{}|{}|{:.1}|{}|{}|0|0|0|0|0",
        set_id, map.artist, map.title, map.creator, map.status, rating, map.last_update, set_id
    ))
}

// ---------------------------------------------------------------------------
// Beatmap info (editor / song select)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct BeatmapInfoRequest {
    #[serde(default, rename = "Filenames")]
    pub filenames: Vec<String>,
    #[serde(default, rename = "Ids")]
    pub ids: Vec<i64>,
}

fn osuapi_status(status: i64) -> i64 {
    match status {
        2 => 1,
        3 => 2,
        4 => 3,
        5 => 4,
        _ => 0,
    }
}

pub async fn get_beatmap_info(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AuthQuery>,
    body: Bytes,
) -> Response {
    let Some(user) = authenticate(&state, &query.u, &query.h).await else {
        return unauthorized();
    };

    let Ok(request) = serde_json::from_slice::<BeatmapInfoRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    tracing::debug!(
        "beatmap info request: {} filename(s), {} id(s)",
        request.filenames.len(),
        request.ids.len()
    );

    // Song select also sends bulk requests for the entire library. Only do a
    // live lookup for a single difficulty; bulk replies use the local cache.
    let refresh_status = state.config.managed_local
        && !state.config.local_status_source.is_empty()
        && request.filenames.len() == 1
        && request.ids.is_empty();
    let mut lines = Vec::new();
    for (index, filename) in request.filenames.iter().enumerate() {
        let Some(mut map) = sqlx::query_as::<_, Beatmap>(
            "SELECT * FROM maps WHERE filename = ? ORDER BY id LIMIT 1",
        )
        .bind(filename)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten() else {
            continue;
        };

        if refresh_status {
            crate::local_server::refresh_visible_map_status(&state, &map.md5).await;
            map.status = sqlx::query_scalar("SELECT status FROM maps WHERE md5 = ?")
                .bind(&map.md5)
                .fetch_one(&state.pool)
                .await
                .unwrap_or(map.status);
        }
        let mut grades = vec!["N".to_string(); 4];
        let best: Vec<(i64, String)> = sqlx::query_as(
            "SELECT mode, grade FROM scores WHERE map_md5 = ? AND userid = ? AND status = 2 \
             ORDER BY pp DESC, score DESC",
        )
        .bind(&map.md5)
        .bind(user.id)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
        for (mode, grade) in best {
            if (0..4).contains(&mode) && grades[mode as usize] == "N" {
                grades[mode as usize] = grade;
            }
        }

        let set_id = public_set_id(&state.pool, &map).await;
        lines.push(format!(
            "{index}|{}|{}|{}|{}|{}",
            map.id,
            set_id,
            map.md5,
            osuapi_status(map.status),
            grades.join("|")
        ));
    }

    text(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Leaderboards
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
pub struct ScoresQuery {
    #[serde(default)]
    pub us: String,
    #[serde(default)]
    pub ha: String,
    #[serde(default)]
    pub s: i64,
    #[serde(default)]
    pub vv: i64,
    #[serde(default)]
    pub v: i64,
    #[serde(default)]
    pub c: String,
    #[serde(default)]
    pub f: String,
    #[serde(default)]
    pub m: i64,
    #[serde(default)]
    pub i: i64,
    #[serde(default)]
    pub mods: Option<i64>,
    #[serde(default)]
    pub h: String,
    #[serde(default)]
    pub a: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct LeaderRow {
    pub id: i64,
    pub userid: i64,
    pub username: String,
    pub score: i64,
    pub pp: f64,
    pub max_combo: i64,
    pub n300: i64,
    pub n100: i64,
    pub n50: i64,
    pub nmiss: i64,
    pub ngeki: i64,
    pub nkatu: i64,
    pub mods: i64,
    pub perfect: i64,
    pub submitted_at: i64,
    pub has_replay: bool,
    pub rank: i64,
    pub position: i64,
}

fn score_listing(row: &LeaderRow, display_pp: bool) -> String {
    // osu!stable reads the leaderboard value as an integer from the score field.
    let value = if display_pp {
        row.pp.round() as i64
    } else {
        row.score
    };
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        row.id,
        row.username,
        value,
        row.max_combo,
        row.n50,
        row.n100,
        row.n300,
        row.nmiss,
        row.nkatu,
        row.ngeki,
        row.perfect,
        row.mods,
        row.userid,
        row.rank,
        row.submitted_at,
        i32::from(row.has_replay)
    )
}

async fn map_rank(
    pool: &SqlitePool,
    map_md5: &str,
    mode: i64,
    user_id: i64,
    by_score: bool,
) -> Option<i64> {
    let query = if by_score {
        "WITH best AS (
             SELECT score FROM scores WHERE map_md5 = ?1 AND mode = ?2 AND userid = ?3
             AND status IN (1, 2) ORDER BY score DESC, id LIMIT 1
         )
         SELECT (SELECT COUNT(DISTINCT userid) + 1 FROM scores
                 WHERE map_md5 = ?1 AND mode = ?2 AND status IN (1, 2)
                 AND score > best.score) FROM best"
    } else {
        "WITH best AS (
             SELECT pp, score FROM scores WHERE map_md5 = ?1 AND mode = ?2 AND userid = ?3
             AND status = 2 ORDER BY pp DESC, score DESC, id LIMIT 1
         )
         SELECT (SELECT COUNT(DISTINCT userid) + 1 FROM scores
                 WHERE map_md5 = ?1 AND mode = ?2 AND status = 2
                 AND (pp > best.pp OR (pp = best.pp AND score > best.score))) FROM best"
    };
    sqlx::query_scalar(query)
        .bind(map_md5)
        .bind(mode)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

pub async fn get_scores(
    State(state): State<Arc<AppState>>,
    Query(mut query): Query<ScoresQuery>,
) -> Response {
    let Some(user) = authenticate(&state, &query.us, &query.ha).await else {
        return unauthorized();
    };

    if state.config.managed_local {
        query.c.make_ascii_lowercase();
        if let Some(session) = state.session_by_user(user.id as i32).await {
            super::bancho::select_leaderboard(
                &state,
                &session,
                &query.c,
                query.m.clamp(0, 3),
                query.v,
                query.mods,
            )
            .await;
        }
        beatmaps::ensure_local_map(&state.pool, &state.config, &query.c, query.i).await;
        crate::local_server::refresh_visible_map_status(&state, &query.c).await;
    }
    let map = sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE md5 = ? LIMIT 1")
        .bind(&query.c)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();

    let Some(map) = map else {
        // Unknown md5: if a map with this filename exists the client just
        // needs to update its local copy.
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM maps WHERE filename = ? LIMIT 1")
                .bind(&query.f)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
        return text(if exists.is_some() {
            "1|false"
        } else {
            "-1|false"
        });
    };

    if map.status < 2 {
        return text(format!("{}|false", map.status));
    }

    let max_view = if state.config.managed_local && !state.config.local_supporter {
        1
    } else {
        4
    };
    let leaderboard_type = query.v.clamp(0, max_view);
    let selected_mode = query.m.clamp(0, 3);
    let mods = query.mods.unwrap_or_default();
    let mut mode = selected_mode;
    if state.config.managed_local {
        mode = crate::local_server::score_mode(selected_mode, mods);
        if leaderboard_type != 2 && mode == selected_mode && mods == 0 {
            if let Some(session) = state.session_by_user(user.id as i32).await {
                let status = session.status.lock().await;
                if status.mode as i64 == selected_mode {
                    mode = crate::local_server::score_mode(selected_mode, status.mods as i64);
                }
            }
        }
    }
    let rows = match leaderboard_rows(
        &state.pool,
        &map.md5,
        mode,
        &user,
        leaderboard_type,
        mods,
        state.config.leaderboard_uses_score(mode),
    )
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not load local map leaderboard");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let visible = |row: &&LeaderRow| {
        if leaderboard_type == 0 {
            row.userid == user.id
        } else {
            row.position <= 50
        }
    };

    let rating: f64 =
        sqlx::query_scalar("SELECT COALESCE(AVG(rating), 0.0) FROM ratings WHERE map_md5 = ?")
            .bind(&map.md5)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0.0);

    let public_set_id = public_set_id(&state.pool, &map).await;
    let mut lines = vec![
        format!(
            "{}|false|{}|{}|{}|0|",
            map.status,
            map.id,
            public_set_id,
            rows.iter().filter(visible).count()
        ),
        format!(
            "0\n{} - {} [{}]\n{:.1}",
            map.artist, map.title, map.version, rating
        ),
    ];

    let display_pp = state.config.leaderboard_displays_pp(mode);
    if let Some(best) = rows.iter().find(|row| row.userid == user.id) {
        lines.push(score_listing(best, display_pp));
    } else {
        lines.push(String::new());
    }

    for row in rows.iter().filter(visible) {
        lines.push(score_listing(row, display_pp));
    }
    text(lines.join("\n"))
}

async fn leaderboard_rows(
    pool: &SqlitePool,
    checksum: &str,
    mode: i64,
    user: &User,
    view: i64,
    mods: i64,
    by_score: bool,
) -> Result<Vec<LeaderRow>, sqlx::Error> {
    let order = if by_score {
        "score DESC"
    } else {
        "pp DESC, score DESC"
    };
    let mut qb = QueryBuilder::new(
        "WITH candidates AS (
           SELECT s.id, s.userid, u.username, s.score, s.pp, s.max_combo, s.n300, s.n100, s.n50,
                  s.nmiss, s.ngeki, s.nkatu, s.mods, s.perfect, s.submitted_at,
                  ROW_NUMBER() OVER (PARTITION BY s.userid ORDER BY ",
    );
    qb.push(order)
        .push(", s.id) AS best FROM scores s JOIN users u ON u.id = s.userid WHERE s.map_md5 = ")
        .push_bind(checksum)
        .push(" AND s.mode = ")
        .push_bind(mode);
    if view == 2 {
        qb.push(" AND s.status IN (1, 2) AND s.mods = ")
            .push_bind(mods);
    } else if by_score {
        // Status 2 marks the PP best. A higher raw score can have status 1.
        qb.push(" AND s.status IN (1, 2)");
    } else {
        qb.push(" AND s.status = 2");
    }
    match view {
        3 => {
            qb.push(" AND (s.userid = ").push_bind(user.id);
            qb.push(
                " OR EXISTS (
                SELECT 1 FROM relationships f WHERE f.user1 = ",
            );
            qb.push_bind(user.id)
                .push(" AND f.user2 = s.userid AND f.kind = 0))");
        }
        4 => {
            qb.push(" AND u.country = ").push_bind(&user.country);
        }
        _ => {}
    }
    qb.push(
        "), ranked AS (
        SELECT candidates.*,
               RANK() OVER (ORDER BY ",
    )
    .push(order)
    .push(") AS rank, ROW_NUMBER() OVER (ORDER BY ")
    .push(order)
    .push(", id) AS position FROM candidates WHERE best = 1
        )
        SELECT ranked.*, EXISTS(SELECT 1 FROM replays r WHERE r.score_id = ranked.id) AS has_replay
        FROM ranked WHERE ",
    );
    if view != 0 {
        qb.push("position <= 50 OR ");
    }
    qb.push("userid = ")
        .push_bind(user.id)
        .push(" ORDER BY position");
    qb.build_query_as::<LeaderRow>().fetch_all(pool).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn map_leaderboard_selects_each_players_best_by_the_configured_metric() -> anyhow::Result<()> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        sqlx::query(
            "INSERT INTO users (id, username, safe_username, password_hash)
             VALUES (11, 'One', 'one', ''), (12, 'Two', 'two', ''), (13, 'Three', 'three', '')",
        )
        .execute(&pool)
        .await?;
        let user: User = sqlx::query_as("SELECT * FROM users WHERE id = 11")
            .fetch_one(&pool)
            .await?;

        for (mode, mods) in [(0, 0), (4, 128), (8, 8192)] {
            sqlx::query(
                "INSERT INTO scores (map_md5, mode, mods, userid, score, pp, status)
                 VALUES ('map', ?1, ?2, 11, 100, 30, 2),
                        ('map', ?1, ?2, 11, 300, 10, 1),
                        ('map', ?1, ?2, 12, 200, 40.6, 2),
                        ('map', ?1, ?2, 13, 200, 25, 2),
                        ('map', ?1, ?2, 13, 500, 60, 0)",
            )
            .bind(mode)
            .bind(mods)
            .execute(&pool)
            .await?;

            for view in [1, 2] {
                let ranking = |rows: &[LeaderRow]| {
                    rows.iter()
                        .map(|row| (row.userid, row.score, row.rank))
                        .collect::<Vec<_>>()
                };
                let by_score = leaderboard_rows(&pool, "map", mode, &user, view, mods, true).await?;
                let by_pp = leaderboard_rows(&pool, "map", mode, &user, view, mods, false).await?;
                assert_eq!(ranking(&by_score), [(11, 300, 1), (12, 200, 2), (13, 200, 2)]);
                assert_eq!(ranking(&by_pp), [(12, 200, 1), (11, 100, 2), (13, 200, 3)]);
                let points = score_listing(&by_score[0], false);
                let performance = score_listing(&by_pp[0], true);
                assert_eq!(points.split('|').nth(2), Some("300"));
                assert_eq!(performance.split('|').nth(2), Some("41"));
            }
            assert_eq!(map_rank(&pool, "map", mode, 11, true).await, Some(1));
            assert_eq!(map_rank(&pool, "map", mode, 11, false).await, Some(2));
            assert_eq!(map_rank(&pool, "map", mode, 14, false).await, None);
        }
        Ok(())
    }

    #[tokio::test]
    async fn local_ranked_score_uses_max_points_per_ranked_map() -> anyhow::Result<()> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let mut conn = pool.acquire().await?;
        sqlx::query("INSERT INTO maps (md5, status) VALUES ('ranked', 2), ('loved', 5)")
            .execute(&mut *conn).await?;
        sqlx::query(
            "INSERT INTO scores (map_md5, userid, score, pp, status, mode)
             VALUES ('ranked', 11, 800, 110, 2, 4), ('ranked', 11, 1000, 100, 1, 4),
                    ('ranked', 11, 1200, 0, 0, 4), ('loved', 11, 2000, 200, 2, 4)",
        )
        .execute(&mut *conn).await?;
        store_recomputed_stats(&mut conn, 11, 4, true).await?;
        drop(conn);
        let stats = fetch_stats(&pool, 11, 4).await;
        assert_eq!((stats.rscore, stats.pp), (1000, 110.0));

        sqlx::query("UPDATE stats SET rscore = 800 WHERE userid = 11 AND mode = 4")
            .execute(&pool).await?;
        sqlx::query("PRAGMA user_version = 4").execute(&pool).await?;
        crate::local_server::prepare_score_modes(&crate::config::Config::from_env(), &pool).await?;
        let upgraded = fetch_stats(&pool, 11, 4).await;
        assert_eq!((upgraded.rscore, upgraded.pp), (1000, 110.0));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Replays
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
pub struct ReplayQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub h: String,
    #[serde(default)]
    pub m: i64,
    #[serde(default)]
    pub c: i64,
}

pub async fn get_replay(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ReplayQuery>,
) -> Response {
    if authenticate(&state, &query.u, &query.h).await.is_none() {
        return unauthorized();
    }

    let data: Option<Vec<u8>> = sqlx::query_scalar("SELECT data FROM replays WHERE score_id = ?")
        .bind(query.c)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();

    match data {
        Some(data) if !data.is_empty() => file_response(data, "application/octet-stream", None),
        _ => not_found(),
    }
}

// ---------------------------------------------------------------------------
// Score submission
// ---------------------------------------------------------------------------

fn to_i64(value: &str) -> i64 {
    value.trim().parse().unwrap_or(0)
}

pub(crate) fn accuracy(mode: i64, n300: i64, n100: i64, n50: i64, ngeki: i64, nkatu: i64, nmiss: i64) -> f64 {
    let n300 = n300.max(0) as f64;
    let n100 = n100.max(0) as f64;
    let n50 = n50.max(0) as f64;
    let ngeki = ngeki.max(0) as f64;
    let nkatu = nkatu.max(0) as f64;
    let nmiss = nmiss.max(0) as f64;

    match mode {
        1 => {
            let total = n300 + n100 + nmiss;
            if total == 0.0 {
                0.0
            } else {
                (n300 + n50 * 0.5) / total * 100.0
            }
        }
        2 => {
            let total = n300 + n100 + n50 + nkatu + nmiss;
            if total == 0.0 {
                0.0
            } else {
                (n300 + n100 + n50) / total * 100.0
            }
        }
        3 => {
            let total = n300 + n100 + n50 + ngeki + nkatu + nmiss;
            if total == 0.0 {
                0.0
            } else {
                (n300 * 300.0 + ngeki * 300.0 + nkatu * 200.0 + n100 * 100.0 + n50 * 50.0)
                    / (total * 300.0)
                    * 100.0
            }
        }
        _ => {
            let total = n300 + n100 + n50 + nmiss;
            if total == 0.0 {
                0.0
            } else {
                (n300 * 300.0 + n100 * 100.0 + n50 * 50.0) / (total * 300.0) * 100.0
            }
        }
    }
}

pub(crate) fn grade_for(acc: f64, mods: i64, passed: bool) -> &'static str {
    if !passed {
        return "F";
    }
    let hidden = mods & (1 << 3) != 0;
    let flashlight = mods & (1 << 10) != 0;
    if acc >= 100.0 {
        if hidden || flashlight {
            "XH"
        } else {
            "X"
        }
    } else if acc >= 95.0 {
        if hidden || flashlight {
            "SH"
        } else {
            "S"
        }
    } else if acc >= 90.0 {
        "A"
    } else if acc >= 80.0 {
        "B"
    } else if acc >= 70.0 {
        "C"
    } else {
        "D"
    }
}

async fn fetch_stats(pool: &SqlitePool, user_id: i64, mode: i64) -> UserStats {
    sqlx::query_as::<_, UserStats>("SELECT * FROM stats WHERE userid = ? AND mode = ?")
        .bind(user_id)
        .bind(mode)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(crate) async fn recompute_stats(pool: &SqlitePool, user_id: i64, mode: i64) -> UserStats {
    recompute_stats_with_policy(pool, user_id, mode, false).await
}

pub(crate) async fn recompute_stats_with_policy(
    pool: &SqlitePool,
    user_id: i64,
    mode: i64,
    local: bool,
) -> UserStats {
    if let Err(error) = async {
        let mut connection = pool.acquire().await?;
        store_recomputed_stats(&mut connection, user_id, mode, local).await
    }
    .await
    {
        tracing::warn!(%error, user_id, mode, "could not recompute player statistics");
    }
    fetch_stats(pool, user_id, mode).await
}

pub(crate) async fn store_recomputed_stats(
    conn: &mut SqliteConnection,
    user_id: i64,
    mode: i64,
    local: bool,
) -> Result<(), sqlx::Error> {
    let (plays, playtime, acc, max_combo, total_hits, tscore): (i64, i64, f64, i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(play_time), 0), COALESCE(AVG(acc), 0.0), \
             COALESCE(MAX(max_combo), 0), \
             COALESCE(SUM(n300 + n100 + n50 + ngeki + nkatu + nmiss), 0), \
             COALESCE(SUM(score), 0) \
             FROM scores WHERE userid = ? AND mode = ? AND status IN (1, 2)",
    )
    .bind(user_id)
    .bind(mode)
    .fetch_one(&mut *conn)
    .await?;

    let (pp, rscore) = if local {
        let ranked: Vec<f64> = sqlx::query_scalar(
            "SELECT s.pp FROM scores s JOIN maps m ON m.md5 = s.map_md5
             WHERE s.userid = ? AND s.mode = ? AND s.status = 2 AND m.status IN (2, 3)
             ORDER BY s.pp DESC, s.id",
        )
        .bind(user_id)
        .bind(mode)
        .fetch_all(&mut *conn)
        .await?;
        let pp: f64 = ranked
            .iter()
            .enumerate()
            .map(|(index, pp)| pp * crate::local_server::score_weight(index))
            .sum();
        let rscore: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(best_score), 0) FROM (
                SELECT MAX(s.score) AS best_score FROM scores s JOIN maps m ON m.md5 = s.map_md5
                WHERE s.userid = ? AND s.mode = ? AND s.status IN (1, 2) AND m.status IN (2, 3)
                GROUP BY s.map_md5
             )",
        )
        .bind(user_id)
        .bind(mode)
        .fetch_one(&mut *conn)
        .await?;
        (pp, rscore)
    } else {
        sqlx::query_as(
            "SELECT COALESCE(MAX(pp), 0.0), COALESCE(SUM(score), 0)
             FROM scores WHERE userid = ? AND mode = ? AND status = 2",
        )
        .bind(user_id)
        .bind(mode)
        .fetch_one(&mut *conn)
        .await?
    };

    let (xh, x, sh, s, a): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
         COALESCE(SUM(CASE WHEN grade = 'XH' THEN 1 ELSE 0 END), 0), \
         COALESCE(SUM(CASE WHEN grade = 'X' THEN 1 ELSE 0 END), 0), \
         COALESCE(SUM(CASE WHEN grade = 'SH' THEN 1 ELSE 0 END), 0), \
         COALESCE(SUM(CASE WHEN grade = 'S' THEN 1 ELSE 0 END), 0), \
         COALESCE(SUM(CASE WHEN grade = 'A' THEN 1 ELSE 0 END), 0) \
         FROM scores WHERE userid = ? AND mode = ? AND status = 2",
    )
    .bind(user_id)
    .bind(mode)
    .fetch_one(&mut *conn)
    .await?;

    sqlx::query(
        "INSERT INTO stats (userid, mode, tscore, rscore, pp, plays, playtime, acc, max_combo, \
         total_hits, xh_count, x_count, sh_count, s_count, a_count, rank, country_rank) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0) \
         ON CONFLICT(userid, mode) DO UPDATE SET \
         tscore = excluded.tscore, rscore = excluded.rscore, pp = excluded.pp, \
         plays = excluded.plays, playtime = excluded.playtime, acc = excluded.acc, \
         max_combo = excluded.max_combo, total_hits = excluded.total_hits, \
         xh_count = excluded.xh_count, x_count = excluded.x_count, \
         sh_count = excluded.sh_count, s_count = excluded.s_count, \
         a_count = excluded.a_count",
    )
    .bind(user_id)
    .bind(mode)
    .bind(tscore)
    .bind(rscore)
    .bind(pp)
    .bind(plays)
    .bind(playtime)
    .bind(acc)
    .bind(max_combo)
    .bind(total_hits)
    .bind(xh)
    .bind(x)
    .bind(sh)
    .bind(s)
    .bind(a)
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        "WITH ranked AS (
             SELECT userid, RANK() OVER (ORDER BY pp DESC) AS place FROM stats WHERE mode = ?1
         )
         UPDATE stats SET rank = ranked.place FROM ranked
         WHERE stats.mode = ?1 AND stats.userid = ranked.userid AND stats.rank <> ranked.place",
    )
    .bind(mode)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

fn chart_entry(name: &str, before: Option<String>, after: String) -> String {
    format!(
        "{name}Before:{}|{name}After:{after}",
        before.unwrap_or_default()
    )
}

fn chart_value_i64(value: i64) -> String {
    value.to_string()
}

fn chart_value_f64(value: f64) -> String {
    format!("{:.2}", value)
}

async fn score_session_user(state: &AppState, token: &HeaderValue) -> Option<User> {
    let session = state.session_by_token(token.to_str().ok()?).await?;
    sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(i64::from(session.user_id))
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
}

pub(super) async fn submit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    local_profile: Option<Extension<super::gateway::LocalScoreProfile>>,
    mut multipart: Multipart,
) -> Response {
    let mut form: HashMap<String, String> = HashMap::new();
    let mut score_b64: Option<String> = None;
    let mut replay: Option<Vec<u8>> = None;

    loop {
        let Ok(Some(field)) = multipart.next_field().await else {
            break;
        };
        let name = field.name().map(str::to_string).unwrap_or_default();
        let is_file = field.file_name().is_some();
        if name == "score" && is_file {
            if let Ok(bytes) = field.bytes().await {
                replay = Some(bytes.to_vec());
            }
        } else if let Ok(value) = field.text().await {
            if name == "score" {
                score_b64 = Some(value);
            } else {
                form.insert(name, value);
            }
        }
    }

    let iv = form.get("iv").cloned().unwrap_or_default();
    let osuver = form.get("osuver").cloned().unwrap_or_default();
    let password_md5 = form.get("pass").cloned().unwrap_or_default();
    let client_hash_b64 = form.get("s").cloned().unwrap_or_default();
    let exited = form.get("x").map(|v| v.trim() == "1").unwrap_or(false);

    let mut user = match headers.get("osu-token") {
        Some(token) => score_session_user(&state, token).await,
        None => None,
    };
    let (fields, _client_hash) = if !osuver.trim().is_empty() {
        match score_b64
            .as_deref()
            .and_then(|data| decrypt_score_data(data, &client_hash_b64, &iv, &osuver))
        {
            Some(value) => value,
            None => return text("error: no"),
        }
    } else {
        let raw = score_b64.as_deref().unwrap_or_default();
        (
            raw.split(':').map(str::to_string).collect::<Vec<_>>(),
            String::new(),
        )
    };

    // [0] = beatmap md5, [1] = player name, [2..] = the actual score fields.
    if fields.len() < 18 {
        tracing::warn!("score submission with {} fields (need 18)", fields.len());
        return text("error: no");
    }
    if user.is_none() {
        if state.config.managed_local {
            let profile = local_profile.map(|Extension(profile)| profile);
            let session_token =
                profile.and_then(|profile| profile.score_token(password_md5.trim()));
            let displayed_name = &fields[1];
            let is_alias = profile.is_some_and(|profile| profile.matches_alias(displayed_name));
            if !is_alias || session_token.is_none() {
                user = authenticate(&state, displayed_name, &password_md5).await;
            }
            if user.is_none() {
                // Stable can keep an old display nickname after a reconnect.
                // Match the password to the current local session and use its real account.
                if let Some(token) = session_token {
                    user = score_session_user(&state, &token).await;
                }
            }
        } else {
            user = find_user_by_password(&state, &password_md5).await;
        }
    }
    let Some(user) = user else {
        // Empty response: the client will retry once it is online.
        return empty();
    };
    if state.config.managed_local && fields[1].trim() != user.username {
        tracing::info!("restored the authenticated username in the local score");
    }
    let map_md5 = fields[0].trim().to_string();
    let data = &fields[2..];

    let online_checksum = data[0].clone();
    let n300 = to_i64(&data[1]);
    let n100 = to_i64(&data[2]);
    let n50 = to_i64(&data[3]);
    let ngeki = to_i64(&data[4]);
    let nkatu = to_i64(&data[5]);
    let nmiss = to_i64(&data[6]);
    let score_value = to_i64(&data[7]);
    let max_combo = to_i64(&data[8]);
    let perfect = data[9].trim() == "True";
    let mods = to_i64(&data[11]);
    let passed = data[12].trim() == "True" && !exited;
    let base_mode = to_i64(&data[13]).clamp(0, 3);
    let mode = if state.config.managed_local {
        crate::local_server::score_mode(base_mode, mods)
    } else {
        base_mode
    };
    // `st` is the elapsed play time in milliseconds (the client sends `ft` when
    // the player quit early). bancho.py stores milliseconds and adds
    // `time_elapsed // 1000` to the playtime stat, so store seconds here.
    let elapsed_field = if passed { "st" } else { "ft" };
    let elapsed_ms = form
        .get(elapsed_field)
        .or_else(|| form.get("st"))
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, 86_400_000);
    let play_time = elapsed_ms / 1000;
    let client_flags = data[15].chars().filter(|c| *c == ' ').count() as i64;

    let _local_write = if state.config.managed_local {
        beatmaps::ensure_local_map(&state.pool, &state.config, &map_md5, 0).await;
        crate::local_server::refresh_map_status(&state, &map_md5).await;
        Some(crate::local_server::SCORE_WRITE.lock().await)
    } else {
        None
    };
    let Some(map) = sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE md5 = ? LIMIT 1")
        .bind(&map_md5)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
    else {
        return text("error: beatmap");
    };

    let acc = accuracy(base_mode, n300, n100, n50, ngeki, nkatu, nmiss);
    let grade = grade_for(acc, mods, passed).to_string();

    let received_at = chrono::Utc::now();
    let now = received_at.timestamp();

    // Match a retry by its original result, including the client play timestamp.
    // The displayed nickname can change during a reconnect, so the authenticated
    // user ID scopes the key separately.
    let submission_key = state.config.managed_local.then(|| {
        format!(
            "{:x}",
            md5::compute(format!("{map_md5}:{}", data.join(":")))
        )
    });
    let duplicate: Option<i64> = if let Some(key) = &submission_key {
        match sqlx::query_scalar("SELECT id FROM scores WHERE userid = ? AND submission_key = ?")
            .bind(user.id)
            .bind(key)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(duplicate) => duplicate,
            Err(error) => {
                tracing::warn!(%error, "could not check local score submission");
                return empty();
            }
        }
    } else {
        sqlx::query_scalar(
            "SELECT id FROM scores WHERE userid = ? AND map_md5 = ? AND score = ? AND max_combo = ?
             AND mods = ? AND submitted_at > ? LIMIT 1",
        )
        .bind(user.id)
        .bind(&map.md5)
        .bind(score_value)
        .bind(max_combo)
        .bind(mods)
        .bind(now - 120)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
    };
    if let Some(score_id) = duplicate {
        if submission_key.is_none() {
            return text("error: no");
        }
        let stored = match sqlx::query_as::<_, Score>("SELECT * FROM scores WHERE id = ?")
            .bind(score_id)
            .fetch_one(&state.pool)
            .await
        {
            Ok(score) => score,
            Err(error) => {
                tracing::warn!(%error, score_id, "could not load accepted score");
                return empty();
            }
        };
        let stats = fetch_stats(&state.pool, user.id, stored.mode).await;
        let passed = stored.status != 0;
        super::bancho::publish_completed_score(
            &state,
            user.id as i32,
            &map.md5,
            stored.mode,
            passed,
            &stats,
        )
        .await;
        if !passed {
            return text("error: no");
        }
        let rank = map_rank(
            &state.pool, &map.md5, stored.mode, user.id,
            state.config.leaderboard_uses_score(stored.mode),
        ).await;
        return submission_response(
            &state,
            &map,
            user.id,
            SubmissionChart {
                score_id,
                score_value: stored.score,
                max_combo: stored.max_combo,
                acc: stored.acc,
                pp_value: stored.pp,
                previous_best: None,
                map_rank_before: None,
                map_rank_after: rank,
                previous_stats: &stats,
                current_stats: &stats,
                new_score: false,
            },
        )
        .await;
    }

    // Akatsuki's local status values are 2=Ranked and 3=Approved. Pending,
    // Qualified, Loved, and other statuses never award performance points.
    let pp_eligible = state.config.managed_local || matches!(map.status, 2 | 3);
    let mut pp_value = 0.0;
    if passed && pp_eligible {
        let path = beatmaps::osu_file_path(&state.config, &map.md5);
        let params = ScoreParams {
            mode: base_mode,
            mods: mods as u32,
            max_combo: max_combo.max(0) as u32,
            n300: n300.max(0) as u32,
            n100: n100.max(0) as u32,
            n50: n50.max(0) as u32,
            ngeki: ngeki.max(0) as u32,
            nkatu: nkatu.max(0) as u32,
            nmiss: nmiss.max(0) as u32,
        };
        if let Ok(Some(result)) =
            tokio::task::spawn_blocking(move || pp::calculate(&path, &params)).await
        {
            pp_value = result.pp;
        } else if state.config.managed_local {
            tracing::warn!(md5 = %map.md5, "waiting for beatmap data before saving local score");
            return empty();
        }
    }

    let previous_best = sqlx::query_as::<_, Score>(
        "SELECT * FROM scores WHERE map_md5 = ? AND userid = ? AND mode = ? AND status = 2 \
         ORDER BY pp DESC, score DESC LIMIT 1",
    )
    .bind(&map.md5)
    .bind(user.id)
    .bind(mode)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();

    let is_better = passed
        && pp_eligible
        && previous_best
            .as_ref()
            .map(|best| {
                pp_value > best.pp + 1e-9
                    || ((pp_value - best.pp).abs() < 1e-9 && score_value > best.score)
            })
            .unwrap_or(true);

    let previous_stats = fetch_stats(&state.pool, user.id, mode).await;
    let by_score = state.config.leaderboard_uses_score(mode);
    let previous_best = if by_score {
        sqlx::query_as::<_, Score>(
            "SELECT * FROM scores WHERE map_md5 = ? AND userid = ? AND mode = ? AND status IN (1, 2)
             ORDER BY score DESC, id LIMIT 1",
        )
        .bind(&map.md5)
        .bind(user.id)
        .bind(mode)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
    } else {
        previous_best
    };
    let map_rank_before = if previous_best.is_some() {
        map_rank(&state.pool, &map.md5, mode, user.id, by_score).await
    } else {
        None
    };

    let mut transaction = match state.pool.begin().await {
        Ok(transaction) => transaction,
        Err(error) => {
            tracing::warn!(%error, "could not start score submission");
            return text("error: no");
        }
    };
    if is_better {
        if let Err(err) = sqlx::query(
            "UPDATE scores SET status = 1 WHERE map_md5 = ? AND userid = ? AND mode = ? AND status = 2",
        )
        .bind(&map.md5)
        .bind(user.id)
        .bind(mode)
        .execute(&mut *transaction)
        .await {
            tracing::warn!("failed to replace best score: {err}");
            return text("error: no");
        }
    }

    let status = if !passed {
        0
    } else if is_better {
        2
    } else {
        1
    };

    let insert = sqlx::query(
        "INSERT INTO scores (map_md5, userid, score, pp, acc, max_combo, mods, n300, n100, n50, \
         nmiss, ngeki, nkatu, grade, status, submitted_at, mode, play_time, client_flags, \
         replay_md5, online_checksum, perfect, submission_key) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '', ?, ?, ?)",
    )
    .bind(&map.md5)
    .bind(user.id)
    .bind(score_value)
    .bind(pp_value)
    .bind(acc)
    .bind(max_combo)
    .bind(mods)
    .bind(n300)
    .bind(n100)
    .bind(n50)
    .bind(nmiss)
    .bind(ngeki)
    .bind(nkatu)
    .bind(&grade)
    .bind(status)
    .bind(now)
    .bind(mode)
    .bind(play_time)
    .bind(client_flags)
    .bind(&online_checksum)
    .bind(if perfect { 1 } else { 0 })
    .bind(&submission_key)
    .execute(&mut *transaction)
    .await;

    let insert = match insert {
        Ok(insert) => insert,
        Err(err) => {
            tracing::warn!("score insert failed: {err}");
            return text("error: no");
        }
    };
    let score_id = insert.last_insert_rowid();

    if let Some(data) = replay.as_deref() {
        if !data.is_empty() {
            if let Err(err) =
                sqlx::query("INSERT OR REPLACE INTO replays (score_id, data) VALUES (?, ?)")
                    .bind(score_id)
                    .bind(data)
                    .execute(&mut *transaction)
                    .await
            {
                tracing::warn!("failed to store replay: {err}");
                return text("error: no");
            }
        }
    }

    if let Err(err) =
        sqlx::query("UPDATE maps SET plays = plays + 1, passes = passes + ? WHERE md5 = ?")
            .bind(if passed { 1 } else { 0 })
            .bind(&map.md5)
            .execute(&mut *transaction)
            .await
    {
        tracing::warn!("failed to update map play counts: {err}");
        return text("error: no");
    }
    if state.config.managed_local
        && state.config.replay_game_dir.is_some()
        && passed
        && matches!(mode, 4 | 8)
    {
        if let Some(frames) = replay.as_deref() {
            let client_version = if osuver.trim().is_empty() {
                &data[15]
            } else {
                osuver.trim()
            };
            let replay = crate::replay_import::Replay {
                version: client_version,
                beatmap: &map.md5,
                username: &user.username,
                counts: [n300, n100, n50, ngeki, nkatu, nmiss],
                score: score_value,
                combo: max_combo,
                perfect,
                mods,
                ticks: crate::replay_import::timestamp(&data[14], received_at),
                frames,
            };
            if let Err(error) =
                crate::replay_import::stage(&mut transaction, score_id, user.id, &replay).await
            {
                tracing::warn!(%error, "could not queue completed local replay");
                return empty();
            }
        }
    }

    if state.config.managed_local {
        if let Err(error) = store_recomputed_stats(&mut transaction, user.id, mode, true).await {
            tracing::warn!(%error, "could not update local score statistics");
            return empty();
        }
    }
    if let Err(err) = transaction.commit().await {
        tracing::warn!("failed to finish score submission: {err}");
        return text("error: no");
    }

    let current_stats = if state.config.managed_local {
        fetch_stats(&state.pool, user.id, mode).await
    } else {
        recompute_stats(&state.pool, user.id, mode).await
    };

    if state.config.managed_local {
        super::bancho::publish_completed_score(
            &state,
            user.id as i32,
            &map.md5,
            mode,
            passed,
            &current_stats,
        )
        .await;
    }

    if !passed {
        return text("error: no");
    }

    let map_rank_after = map_rank(&state.pool, &map.md5, mode, user.id, by_score).await;

    submission_response(
        &state,
        &map,
        user.id,
        SubmissionChart {
            score_id,
            score_value,
            max_combo,
            acc,
            pp_value,
            previous_best: previous_best.as_ref(),
            map_rank_before,
            map_rank_after,
            previous_stats: &previous_stats,
            current_stats: &current_stats,
            new_score: true,
        },
    )
    .await
}

struct SubmissionChart<'a> {
    score_id: i64,
    score_value: i64,
    max_combo: i64,
    acc: f64,
    pp_value: f64,
    previous_best: Option<&'a Score>,
    map_rank_before: Option<i64>,
    map_rank_after: Option<i64>,
    previous_stats: &'a UserStats,
    current_stats: &'a UserStats,
    new_score: bool,
}

async fn submission_response(
    state: &AppState,
    map: &Beatmap,
    user_id: i64,
    chart: SubmissionChart<'_>,
) -> Response {
    let SubmissionChart {
        score_id,
        score_value,
        max_combo,
        acc,
        pp_value,
        previous_best,
        map_rank_before,
        map_rank_after,
        previous_stats,
        current_stats,
        new_score,
    } = chart;
    let beatmap_chart = [
        chart_entry(
            "rank",
            map_rank_before.map(chart_value_i64),
            map_rank_after.map(chart_value_i64).unwrap_or_default(),
        ),
        chart_entry(
            "rankedScore",
            previous_best.map(|best| chart_value_i64(best.score)),
            chart_value_i64(score_value),
        ),
        chart_entry(
            "totalScore",
            previous_best.map(|best| chart_value_i64(best.score)),
            chart_value_i64(score_value),
        ),
        chart_entry(
            "maxCombo",
            previous_best.map(|best| chart_value_i64(best.max_combo)),
            chart_value_i64(max_combo),
        ),
        chart_entry(
            "accuracy",
            previous_best.map(|best| chart_value_f64(best.acc)),
            chart_value_f64(acc),
        ),
        chart_entry(
            "pp",
            previous_best.map(|best| chart_value_f64(best.pp)),
            chart_value_f64(pp_value),
        ),
        format!("onlineScoreId:{score_id}"),
    ]
    .join("|");

    let overall_chart = [
        chart_entry(
            "rank",
            Some(chart_value_i64(previous_stats.rank)),
            chart_value_i64(current_stats.rank),
        ),
        chart_entry(
            "rankedScore",
            Some(chart_value_i64(previous_stats.rscore)),
            chart_value_i64(current_stats.rscore),
        ),
        chart_entry(
            "totalScore",
            Some(chart_value_i64(previous_stats.tscore)),
            chart_value_i64(current_stats.tscore),
        ),
        chart_entry(
            "maxCombo",
            Some(chart_value_i64(previous_stats.max_combo)),
            chart_value_i64(current_stats.max_combo),
        ),
        chart_entry(
            "accuracy",
            Some(chart_value_f64(previous_stats.acc)),
            chart_value_f64(current_stats.acc),
        ),
        chart_entry(
            "pp",
            Some(chart_value_f64(previous_stats.pp)),
            chart_value_f64(current_stats.pp),
        ),
        "achievements-new:".to_string(),
    ]
    .join("|");

    let base_url = state.config.base_url();
    let public_set_id = public_set_id(&state.pool, map).await;
    let mut parts = vec![
        format!("beatmapId:{}", map.id),
        format!("beatmapSetId:{}", public_set_id),
        format!("beatmapPlaycount:{}", map.plays + i64::from(new_score)),
        format!("beatmapPasscount:{}", map.passes + i64::from(new_score)),
        format!("approvedDate:{}", map.last_update),
        "\n".to_string(),
        "chartId:beatmap".to_string(),
        format!("chartUrl:{base_url}/d/{public_set_id}"),
        "chartName:Beatmap Ranking".to_string(),
        beatmap_chart,
        "\n".to_string(),
        "chartId:overall".to_string(),
        format!("chartUrl:{base_url}/u/{user_id}"),
        "chartName:Overall Ranking".to_string(),
        overall_chart,
    ];
    parts.retain(|part| !part.is_empty());

    text(parts.join("|"))
}

// ---------------------------------------------------------------------------
// Ratings
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct RateQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub p: String,
    #[serde(default)]
    pub c: String,
    #[serde(default)]
    pub v: Option<i64>,
}

pub async fn rate(State(state): State<Arc<AppState>>, Query(query): Query<RateQuery>) -> Response {
    let Some(user) = authenticate(&state, &query.u, &query.p).await else {
        return text("auth fail");
    };

    let map = sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE md5 = ? LIMIT 1")
        .bind(&query.c)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
    let Some(map) = map else {
        return text("no exist");
    };
    if map.status < 2 {
        return text("not ranked");
    }

    let existing: Option<i64> =
        sqlx::query_scalar("SELECT rating FROM ratings WHERE userid = ? AND map_md5 = ?")
            .bind(user.id)
            .bind(&map.md5)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();

    if let Some(value) = query.v {
        if !(1..=10).contains(&value) {
            return text("no exist");
        }
        let _ = sqlx::query(
            "INSERT INTO ratings (userid, map_md5, rating, rated_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(userid, map_md5) DO UPDATE SET rating = excluded.rating, \
             rated_at = excluded.rated_at",
        )
        .bind(user.id)
        .bind(&map.md5)
        .bind(value)
        .bind(chrono::Utc::now().timestamp())
        .execute(&state.pool)
        .await;

        let average: f64 =
            sqlx::query_scalar("SELECT COALESCE(AVG(rating), 0) FROM ratings WHERE map_md5 = ?")
                .bind(&map.md5)
                .fetch_one(&state.pool)
                .await
                .unwrap_or(0.0);
        return text(format!("alreadyvoted\n{average:.1}"));
    }

    if existing.is_none() {
        return text("ok");
    }

    let average: f64 =
        sqlx::query_scalar("SELECT COALESCE(AVG(rating), 0) FROM ratings WHERE map_md5 = ?")
            .bind(&map.md5)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0.0);
    text(format!("alreadyvoted\n{average:.1}"))
}

// ---------------------------------------------------------------------------
// Comments
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
pub struct CommentForm {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub p: String,
    #[serde(default)]
    pub b: i64,
    #[serde(default)]
    pub s: i64,
    #[serde(default)]
    pub r: i64,
    #[serde(default)]
    pub m: i64,
    #[serde(default)]
    pub a: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub f: Option<String>,
    #[serde(default)]
    pub starttime: Option<i64>,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
#[allow(dead_code)]
struct CommentRow {
    pub userid: i64,
    pub target: String,
    pub time: i64,
    pub comment: String,
    pub colour: String,
    pub priv_flag: i64,
}

pub async fn comment(
    State(state): State<Arc<AppState>>,
    axum::extract::Form(form): axum::extract::Form<CommentForm>,
) -> Response {
    let Some(user) = authenticate(&state, &form.u, &form.p).await else {
        return unauthorized();
    };

    let map_md5 = if form.b > 0 {
        sqlx::query_scalar::<_, String>("SELECT md5 FROM maps WHERE id = ? LIMIT 1")
            .bind(form.b)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    } else {
        String::new()
    };

    if form.a == "get" {
        let comments = sqlx::query_as::<_, CommentRow>(
            "SELECT c.userid, c.target, c.time, c.comment, c.colour, u.priv AS priv_flag \
             FROM comments c JOIN users u ON u.id = c.userid \
             WHERE (c.target = 'map' AND c.map_md5 = ?) \
                OR (c.target = 'song' AND c.set_id = ?) \
                OR (c.target = 'replay' AND c.score_id = ?) \
             ORDER BY c.time",
        )
        .bind(&map_md5)
        .bind(form.s)
        .bind(form.r)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();

        let lines = comments
            .iter()
            .map(|row| {
                let mut fmt = String::new();
                if row.priv_flag & 2 != 0 {
                    fmt.push_str("bat");
                }
                if !row.colour.is_empty() {
                    fmt.push('|');
                    fmt.push_str(&row.colour);
                }
                format!("{}\t{}\t{}\t{}", row.time, row.target, fmt, row.comment)
            })
            .collect::<Vec<_>>();

        return text(lines.join("\n"));
    }

    let target = form.target.unwrap_or_else(|| "map".to_string());
    let comment = form.comment.unwrap_or_default();
    if comment.trim().is_empty() {
        return empty();
    }
    let time = form.starttime.unwrap_or(0);

    let _ = sqlx::query(
        "INSERT INTO comments (userid, target, map_md5, map_id, set_id, score_id, time, comment, colour) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(user.id)
    .bind(&target)
    .bind(&map_md5)
    .bind(form.b)
    .bind(form.s)
    .bind(form.r)
    .bind(time)
    .bind(comment)
    .bind(form.f.unwrap_or_default())
    .execute(&state.pool)
    .await;

    empty()
}

// ---------------------------------------------------------------------------
// Misc endpoints
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
pub struct MarkReadQuery {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub h: String,
    #[serde(default)]
    pub channel: String,
}

pub async fn mark_as_read(
    State(state): State<Arc<AppState>>,
    Query(query): Query<MarkReadQuery>,
) -> Response {
    if authenticate(&state, &query.u, &query.h).await.is_none() {
        return unauthorized();
    }
    empty()
}

pub async fn seasonal() -> Json<Vec<String>> {
    Json(Vec::new())
}

pub async fn bancho_connect() -> Response {
    empty()
}

pub async fn check_updates() -> Response {
    empty()
}

pub async fn peppy() -> &'static str {
    "This user's ID is usually peppy's (when on bancho), and is blocked from being messaged by the osu! client."
}

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
pub struct ScreenshotForm {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub p: String,
    #[serde(default)]
    pub v: i64,
}

pub async fn screenshot(State(state): State<Arc<AppState>>, mut multipart: Multipart) -> Response {
    let mut form = ScreenshotForm::default();
    let mut data: Option<Vec<u8>> = None;

    loop {
        let Ok(Some(field)) = multipart.next_field().await else {
            break;
        };
        let name = field.name().map(str::to_string).unwrap_or_default();
        if name == "ss" {
            if let Ok(bytes) = field.bytes().await {
                data = Some(bytes.to_vec());
            }
        } else if let Ok(value) = field.text().await {
            match name.as_str() {
                "u" => form.u = value,
                "p" => form.p = value,
                "v" => form.v = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }

    if authenticate(&state, &form.u, &form.p).await.is_none() {
        return unauthorized();
    }

    let Some(data) = data else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if data.len() > 8 * 1024 * 1024 {
        return (StatusCode::BAD_REQUEST, "Screenshot file too large.").into_response();
    }

    let extension = if data.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        "png"
    } else if data.starts_with(&[0xff, 0xd8]) {
        "jpg"
    } else {
        return (StatusCode::BAD_REQUEST, "Invalid file type").into_response();
    };

    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let id: String = (0..8)
        .map(|_| alphabet[rand::random::<u32>() as usize % alphabet.len()] as char)
        .collect();

    let dir = state.config.data_dir.join("screenshots");
    if std::fs::create_dir_all(&dir).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let path = dir.join(format!("{id}.{extension}"));
    if std::fs::write(&path, &data).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    text(format!(
        "{}/ss/{}.{}",
        state.config.base_url(),
        id,
        extension
    ))
}

pub async fn get_screenshot(
    State(state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Response {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return not_found();
    }
    let path = state.config.data_dir.join("screenshots").join(&filename);
    let Ok(data) = std::fs::read(&path) else {
        return not_found();
    };
    let content_type = if filename.ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    file_response(data, content_type, None)
}

pub async fn get_avatar(State(state): State<Arc<AppState>>, Path(user_id): Path<i64>) -> Response {
    if user_id <= 0 {
        return not_found();
    }
    let directory = state.config.data_dir.join("avatars");
    for (extension, content_type) in [("png", "image/png"), ("jpg", "image/jpeg")] {
        let path = directory.join(format!("{user_id}.{extension}"));
        if let Ok(data) = std::fs::read(path) {
            return file_response(data, content_type, None);
        }
    }
    not_found()
}

fn send_osz_chunk(sender: &mut Option<mpsc::Sender<Result<Bytes, io::Error>>>, bytes: &[u8]) {
    if let Some(channel) = sender {
        if channel
            .blocking_send(Ok(Bytes::copy_from_slice(bytes)))
            .is_err()
        {
            *sender = None;
        }
    }
}

fn send_osz_error(
    sender: &mut Option<mpsc::Sender<Result<Bytes, io::Error>>>,
    message: impl Into<String>,
) {
    if let Some(channel) = sender.take() {
        let _ = channel.blocking_send(Err(io::Error::other(message.into())));
    }
}

fn osz_stream_response(
    bytes: Vec<u8>,
    state: Arc<AppState>,
    set: crate::osu_api::OnlineSet,
) -> Response {
    const CHUNK_SIZE: usize = 64 * 1024;
    let content_length = bytes.len();
    let (sender, receiver) = mpsc::channel::<Result<Bytes, io::Error>>(8);
    let pool = state.pool.clone();
    let config = state.config.clone();
    let set_id = set.id;
    let status = crate::osu_api::status_code(&set.status);
    let runtime = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let mut sender = Some(sender);
        if bytes.get(..4) != Some(b"PK\x03\x04") {
            tracing::warn!(set_id, "osu! download endpoint returned a non-OSZ response");
            send_osz_error(&mut sender, "osu! did not return a valid .osz archive.");
            return;
        }
        for chunk in bytes.chunks(CHUNK_SIZE) {
            send_osz_chunk(&mut sender, chunk);
            if sender.is_none() {
                return;
            }
        }

        drop(sender);
        let archive = Bytes::from(bytes);
        runtime.spawn(async move {
            if let Err(error) =
                beatmaps::import_osz_bytes(&pool, &config, set_id, status, archive).await
            {
                tracing::warn!(set_id, %error, "failed to cache downloaded beatmapset maps");
            }
        });
    });

    let mut response = Body::from_stream(ReceiverStream::new(receiver)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(value) = HeaderValue::from_str(&content_length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    let filename =
        format!("{} {} - {}.osz", set.id, set.artist, set.title).replace(['"', '\r', '\n'], "");
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

pub async fn get_osz(State(state): State<Arc<AppState>>, Path(set_id): Path<String>) -> Response {
    let no_video = set_id.ends_with(['n', 'N']);
    let set_id = set_id.trim_end_matches(['n', 'N']);
    let Ok(set_id) = set_id.parse::<i64>() else {
        return not_found();
    };

    let remote_set = if let Some(set) = crate::osu_api::cached_search_set(set_id) {
        Some(set)
    } else if crate::osu_api::is_configured() {
        tokio::task::spawn_blocking(move || crate::osu_api::get_set(set_id))
            .await
            .ok()
            .and_then(|result| result.ok())
    } else {
        None
    };

    if let Some(set) = remote_set {
        let download_id = set.id;
        let archive = match tokio::task::spawn_blocking(move || {
            crate::osu_api::open_download(download_id, no_video)
        })
        .await
        {
            Ok(Ok(archive)) => archive,
            Ok(Err(error)) => {
                tracing::warn!(set_id, %error, "beatmap mirror download failed");
                return (
                    StatusCode::BAD_GATEWAY,
                    "Failed to download the beatmapset from available mirrors.",
                )
                    .into_response();
            }
            Err(error) => {
                tracing::warn!(set_id, %error, "beatmap mirror download worker failed");
                return StatusCode::BAD_GATEWAY.into_response();
            }
        };
        return osz_stream_response(archive, state, set);
    }

    let maps = sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE set_id = ? ORDER BY id")
        .bind(set_id)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    if maps.is_empty() {
        return not_found();
    }

    let files = maps
        .iter()
        .map(|map| (map.md5.clone(), map.filename.clone()))
        .collect::<Vec<_>>();
    let Some(archive) = beatmaps::build_osz(&state.config, &files) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let first = &maps[0];
    let filename = format!("{} {} - {}.osz", set_id, first.artist, first.title);
    file_response(archive, "application/octet-stream", Some(filename))
}

pub async fn get_updated_map(
    State(state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Response {
    let md5: Option<String> =
        sqlx::query_scalar("SELECT md5 FROM maps WHERE filename = ? ORDER BY id LIMIT 1")
            .bind(&filename)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();

    let Some(md5) = md5 else {
        return not_found();
    };
    let path = beatmaps::osu_file_path(&state.config, &md5);
    let Ok(data) = std::fs::read(path) else {
        return not_found();
    };
    file_response(data, "text/plain; charset=utf-8", None)
}

pub async fn difficulty_rating(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Json<serde_json::Value> {
    let text = String::from_utf8_lossy(&body);
    let mut map_id = None;
    let mut md5 = None;
    for pair in text.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        match key {
            "b" => map_id = value.parse::<i64>().ok(),
            "c" => md5 = Some(value.to_string()),
            _ => {}
        }
    }

    let map = if let Some(id) = map_id {
        sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE id = ? LIMIT 1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten()
    } else if let Some(md5) = md5 {
        sqlx::query_as::<_, Beatmap>("SELECT * FROM maps WHERE md5 = ? LIMIT 1")
            .bind(md5)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let mut stars = 0.0;
    if let Some(map) = map {
        let path = beatmaps::osu_file_path(&state.config, &map.md5);
        if let Some(value) = pp::stars(&path, 0) {
            stars = value;
        }
    }

    Json(serde_json::json!({ "rating": stars }))
}
