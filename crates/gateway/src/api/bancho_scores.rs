//! Legacy leaderboards for the official Bancho profile.
//!
//! osu!stable always requests the friends, country and selected-mods tabs, but
//! Bancho answers with an empty score list for accounts without a supporter
//! tag. The gateway answers those three tabs from the public osu! API and
//! renders the same legacy `osu-osz2-getscores.php` format the local server
//! uses. The global tab is still proxied to Bancho untouched.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::watch;

use crate::osu_api::{self, ApiBeatmap, ApiScore, ApiUser};
use crate::osu_api_queue::{Selection, Work, CONCURRENCY};

const SCORE_CACHE_TTL: Duration = Duration::from_secs(60);
const FRIENDS_CACHE_TTL: Duration = Duration::from_secs(1800);
const USER_CACHE_TTL: Duration = Duration::from_secs(3600);
const PLAYER_SCORE_TTL: Duration = Duration::from_secs(180);
const MISSING_SCORE_TTL: Duration = Duration::from_secs(300);
const MAP_TTL: Duration = Duration::from_secs(300);
const RANKING_TTL: Duration = Duration::from_secs(600);
const CACHE_CAPACITY: usize = 4096;
/// How many players from the country's performance ranking are checked for a
/// score. The public API only returns the global top 100, which is often too
/// sparse for smaller countries, so the country's strongest players fill in.
const COUNTRY_PLAYERS: usize = 16;

type ScoreCache = HashMap<String, (Instant, String)>;
type FriendsCache = HashMap<String, (Instant, Vec<i64>)>;
type UserCache = HashMap<String, (Instant, ApiUser)>;

static SCORE_CACHE: OnceLock<Mutex<ScoreCache>> = OnceLock::new();
static FRIENDS: OnceLock<Mutex<FriendsCache>> = OnceLock::new();
static USERS: OnceLock<Mutex<UserCache>> = OnceLock::new();

pub(super) type Cache<K, V> = Mutex<HashMap<K, (Instant, V)>>;
type PlayerScoreKey = (i64, i64, i64, Option<i64>);
type MapKey = (String, i64);
static PLAYER_SCORES: OnceLock<Cache<PlayerScoreKey, Option<ApiScore>>> = OnceLock::new();
static MAPS: OnceLock<Cache<MapKey, ApiBeatmap>> = OnceLock::new();
static COUNTRY_RANKINGS: OnceLock<Cache<(i64, String), Vec<i64>>> = OnceLock::new();
static LEADERS: OnceLock<Cache<(i64, i64, usize), Vec<ApiScore>>> = OnceLock::new();

type Flight = watch::Receiver<Option<Arc<Result<(String, bool), String>>>>;
static FLIGHTS: OnceLock<Mutex<HashMap<String, (Arc<Selection>, Flight)>>> = OnceLock::new();
static VIEWS: OnceLock<Mutex<HashMap<(String, String), (View, Arc<Selection>)>>> = OnceLock::new();

#[derive(PartialEq, Eq)]
struct View {
    map: MapKey,
    mode: i64,
    leaderboard: i64,
    mods: i64,
}

pub fn observe_view(profile: &str, query: &str) -> Arc<Selection> {
    let params = parse_query(query);
    let user = params
        .get("us")
        .map(|name| name.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let map = map_key(
        params.get("c").map(String::as_str).unwrap_or_default(),
        number(&params, "i"),
    );
    if user.is_empty() || (map.0.is_empty() && map.1 <= 0) {
        return Arc::default();
    }
    let leaderboard = number(&params, "v");
    let view = View {
        map,
        mode: number(&params, "m").clamp(0, 3),
        leaderboard,
        mods: if leaderboard == 2 {
            number(&params, "mods")
        } else {
            0
        },
    };
    let mut views = VIEWS.get_or_init(Mutex::default).lock().unwrap();
    let key = (profile.to_ascii_lowercase(), user);
    if let Some((previous, selection)) = views.get(&key) {
        if *previous == view {
            return selection.clone();
        }
        selection.cancel();
    }
    let selection = Arc::default();
    views.insert(key, (view, Arc::clone(&selection)));
    selection
}

fn number(params: &HashMap<String, String>, key: &str) -> i64 {
    params
        .get(key)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn map_key(checksum: &str, fallback_id: i64) -> MapKey {
    let checksum = checksum.trim().to_ascii_lowercase();
    let id = if checksum.is_empty() { fallback_id } else { 0 };
    (checksum, id)
}

pub(super) fn cache_get<K: Eq + Hash, V: Clone>(cache: &Cache<K, V>, key: &K) -> Option<V> {
    let mut cache = cache.lock().unwrap();
    let (until, value) = cache.get(key)?;
    if Instant::now() < *until {
        return Some(value.clone());
    }
    cache.remove(key);
    None
}

pub(super) fn cache_put<K: Eq + Hash, V>(cache: &Cache<K, V>, key: K, value: V, ttl: Duration) {
    let mut cache = cache.lock().unwrap();
    let now = Instant::now();
    if cache.len() >= CACHE_CAPACITY {
        cache.retain(|_, (until, _)| now < *until);
        if cache.len() >= CACHE_CAPACITY {
            return;
        }
    }
    cache.insert(key, (now + ttl, value));
}

#[cfg(test)]
mod loading_tests {
    use super::*;

    #[test]
    fn duplicate_selection_shares_work_but_a_new_tab_cancels_it() {
        let first = observe_view("loading-test", "us=player&i=1&v=3&m=0");
        let repeat = observe_view("loading-test", "us=PLAYER&i=1&v=3&m=0&mods=64");
        assert!(Arc::ptr_eq(&first, &repeat));
        let new_tab = observe_view("loading-test", "us=player&i=1&v=4&m=0");
        assert!(first.cancelled());
        assert!(!new_tab.cancelled());
        let other_profile = observe_view("loading-test-other", "us=player&i=2&v=4&m=0");
        assert!(!new_tab.cancelled());
        assert!(!other_profile.cancelled());
    }

    #[test]
    fn cached_absence_is_distinct_from_a_miss_and_expires() {
        let cache = Mutex::new(HashMap::new());
        cache_put(&cache, 1, None::<ApiScore>, MISSING_SCORE_TTL);
        cache_put(&cache, 2, None::<ApiScore>, Duration::ZERO);
        assert!(matches!(cache_get(&cache, &1), Some(None)));
        assert!(cache_get(&cache, &2).is_none());
        assert!(cache_get(&cache, &3).is_none());
    }
}
#[derive(Clone, Debug)]
pub struct SelectedMap {
    /// osu!stable's `i` query parameter is the beatmapset ID.
    pub set_id: i64,
    /// The checksum identifies the selected difficulty within that set.
    pub checksum: String,
    pub mods: u32,
    pub mode: Option<i64>,
}

static LAST_LEADERBOARD_MAP: OnceLock<Mutex<HashMap<String, SelectedMap>>> = OnceLock::new();

/// The client refreshes this endpoint whenever a leaderboard tab/map is selected.
/// Keep its latest map and mod selection for the local !pp chat command.
pub fn remember_selected_map(domain: &str, query: &str) {
    let params = parse_query(query);
    if let Some(map) = selected_map_from_query(&params) {
        if let Ok(mut selected) = LAST_LEADERBOARD_MAP.get_or_init(Mutex::default).lock() {
            selected.insert(domain.to_ascii_lowercase(), map);
        }
    }
}

pub(super) fn selected_map_from_query(params: &HashMap<String, String>) -> Option<SelectedMap> {
    let set_id = params
        .get("i")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or_default();
    let checksum = params
        .get("c")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
    Some(SelectedMap {
        set_id,
        checksum,
        mods: params
            .get("mods")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        mode: params
            .get("m")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|mode| (0..=3).contains(mode)),
    })
}

pub fn selected_map(domain: &str) -> Option<SelectedMap> {
    LAST_LEADERBOARD_MAP
        .get_or_init(Mutex::default)
        .lock()
        .ok()?
        .get(&domain.to_ascii_lowercase())
        .cloned()
}

fn score_cache() -> &'static Mutex<ScoreCache> {
    SCORE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn friends_cache() -> &'static Mutex<FriendsCache> {
    FRIENDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn user_cache() -> &'static Mutex<UserCache> {
    USERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Called for every proxied `/web/osu-getfriends.php` response. Bancho sends
/// the friend user IDs one per line; keeping them lets the gateway build the
/// friends leaderboard without asking the player for anything.
pub fn remember_friends(username: &str, body: &str) {
    let key = username.trim().to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    let ids = parse_friend_ids(body);
    if ids.is_empty() && !body.trim().is_empty() {
        // A login/error page is not a friend list; keep the previous copy.
        return;
    }
    if let Ok(mut cache) = friends_cache().lock() {
        let now = Instant::now();
        cache.retain(|_, (stored_at, _)| now.duration_since(*stored_at) < FRIENDS_CACHE_TTL);
        cache.insert(key, (now, ids));
    }
}

fn parse_friend_ids(body: &str) -> Vec<i64> {
    body.split(|character: char| {
        character == '\n' || character == '\r' || character == ',' || character.is_whitespace()
    })
    .filter_map(|value| value.trim().parse::<i64>().ok())
    .filter(|id| *id > 0)
    .collect()
}

fn cached_friends(username: &str) -> Option<Vec<i64>> {
    let key = username.trim().to_ascii_lowercase();
    let cache = friends_cache().lock().ok()?;
    let (stored_at, ids) = cache.get(&key)?;
    (stored_at.elapsed() < FRIENDS_CACHE_TTL).then(|| ids.clone())
}

fn friends_for(username: &str, password_hash: &str, work: &Work<'_>) -> Option<Vec<i64>> {
    if let Some(ids) = cached_friends(username) {
        return Some(ids);
    }
    if password_hash.is_empty() || work.check().is_err() {
        return None;
    }
    let url = format!(
        "https://osu.ppy.sh/web/osu-getfriends.php?u={}&h={}",
        osu_api::encode_query(username),
        osu_api::encode_query(password_hash)
    );
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(10))
            .build()
    });
    let Ok(response) = agent
        .get(&url)
        .set("User-Agent", "osu!")
        .set("Accept-Encoding", "identity")
        .timeout(work.timeout())
        .call()
    else {
        return None;
    };
    let body = response.into_string().ok()?;
    remember_friends(username, &body);
    cached_friends(username)
}

fn cached_score(key: &str) -> Option<String> {
    let mut cache = score_cache().lock().ok()?;
    let now = Instant::now();
    cache.retain(|_, (stored_at, _)| now.duration_since(*stored_at) < SCORE_CACHE_TTL);
    cache.get(key).map(|(_, body)| body.clone())
}

fn store_score(key: String, body: String) {
    if let Ok(mut cache) = score_cache().lock() {
        let now = Instant::now();
        cache.retain(|_, (stored_at, _)| now.duration_since(*stored_at) < SCORE_CACHE_TTL);
        cache.insert(key, (now, body));
    }
}

fn cached_user(key: &str) -> Option<ApiUser> {
    let mut cache = user_cache().lock().ok()?;
    let now = Instant::now();
    cache.retain(|_, (stored_at, _)| now.duration_since(*stored_at) < USER_CACHE_TTL);
    cache.get(key).map(|(_, user)| user.clone())
}

fn user_info(username: &str, mode: i64, work: &Work<'_>) -> Result<ApiUser, String> {
    let key = format!("{}|{mode}", username.trim().to_ascii_lowercase());
    if let Some(user) = cached_user(&key) {
        return Ok(user);
    }
    let user = osu_api::user(username, mode, work).map_err(|error| error.to_string())?;
    if let Ok(mut cache) = user_cache().lock() {
        cache.insert(key, (Instant::now(), user.clone()));
    }
    Ok(user)
}

/// Replaces the authenticated player's name in the legacy score rows only.
/// The presence packet is intentionally untouched because osu!stable may copy
/// that name back into its auto-login configuration.
pub fn localize_score_names(body: &mut Vec<u8>, user_id: Option<i32>, nickname: &str) {
    let Some(user_id) = user_id else { return };
    let nickname = nickname
        .trim()
        .chars()
        .filter(|character| *character != '|' && !character.is_control())
        .take(32)
        .collect::<String>();
    if nickname.is_empty() {
        return;
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return;
    };
    let mut localized = String::with_capacity(text.len() + nickname.len());
    for line in text.split_inclusive('\n') {
        let ending = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let record = &line[..line.len() - ending.len()];
        let mut fields = record.split('|').collect::<Vec<_>>();
        if fields.len() > 12 && fields[12].parse::<i32>().ok() == Some(user_id) {
            fields[1] = &nickname;
            localized.push_str(&fields.join("|"));
        } else {
            localized.push_str(record);
        }
        localized.push_str(ending);
    }
    *body = localized.into_bytes();
}

/// Builds a global leaderboard from the public API when the upstream game's
/// legacy scores endpoint rejects a first-login/session request.
pub async fn global_fallback(query: &str) -> Option<Response> {
    let params = parse_query(query);
    if params.get("v").and_then(|value| value.parse::<i64>().ok()) != Some(1)
        || !osu_api::is_configured()
    {
        return None;
    }
    let checksum = params.get("c").cloned().unwrap_or_default();
    let beatmap_id = params
        .get("i")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    if checksum.is_empty() && beatmap_id <= 0 {
        return None;
    }
    let mode = params
        .get("m")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, 3);
    let key = format!("global|{checksum}|{beatmap_id}|{mode}");
    if let Some(body) = cached_score(&key) {
        return Some(text(body));
    }
    let body = match tokio::task::spawn_blocking(move || build_global(&checksum, beatmap_id, mode))
        .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(error)) => {
            tracing::warn!(beatmap = beatmap_id, mode, %error, "global leaderboard fallback failed");
            return None;
        }
        Err(error) => {
            tracing::warn!(beatmap = beatmap_id, %error, "global leaderboard fallback worker failed");
            return None;
        }
    };
    store_score(key, body.clone());
    Some(text(body))
}

fn build_global(checksum: &str, beatmap_id: i64, mode: i64) -> Result<String, String> {
    let work = Work::new(None);
    let map = map_info(&map_key(checksum, beatmap_id), &work)?;
    if osu_api::status_code(&map.status) < 2 {
        return Err("beatmap is not ranked".into());
    }
    let mut scores = global_scores(map.id, mode, 50, &work)?;
    scores.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.pp.total_cmp(&left.pp))
    });
    scores.truncate(50);
    Ok(render(&map, &scores, None))
}

/// Serve supported legacy tabs from the public API, with an upstream fallback.
pub async fn handle(profile: &str, query: &str, selection: Arc<Selection>) -> Option<Response> {
    let params = parse_query(query);
    let leaderboard = number(&params, "v");
    if !(2..=4).contains(&leaderboard) {
        return None;
    }
    if !osu_api::is_configured() {
        tracing::info!(target: "osu_st_leaderboard_timing", leaderboard, result = "no_oauth", "leaderboard timing");
        return None;
    }
    let username = params.get("us")?.trim().to_owned();
    if username.is_empty() {
        return None;
    }
    let password_hash = params.get("ha").cloned().unwrap_or_default();
    let requested = number(&params, "i");
    let map = map_key(
        params.get("c").map(String::as_str).unwrap_or_default(),
        requested,
    );
    let mode = number(&params, "m").clamp(0, 3);
    let mods = if leaderboard == 2 {
        number(&params, "mods")
    } else {
        0
    };
    let key = format!(
        "{profile}|{}|{}|{}|{mode}|{leaderboard}|{mods}",
        username.to_ascii_lowercase(),
        map.0,
        map.1
    );
    if selection.cancelled() {
        return Some(StatusCode::NO_CONTENT.into_response());
    }

    let current = selection.clone();
    let mut flight = {
        let flights = FLIGHTS.get_or_init(Mutex::default);
        let mut active = flights.lock().unwrap();
        if let Some(body) = cached_score(&key) {
            tracing::info!(
                target: "osu_st_leaderboard_timing",
                leaderboard,
                mode,
                requested,
                result = "cache_hit",
                "leaderboard timing"
            );
            return Some(leaderboard_text(body, leaderboard == 4));
        }
        if let Some((_, receiver)) = active
            .get(&key)
            .filter(|(old, _)| Arc::ptr_eq(old, &current))
        {
            receiver.clone()
        } else {
            let (sender, receiver) = watch::channel(None);
            active.insert(key.clone(), (current.clone(), receiver.clone()));
            tokio::spawn(async move {
                let worker_selection = current.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let started = Instant::now();
                    let work = Work::new(Some(&worker_selection));
                    let result = build(
                        &username,
                        &password_hash,
                        &map,
                        mode,
                        leaderboard,
                        mods,
                        &work,
                    );
                    let (score_cache_hits, missing_score_cache_hits) = work.score_hits();
                    tracing::info!(
                        target: "osu_st_leaderboard_timing",
                        leaderboard,
                        mode,
                        requested,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        upstream_requests = work.sent(),
                        queue_ms = work.queue_ms(),
                        score_cache_hits,
                        missing_score_cache_hits,
                        complete = result.as_ref().is_ok_and(|(_, complete)| *complete),
                        "leaderboard timing"
                    );
                    result
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                let mut active = flights.lock().unwrap();
                let result = result.map(|(body, complete)| {
                    if complete && !current.cancelled() {
                        store_score(key.clone(), body.clone());
                    }
                    (body, complete)
                });
                sender.send_replace(Some(Arc::new(result)));
                if active
                    .get(&key)
                    .is_some_and(|(owner, _)| Arc::ptr_eq(owner, &current))
                {
                    active.remove(&key);
                }
            });
            receiver
        }
    };
    let result = loop {
        if let Some(result) = flight.borrow_and_update().clone() {
            break result;
        }
        tokio::select! {
            _ = selection.superseded() => return Some(StatusCode::NO_CONTENT.into_response()),
            changed = flight.changed() => if changed.is_err() { return None; },
        }
    };
    if selection.cancelled() {
        return Some(StatusCode::NO_CONTENT.into_response());
    }
    match result.as_ref() {
        Ok((body, complete)) => Some(leaderboard_text(
            body.clone(),
            !complete || leaderboard == 4,
        )),
        Err(error) => {
            tracing::warn!(leaderboard, mode, beatmap = requested, %error, "could not build Bancho leaderboard");
            None
        }
    }
}

fn map_info(key: &MapKey, work: &Work<'_>) -> Result<ApiBeatmap, String> {
    let cache = MAPS.get_or_init(Mutex::default);
    if let Some(map) = cache_get(cache, key) {
        return Ok(map);
    }
    // Stable sends a set ID in i. A checksum identifies the exact difficulty.
    let map = if !key.0.is_empty() {
        osu_api::beatmap_info_by_checksum(&key.0, work)
    } else if key.1 > 0 {
        osu_api::beatmap_info(key.1, work)
    } else {
        return Err("beatmap is unknown".into());
    }
    .map_err(|error| error.to_string())?;
    cache_put(cache, key.clone(), map.clone(), MAP_TTL);
    Ok(map)
}

fn global_scores(
    beatmap: i64,
    mode: i64,
    limit: usize,
    work: &Work<'_>,
) -> Result<Vec<ApiScore>, String> {
    let cache = LEADERS.get_or_init(Mutex::default);
    let key = (beatmap, mode, limit);
    if let Some(scores) = cache_get(cache, &key) {
        return Ok(scores);
    }
    let scores = osu_api::beatmap_scores(beatmap, mode, &[], limit, work)
        .map_err(|error| error.to_string())?;
    cache_put(cache, key, scores.clone(), SCORE_CACHE_TTL);
    Ok(scores)
}

fn player_score(
    beatmap: i64,
    player: i64,
    mode: i64,
    mods: Option<i64>,
    work: &Work<'_>,
) -> anyhow::Result<Option<ApiScore>> {
    let key = (beatmap, player, mode, mods);
    let cache = PLAYER_SCORES.get_or_init(Mutex::default);
    if let Some(score) = cache_get(cache, &key) {
        work.record_score_hit(score.is_some());
        return Ok(score);
    }
    let filter = mods.map(leaderboard_mods).unwrap_or_default();
    let score = osu_api::user_score(beatmap, player, mode, &filter, work)?;
    let ttl = if score.is_some() {
        PLAYER_SCORE_TTL
    } else {
        MISSING_SCORE_TTL
    };
    cache_put(cache, key, score.clone(), ttl);
    Ok(score)
}

fn leaderboard_mods(mask: i64) -> Vec<String> {
    let mut mods = osu_api::mods_from_mask(mask);
    if mods.is_empty() {
        mods.push("NM".to_owned());
    }
    mods
}

fn build(
    username: &str,
    password_hash: &str,
    map: &MapKey,
    mode: i64,
    leaderboard: i64,
    mods: i64,
    work: &Work<'_>,
) -> Result<(String, bool), String> {
    let map = map_info(map, work)?;
    if osu_api::status_code(&map.status) < 2 {
        return Err("beatmap is not ranked".into());
    }
    let user = user_info(username, mode, work)?;
    let mut rows = match leaderboard {
        2 => {
            let selected = leaderboard_mods(mods);
            let scores = osu_api::beatmap_scores(map.id, mode, &selected, 50, work)
                .map_err(|error| error.to_string())?;
            Rows {
                scores,
                complete: true,
            }
        }
        3 => {
            let friends =
                friends_for(username, password_hash, work).ok_or("friend list is unavailable")?;
            let mut ids = HashSet::from([user.id]);
            ids.extend(friends);
            let cache = LEADERS.get_or_init(Mutex::default);
            let known = cache_get(cache, &(map.id, mode, 100))
                .or_else(|| cache_get(cache, &(map.id, mode, 50)))
                .unwrap_or_default();
            let known: Vec<_> = known
                .into_iter()
                .filter(|score| ids.remove(&score.user_id))
                .collect();
            let mut remaining: Vec<_> = ids.into_iter().collect();
            remaining.sort_unstable_by_key(|&id| (id != user.id, id));
            let mut rows = parallel_user_scores(map.id, mode, &remaining, work);
            rows.scores.extend(known);
            rows
        }
        4 => country_scores(&map, mode, &user, work)?,
        _ => return Err("unsupported leaderboard".into()),
    };
    rows.scores.sort_by(|left, right| {
        right.score.cmp(&left.score).then_with(|| right.pp.total_cmp(&left.pp))
    });
    let listed_personal = rows.scores.iter().enumerate().find(|(_, score)| score.user_id == user.id);
    let personal = if leaderboard == 3 {
        rows.scores
            .iter()
            .find(|score| score.user_id == user.id)
            .cloned()
    } else if let Some((index, score)) = listed_personal.filter(|_| leaderboard == 2) {
        let mut score = score.clone();
        score.position = Some(index as i64 + 1);
        Some(score)
    } else {
        let mods = (leaderboard == 2).then_some(mods);
        match player_score(map.id, user.id, mode, mods, work) {
            Ok(score) => score,
            Err(error) => {
                tracing::debug!(%error, "personal leaderboard score unavailable");
                rows.complete = false;
                None
            }
        }
    };
    if rows.scores.is_empty() && personal.is_none() && !rows.complete {
        return Err("no leaderboard data could be loaded".into());
    }
    rows.scores.truncate(50);
    Ok((render(&map, &rows.scores, personal.as_ref()), rows.complete))
}

struct Rows {
    scores: Vec<ApiScore>,
    complete: bool,
}

fn country_scores(
    map: &ApiBeatmap,
    mode: i64,
    user: &ApiUser,
    work: &Work<'_>,
) -> Result<Rows, String> {
    if user.country_code.trim().is_empty() {
        return Err("player country is unknown".into());
    }
    let global = global_scores(map.id, mode, 100, work)?;
    let global_ids: HashSet<_> = global.iter().map(|score| score.user_id).collect();
    let mut scores: Vec<_> = global
        .into_iter()
        .filter(|score| score.country_code.eq_ignore_ascii_case(&user.country_code))
        .collect();
    let cache = COUNTRY_RANKINGS.get_or_init(Mutex::default);
    let key = (mode, user.country_code.to_ascii_uppercase());
    let ranking = match cache_get(cache, &key) {
        Some(ranking) => ranking,
        None => {
            let ranking = match osu_api::country_ranking(mode, &key.1, 1, work) {
                Ok(ranking) => ranking,
                Err(error) => {
                    tracing::debug!(%error, "country ranking unavailable");
                    return Ok(Rows {
                        scores,
                        complete: false,
                    });
                }
            };
            cache_put(cache, key, ranking.clone(), RANKING_TTL);
            ranking
        }
    };
    let mut seen = global_ids;
    let candidates = ranking
        .into_iter()
        .filter(|id| seen.insert(*id))
        .take(COUNTRY_PLAYERS)
        .collect::<Vec<_>>();
    let rows = parallel_user_scores(map.id, mode, &candidates, work);
    scores.extend(rows.scores);
    Ok(Rows {
        scores,
        complete: rows.complete,
    })
}

fn parallel_user_scores(beatmap_id: i64, mode: i64, ids: &[i64], work: &Work<'_>) -> Rows {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let failures = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..CONCURRENCY.min(ids.len()) {
            scope.spawn(|| {
                while work.check().is_ok() {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&id) = ids.get(index) else {
                        break;
                    };
                    match player_score(beatmap_id, id, mode, None, work) {
                        Ok(Some(score)) => results.lock().unwrap().push(score),
                        Ok(None) => {}
                        Err(_) => {
                            failures.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });
    let failures = failures.into_inner();
    let checked = next.into_inner().min(ids.len());
    tracing::debug!(
        beatmap_id,
        mode,
        candidates = ids.len(),
        checked,
        failures,
        "checked leaderboard candidates"
    );
    Rows {
        scores: results.into_inner().unwrap(),
        complete: checked == ids.len() && failures == 0,
    }
}

fn render(map: &ApiBeatmap, scores: &[ApiScore], personal: Option<&ApiScore>) -> String {
    let status = osu_api::status_code(&map.status);
    let mut lines = vec![
        format!(
            "{}|false|{}|{}|{}|0|",
            status,
            map.id,
            map.set_id,
            scores.len()
        ),
        format!(
            "0\n{} - {} [{}]\n{:.1}",
            map.artist, map.title, map.version, map.rating
        ),
    ];
    match personal {
        Some(score) => lines.push(score_line(score, score.position.unwrap_or(1))),
        None => lines.push(String::new()),
    }
    for (index, score) in scores.iter().enumerate() {
        lines.push(score_line(score, index as i64 + 1));
    }
    lines.join("\n")
}

fn score_line(score: &ApiScore, rank: i64) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        score.id,
        score.username,
        score.score,
        score.max_combo,
        score.n50,
        score.n100,
        score.n300,
        score.nmiss,
        score.nkatu,
        score.ngeki,
        if score.perfect { 1 } else { 0 },
        score.mods,
        score.user_id,
        rank,
        score.ended_at,
        if score.has_replay { 1 } else { 0 }
    )
}

fn text(body: String) -> Response {
    (StatusCode::OK, body).into_response()
}

fn leaderboard_text(body: String, partial: bool) -> Response {
    let mut response = text(body);
    if partial {
        response.headers_mut().insert(
            "x-osu-st-leaderboard-coverage",
            HeaderValue::from_static("partial"),
        );
    }
    response
}

pub fn query_value(query: &str, key: &str) -> Option<String> {
    parse_query(query).remove(key)
}

pub(super) fn parse_query(query: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params
            .entry(decode_query(key))
            .or_insert_with(|| decode_query(value));
    }
    params
}

/// Build a leaderboard request without carrying over the original account
/// or any unrelated query parameters from the client.
pub(super) fn route_profile_query(
    params: &HashMap<String, String>,
    username: &str,
    password_md5: &str,
) -> String {
    const FIELDS: [&str; 10] = ["s", "vv", "v", "c", "f", "m", "i", "mods", "h", "a"];
    let fields = FIELDS
        .into_iter()
        .filter_map(|key| params.get(key).map(|value| (key, value.as_str())));
    [("us", username), ("ha", password_md5)]
        .into_iter()
        .chain(fields)
        .map(|(key, value)| format!("{key}={}", osu_api::encode_query(value)))
        .collect::<Vec<_>>()
        .join("&")
}

pub(super) fn encode_params(params: &HashMap<String, String>) -> String {
    params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                osu_api::encode_query(key),
                osu_api::encode_query(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn decode_query(value: &str) -> String {
    let mut bytes = Vec::with_capacity(value.len());
    let mut characters = value.bytes();
    while let Some(byte) = characters.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let high = characters.next().and_then(hex_value);
                let low = characters.next().and_then(hex_value);
                if let (Some(high), Some(low)) = (high, low) {
                    bytes.push((high << 4) | low);
                }
            }
            other => bytes.push(other),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|value| value as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switched_leaderboard_uses_only_target_login_and_beatmap_fields() {
        let params = parse_query("us=old&ha=old-hash&ha=another&f=A%2BB.osu&h=map-hash&v=2&token=old-token&unknown=unused");
        let routed = route_profile_query(&params, "New & User", "target-hash");
        assert_eq!(
            routed,
            "us=New%20%26%20User&ha=target-hash&v=2&f=A%2BB.osu&h=map-hash"
        );
    }

    #[test]
    fn parses_newline_separated_friend_ids() {
        assert_eq!(parse_friend_ids("12\n34\r\n56\n"), vec![12, 34, 56]);
        assert_eq!(parse_friend_ids(""), Vec::<i64>::new());
        assert_eq!(parse_friend_ids("<html>"), Vec::<i64>::new());
    }

    #[test]
    fn decodes_query_values() {
        let params = parse_query("us=Red+Faner&c=abc%2Fdef&v=4");
        assert_eq!(params.get("us").map(String::as_str), Some("Red Faner"));
        assert_eq!(params.get("c").map(String::as_str), Some("abc/def"));
        assert_eq!(params.get("v").map(String::as_str), Some("4"));
    }
}
