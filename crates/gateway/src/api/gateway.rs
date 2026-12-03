//! Local reverse proxy for the official osu! servers.
//!
//! Direct search/download requests are routed to the existing local handlers;
//! every other request is mapped to the upstream host from its server profile.
//! On the login response, only the local copy of the Bancho privilege
//! packet is adjusted so osu!stable exposes the Direct UI.

use std::collections::HashMap;
use std::io::Read;
use std::ops::Range;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use tower::ServiceExt;

mod chat;
mod fc_leaderboard;
mod managed;
mod mirror;
mod profile;
mod trainer;
mod update_diagnostics;
mod wire;

const BODY_LIMIT: usize = 256 * 1024 * 1024;
const UPSTREAM_BODY_LIMIT: usize = 256 * 1024 * 1024;

static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
static PROFILES: OnceLock<Vec<crate::config::GatewayProfile>> = OnceLock::new();

pub fn initialize_managed_gateway(count: usize) -> anyhow::Result<()> {
    managed::initialize(count)
}

pub async fn prepare_initial_profile() -> anyhow::Result<()> {
    if managed::route().is_some() && profiles().first().is_some_and(|profile| profile.is_local) {
        managed::local_runtime(0).await?;
    }
    Ok(())
}

pub async fn dispatch(mut request: Request, remote: Router) -> Response {
    if let Some((songs, map)) = fc_leaderboard::selected_map(&request) {
        request.headers_mut().insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        let response = dispatch_profile(request, remote).await;
        return fc_leaderboard::add_full_combo(response, songs, map).await;
    }
    dispatch_profile(request, remote).await
}

async fn dispatch_profile(request: Request, remote: Router) -> Response {
    let route = managed::route();
    if let Some((index, switched)) = route {
        if profiles()
            .get(index)
            .is_some_and(|profile| profile.is_local)
        {
            return local_forward(request, index, switched).await;
        }
    }
    if is_direct_request(&request) {
        let profile = request
            .headers()
            .get(header::HOST)
            .and_then(|host| host.to_str().ok())
            .and_then(|host| profile_for_host(host, route.map(|(index, _)| index)));
        if !profile.is_some_and(|profile| profile.osu_supporter) {
            return forward(request).await;
        }
    }
    remote.oneshot(request).await.unwrap()
}

fn is_direct_request(request: &Request) -> bool {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return false;
    }
    let path = request.uri().path();
    matches!(path, "/web/osu-search.php" | "/web/osu-search-set.php")
        || path.strip_prefix("/d/").is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

#[derive(Clone, Copy)]
pub(super) struct LocalScoreProfile(usize);

impl LocalScoreProfile {
    pub(super) fn score_token(self, password: &str) -> Option<HeaderValue> {
        managed::local_score_token(self.0, password)
    }

    pub(super) fn matches_alias(self, name: &str) -> bool {
        profiles().get(self.0).is_some_and(|profile| {
            let display = profile::effective(profile, current_user_id(profile));
            let alias = display.local_nickname.trim();
            !alias.is_empty() && alias.to_lowercase() == name.trim().to_lowercase()
        })
    }

    fn login(self, name: &str, password: &str) -> Option<(String, String)> {
        let profile = profiles().get(self.0)?;
        let display = profile::effective(profile, current_user_id(profile));
        managed::local_web_login(self.0, name, password, &display.local_nickname)
    }
}

async fn local_forward(request: Request, index: usize, switched: bool) -> Response {
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
    else {
        return gateway_error(StatusCode::BAD_REQUEST, "Missing Host header.");
    };
    let Some(profile) = profile_for_host(host, Some(index)) else {
        return gateway_error(StatusCode::NOT_FOUND, "Unknown osu! gateway host.");
    };
    let is_bancho = request.method() == Method::POST && request.uri().path() == "/";
    if is_bancho {
        return local_bancho(request, profile, index).await;
    }
    if !profile.osu_supporter && is_direct_request(&request) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let path = request.uri().path();
    // Pending requests from the previous profile must never write to this database.
    let writes_player_data = (request.method() == Method::POST
        && !matches!(path, "/web/osu-getbeatmapinfo.php" | "/difficulty-rating"))
        || path == "/web/osu-addfavourite.php";
    if switched && index != 0 && writes_player_data {
        return gateway_error(
            StatusCode::FORBIDDEN,
            "Start this profile from osu!ST to submit changes.",
        );
    }
    let score_request = request.method() == Method::GET && path == "/web/osu-osz2-getscores.php";
    let query = request.uri().query().map(str::to_owned);
    let Ok(runtime) = managed::local_runtime(index).await else {
        return gateway_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Local profile is unavailable.",
        );
    };
    let mut request = request;
    let score_profile = LocalScoreProfile(index);
    request.extensions_mut().insert(score_profile);
    if let Some(query) = &query {
        let (user_key, hash_key) = if score_request {
            ("us", "ha")
        } else {
            ("u", "h")
        };
        let mut values = crate::api::bancho_scores::parse_query(query);
        if let Some((user, hash)) = values.get(user_key).zip(values.get(hash_key)) {
            if let Some((user, hash)) = score_profile.login(user, hash) {
                values.insert(user_key.to_owned(), user);
                values.insert(hash_key.to_owned(), hash);
                let mut uri = request.uri().clone().into_parts();
                let path_and_query = format!(
                    "{}?{}",
                    request.uri().path(),
                    crate::api::bancho_scores::encode_params(&values)
                );
                if let Ok(path) = path_and_query.parse() {
                    uri.path_and_query = Some(path);
                    if let Ok(uri) = axum::http::Uri::from_parts(uri) {
                        *request.uri_mut() = uri;
                    }
                }
            }
        }
    }
    let response = runtime.router.clone().oneshot(request).await.unwrap();
    if score_request && response.status().is_success() {
        if let Some(query) = query {
            crate::api::bancho_scores::remember_selected_map(profile_key(profile), &query);
        }
        let display = profile::effective(profile, current_user_id(profile));
        return personalize_scores_response(
            response,
            current_user_id(profile),
            &display.local_nickname,
        )
        .await;
    }
    response
}

async fn local_bancho(
    request: Request,
    profile: &crate::config::GatewayProfile,
    index: usize,
) -> Response {
    let login = !request.headers().contains_key("osu-token");
    if !login && !managed::poll_authorized(request.headers()) {
        return gateway_error(StatusCode::UNAUTHORIZED, "Unknown osu! session.");
    }
    let (parts, body) = request.into_parts();
    let Ok(body) = to_bytes(body, BODY_LIMIT).await else {
        return gateway_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large.");
    };

    let mut replies = Vec::new();
    let forwarded = if login {
        if let Some(prepared) = managed::take_prepared(&body) {
            return prepared_response(prepared);
        }
        let Some(login_body) = managed::login_body(index, &body) else {
            return gateway_error(
                StatusCode::FORBIDDEN,
                "Open the selected profile through osu!ST.",
            );
        };
        login_body
    } else {
        let (mut forwarded, commands) = chat::process_local_messages(&body, profile);
        replies.extend(trainer::take_reply(profile_key(profile)));
        for command in commands {
            replies.extend(match command {
                chat::Command::Pp(command) => pp_chat_packet(profile_key(profile), command).await,
                chat::Command::Train(argument) => trainer::start(profile_key(profile), &argument),
                chat::Command::Profile(name) => managed::switch(&name, &parts.headers).await,
                chat::Command::Local(argument) => profile::local_command(
                    profile,
                    current_user_id(profile),
                    &argument,
                    &mut forwarded,
                ),
                chat::Command::Help => {
                    let mut help = chat::help_packets();
                    help.extend(chat::chat_packet(
                        "!status — показать или изменить статус выбранной сложности в Local.",
                    ));
                    help
                }
                chat::Command::Join => chat::join_channel(),
                chat::Command::Mirror(_) => {
                    chat::chat_packet("!mirror доступна в сетевой комнате.")
                }
                chat::Command::Unknown => Vec::new(),
            });
            if managed::contains_restart(&replies) {
                return (
                    [(header::CONTENT_TYPE, "application/octet-stream")],
                    replies,
                )
                    .into_response();
            }
        }
        if forwarded.is_empty() && !replies.is_empty() {
            return (
                [(header::CONTENT_TYPE, "application/octet-stream")],
                replies,
            )
                .into_response();
        }
        forwarded
    };

    let Ok(runtime) = managed::local_runtime(index).await else {
        return gateway_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Local profile is unavailable.",
        );
    };
    let headers = parts.headers.clone();
    let response = runtime
        .router
        .clone()
        .oneshot(Request::from_parts(parts, Body::from(forwarded)))
        .await
        .unwrap();
    let (mut parts, local_body) = response.into_parts();
    let Ok(mut packets) = to_bytes(local_body, BODY_LIMIT)
        .await
        .map(|body| body.to_vec())
    else {
        return gateway_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read the local response.",
        );
    };
    if login && managed::accepted_login(&packets) {
        if let Some(token) = parts.headers.get("cho-token") {
            managed::save_login(index, token.clone(), &body, &headers, &profile.domain);
        }
        clear_session_identity(profile);
        apply_login_profile(&mut packets, profile, None);
    }
    let user = current_user_id(profile);
    profile::remember(profile, user, &packets);
    profile::personalize(&mut packets, &profile::effective(profile, user), user);
    packets.extend(replies);
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(packets))
}

fn profile_key(profile: &crate::config::GatewayProfile) -> &str {
    if profile.id.is_empty() {
        &profile.domain
    } else {
        &profile.id
    }
}

#[derive(Clone, Default)]
struct AuthenticatedIdentity {
    user_id: i32,
    username: String,
}

/// Identity is scoped to the selected local server. It is established by a
/// successful Bancho login response; ordinary web query parameters can only
/// fill a missing username and cannot replace an authenticated identity.
static SESSION_IDENTITIES: OnceLock<Mutex<HashMap<String, AuthenticatedIdentity>>> =
    OnceLock::new();

fn agent() -> &'static ureq::Agent {
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(120))
            .timeout_write(Duration::from_secs(30))
            .redirects(0)
            .build()
    })
}

fn profiles() -> &'static [crate::config::GatewayProfile] {
    PROFILES
        .get_or_init(|| {
            let mut profiles = crate::config::Config::from_env().gateway_profiles;
            for profile in &mut profiles {
                profile.upstream_domain = normalize_upstream(&profile.upstream_domain);
            }
            profiles
        })
        .as_slice()
}

fn profile_for_host(
    host: &str,
    managed_index: Option<usize>,
) -> Option<&'static crate::config::GatewayProfile> {
    let host = host
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if let Some(index) = managed_index {
        return profiles().get(index).filter(|profile| {
            host == profile.domain || host.ends_with(&format!(".{}", profile.domain))
        });
    }
    profiles()
        .iter()
        .filter(|profile| !profile.domain.is_empty())
        .filter(|profile| {
            host == profile.domain.to_ascii_lowercase()
                || host.ends_with(&format!(".{}", profile.domain.to_ascii_lowercase()))
        })
        .max_by_key(|profile| profile.domain.len())
}

fn current_user_id(profile: &crate::config::GatewayProfile) -> Option<i32> {
    SESSION_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()?
        .get(profile_key(profile))
        .map(|identity| identity.user_id)
        .filter(|user_id| *user_id > 0)
}

fn remember_session_username(profile: &crate::config::GatewayProfile, username: &str) {
    let username = username.trim();
    if username.is_empty() {
        return;
    }
    if let Ok(mut identities) = SESSION_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        let Some(identity) = identities.get_mut(profile_key(profile)) else {
            return;
        };
        if identity.user_id <= 0 || !identity.username.is_empty() {
            return;
        }
        let local_alias = profile.local_nickname.trim();
        if !local_alias.is_empty() && username.eq_ignore_ascii_case(local_alias) {
            return;
        }
        identity.username = username.to_string();
    }
}

fn current_session_username(profile: &crate::config::GatewayProfile) -> Option<String> {
    SESSION_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()?
        .get(profile_key(profile))
        .map(|identity| identity.username.clone())
        .filter(|username| !username.is_empty())
}

fn clear_session_identity(profile: &crate::config::GatewayProfile) {
    if let Ok(mut identities) = SESSION_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        identities.remove(profile_key(profile));
    }
}

fn route_score_username(profile: &crate::config::GatewayProfile, query: &str) -> String {
    let local_name = profile.local_nickname.trim();
    let Some(requested_name) = crate::api::bancho_scores::query_value(query, "us") else {
        return query.to_string();
    };
    if local_name.is_empty() || !requested_name.eq_ignore_ascii_case(local_name) {
        return query.to_string();
    }
    let Some(real_name) = current_session_username(profile) else {
        return query.to_string();
    };
    if real_name.eq_ignore_ascii_case(local_name) {
        return query.to_string();
    }

    let encoded_name = crate::osu_api::encode_query(&real_name);
    let mut replaced = false;
    let rewritten = query
        .split('&')
        .map(|part| {
            if !replaced && crate::api::bancho_scores::query_value(part, "us").is_some() {
                replaced = true;
                format!("us={encoded_name}")
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    if replaced {
        tracing::debug!(profile = %profile.name, "using the authenticated account name for leaderboard lookup");
        rewritten
    } else {
        query.to_string()
    }
}

/// Accepts both a bare server suffix (`ppy.sh`, `akatsuki.gg`) and a full
/// address (`https://osu.ppy.sh/`, `osu.akatsuki.gg`). osu!stable always
/// prepends its own service labels, so storing `osu.` in the profile would
/// produce hosts such as `c4.osu.akatsuki.gg`.
fn normalize_upstream(raw: &str) -> String {
    let mut value = raw.trim().to_ascii_lowercase();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = value.strip_prefix(scheme) {
            value = rest.to_string();
            break;
        }
    }
    value = value
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_string();
    if let Some((_, host)) = value.rsplit_once('@') {
        value = host.to_string();
    }
    value = value
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_matches('.')
        .to_string();
    if let Some(rest) = value.strip_prefix("www.") {
        value = rest.to_string();
    }
    let labels: Vec<&str> = value.split('.').collect();
    const SERVICES: [&str; 9] = ["osu", "c", "ce", "c4", "b", "a", "api", "assets", "notify"];
    if labels.len() > 2 && SERVICES.contains(&labels[0]) {
        value = labels[1..].join(".");
    }
    value
}

fn upstream_for_profile(
    host: &str,
    profile: &crate::config::GatewayProfile,
) -> Option<(String, &'static str)> {
    let host = host
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let upstream = profile.upstream_domain.trim().trim_end_matches('/');
    if upstream.is_empty() {
        return None;
    }
    let subdomain = host
        .strip_suffix(&format!(".{}", profile.domain.to_ascii_lowercase()))
        .unwrap_or("");

    // Preserve osu!'s nonstandard aliases. Third-party servers follow the
    // same service labels, but their bancho is normally only on `c`.
    let (target, service) = if upstream.eq_ignore_ascii_case("ppy.sh") {
        match subdomain {
            "" => ("osu.ppy.sh".to_string(), "web"),
            "c" => ("c.ppy.sh".to_string(), "bancho"),
            "ce" => ("ce.ppy.sh".to_string(), "bancho"),
            // c4.ppy.sh no longer resolves; stable's alternate alias still
            // reaches bancho through the regular `c` host.
            "c4" => ("c.ppy.sh".to_string(), "bancho"),
            "osu" | "api" => ("osu.ppy.sh".to_string(), "web"),
            "b" => ("b.ppy.sh".to_string(), "beatmap"),
            "a" => ("a.ppy.sh".to_string(), "avatar"),
            "assets" => ("assets.ppy.sh".to_string(), "assets"),
            "notify" => ("notify.ppy.sh".to_string(), "notify"),
            _ => return None,
        }
    } else {
        // Private servers follow Bancho's layout for the web/API host
        // (`osu.<domain>`), but usually expose bancho only at `c.<domain>`:
        // `c4` and `ce` often do not resolve at all.
        let (target, service) = match subdomain {
            "" | "osu" | "api" => (format!("osu.{upstream}"), "web"),
            "c" | "ce" | "c4" => (format!("c.{upstream}"), "bancho"),
            "b" => (format!("b.{upstream}"), "beatmap"),
            "a" => (format!("a.{upstream}"), "avatar"),
            "assets" => (format!("assets.{upstream}"), "assets"),
            "notify" => (format!("notify.{upstream}"), "notify"),
            prefix => (format!("{prefix}.{upstream}"), "web"),
        };
        (target, service)
    };
    Some((target, service))
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

fn is_hop_by_hop_response(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn gateway_error(status: StatusCode, message: &'static str) -> Response {
    (status, message).into_response()
}

fn parse_client_login_username(body: &[u8]) -> Option<String> {
    let first_line = body.split(|byte| *byte == b'\n').next()?;
    let username = std::str::from_utf8(first_line)
        .ok()?
        .trim()
        .trim_end_matches('\r')
        .trim();
    (!username.is_empty() && username.len() <= 64).then(|| username.to_string())
}

fn multipart_boundary(headers: &HeaderMap) -> Option<String> {
    let content_type = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    content_type.split(';').find_map(|parameter| {
        let (name, value) = parameter.trim().split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("boundary")
            .then(|| value.trim().trim_matches('"').to_string())
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

fn multipart_field_range(body: &[u8], boundary: &str, name: &str) -> Option<Range<usize>> {
    let delimiter = format!("--{boundary}").into_bytes();
    let next_delimiter = format!("\r\n--{boundary}").into_bytes();
    let mut offset = 0;
    while let Some(start) = find_bytes(body, &delimiter, offset) {
        let after_delimiter = start.checked_add(delimiter.len())?;
        if body.get(after_delimiter..after_delimiter + 2) == Some(b"--") {
            break;
        }
        let headers_start = after_delimiter.checked_add(2)?;
        let headers_end = find_bytes(body, b"\r\n\r\n", headers_start)?;
        let content_start = headers_end.checked_add(4)?;
        let content_end = find_bytes(body, &next_delimiter, content_start)?;
        let header_text = std::str::from_utf8(body.get(headers_start..headers_end)?).ok()?;
        let is_score_replay =
            name == "score" && header_text.to_ascii_lowercase().contains("filename=");
        if !is_score_replay
            && header_text
                .to_ascii_lowercase()
                .contains(&format!("name=\"{}\"", name.to_ascii_lowercase()))
        {
            return Some(content_start..content_end);
        }
        offset = content_end.checked_add(2)?;
    }
    None
}

fn rewrite_score_submission(
    body: &[u8],
    headers: &HeaderMap,
    profile: &crate::config::GatewayProfile,
    real_username: &str,
) -> Result<Option<Vec<u8>>, String> {
    let local_name = profile.local_nickname.trim();
    let real_username = real_username.trim();
    if local_name.is_empty()
        || real_username.is_empty()
        || local_name.eq_ignore_ascii_case(real_username)
    {
        return Ok(None);
    }
    let Some(boundary) = multipart_boundary(headers) else {
        return Ok(None);
    };
    let Some(score_range) = multipart_field_range(body, &boundary, "score") else {
        return Ok(None);
    };
    let Some(iv_range) = multipart_field_range(body, &boundary, "iv") else {
        return Ok(None);
    };
    let Some(osuver_range) = multipart_field_range(body, &boundary, "osuver") else {
        return Ok(None);
    };
    let score = std::str::from_utf8(&body[score_range.clone()])
        .map_err(|_| "score field is not UTF-8".to_string())?;
    let iv =
        std::str::from_utf8(&body[iv_range]).map_err(|_| "iv field is not UTF-8".to_string())?;
    let osuver = std::str::from_utf8(&body[osuver_range])
        .map_err(|_| "osuver field is not UTF-8".to_string())?;
    let Some((mut fields, _)) = crate::crypto::decrypt_score_data(score, "", iv, osuver) else {
        return Ok(None);
    };
    if fields.len() < 2 || !fields[1].trim().eq_ignore_ascii_case(local_name) {
        return Ok(None);
    }
    fields[1] = real_username.to_string();
    let Some(encrypted) = crate::crypto::encrypt_score_data(&fields, iv, osuver) else {
        return Err("could not re-encrypt the score payload".to_string());
    };
    let mut rewritten = Vec::with_capacity(body.len() + encrypted.len());
    rewritten.extend_from_slice(&body[..score_range.start]);
    rewritten.extend_from_slice(encrypted.as_bytes());
    rewritten.extend_from_slice(&body[score_range.end..]);
    Ok(Some(rewritten))
}

type LastPpMap = (crate::api::bancho_scores::SelectedMap, Option<f64>);
static LAST_PP_MAP: OnceLock<Mutex<HashMap<String, LastPpMap>>> = OnceLock::new();

async fn pp_chat_packet(domain: &str, command: chat::PpCommand) -> Vec<u8> {
    let Ok(options) = command.options else {
        let usage = if command.with {
            "Использование: !with HDDT"
        } else {
            "Использование: !pp [моды] [точность], например !pp 98 HDDT."
        };
        return chat::chat_packet(usage);
    };
    let domain = domain.to_ascii_lowercase();
    let history = LAST_PP_MAP.get_or_init(Mutex::default);
    let (map, accuracy) = if command.with {
        let last = history
            .lock()
            .ok()
            .and_then(|maps| maps.get(&domain).cloned());
        let Some(last) = last else {
            return chat::chat_packet("!with: сначала рассчитай карту командой !pp.");
        };
        last
    } else {
        let Some(map) = crate::api::bancho_scores::selected_map(&domain) else {
            return chat::chat_packet("Сначала открой таблицу рекордов нужной карты.");
        };
        (map, options.accuracy)
    };
    let mods = options.mods.unwrap_or(map.mods);
    let accuracies = accuracy
        .map(|accuracy| vec![accuracy])
        .unwrap_or_else(|| vec![100.0, 99.0, 98.0, 97.0, 95.0, 90.0]);
    let config = crate::config::Config::from_env();
    let map_for_calculation = map.clone();
    let result = tokio::task::spawn_blocking(move || {
        let installed = crate::pp::find_installed_map(
            &config.songs_dir,
            map_for_calculation.set_id,
            &map_for_calculation.checksum,
        )?;
        let results =
            crate::pp::full_combo(&installed.path, map_for_calculation.mode, mods, &accuracies)
                .ok_or_else(|| "Не удалось рассчитать PP этой карты.".to_string())?;
        Ok::<_, String>((results, accuracies, mods, installed.beatmap_id))
    })
    .await;
    let text = match result {
        Ok(Ok((results, accuracies, mods, beatmap_id))) => {
            if !command.with {
                if let Ok(mut maps) = history.lock() {
                    maps.insert(domain, (map, accuracy));
                }
            }
            let estimates = accuracies
                .iter()
                .zip(&results)
                .map(|(accuracy, result)| format!("{accuracy}% {:.2}pp", result.pp))
                .collect::<Vec<_>>()
                .join(" · ");
            let map_label = beatmap_id
                .map(|id| format!("[osu://b/{id} map]"))
                .unwrap_or_else(|| "map".to_owned());
            format!(
                "{map_label} {} · {:.2}★: {estimates}",
                chat::mods_label(mods),
                results
                    .first()
                    .map(|result| result.stars)
                    .unwrap_or_default()
            )
        }
        Ok(Err(error)) => format!("!pp: {error}"),
        Err(_) => "!pp: расчёт завершился с ошибкой.".to_string(),
    };
    chat::chat_packet(&text)
}

fn prepared_response(login: managed::PreparedLogin) -> Response {
    let profile = &profiles()[login.index];
    clear_session_identity(profile);
    let mut bytes = chat::rewrite_server_messages(&login.bytes, profile);
    apply_login_profile(&mut bytes, profile, Some(&login.username));
    let user = current_user_id(profile);
    profile::remember(profile, user, &bytes);
    profile::personalize(&mut bytes, &profile::effective(profile, user), user);
    if !profile.is_local {
        bytes.extend(chat::open_channel());
    }
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert("cho-token", login.token);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response
}

/// Forward a request to the matching official osu! host.
fn stream_upstream(mut reader: impl Read + Send + 'static) -> Body {
    const CHUNK_SIZE: usize = 64 * 1024;
    let (sender, receiver) = tokio::sync::mpsc::channel(4);
    tokio::task::spawn_blocking(move || {
        let mut buffer = vec![0_u8; CHUNK_SIZE];
        let mut sent = 0;
        while !sender.is_closed() {
            let frame = match reader.read(&mut buffer) {
                Ok(0) => return,
                Ok(count) if count <= UPSTREAM_BODY_LIMIT - sent => {
                    sent += count;
                    Ok(Bytes::copy_from_slice(&buffer[..count]))
                }
                Ok(_) => Err(std::io::Error::other(
                    "upstream stream exceeded the size limit",
                )),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => Err(std::io::Error::from(error.kind())),
            };
            let failed = frame.is_err();
            if sender.blocking_send(frame).is_err() || failed {
                break;
            }
        }
    });
    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(receiver))
}

pub async fn forward(request: Request) -> Response {
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return gateway_error(StatusCode::BAD_REQUEST, "Missing Host header.");
    };

    let route = managed::route();
    let managed_index = route.map(|(index, _)| index);
    let Some(profile) = profile_for_host(host, managed_index).cloned() else {
        return gateway_error(StatusCode::NOT_FOUND, "Unknown osu! gateway host.");
    };
    let profile = profile::effective(&profile, current_user_id(&profile));

    // osu!stable constructs hosts such as c4.osu.local from -devserver osu.local.
    let Some((upstream_host, service)) = upstream_for_profile(host, &profile) else {
        return gateway_error(StatusCode::NOT_FOUND, "Unknown osu! gateway host.");
    };
    tracing::debug!(%host, %upstream_host, %service, "routing osu! gateway request");

    let method = request.method().clone();
    let path = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let request_path = request.uri().path().to_string();
    let request_query = request.uri().query().unwrap_or("").to_string();
    let scores_request =
        service == "web" && method == Method::GET && request_path == "/web/osu-osz2-getscores.php";
    if scores_request {
        crate::api::bancho_scores::remember_selected_map(profile_key(&profile), &request_query);
    }
    // After a live switch, stable still owns the original web credentials.
    let switched = route.is_some_and(|(_, switched)| switched);
    let switched_leaderboard = switched && scores_request;
    let public_asset = switched
        && matches!(service, "avatar" | "assets" | "beatmap")
        && method == Method::GET
        && request_query.is_empty();
    if switched && service != "bancho" && !public_asset && !switched_leaderboard {
        return gateway_error(
            StatusCode::FORBIDDEN,
            "Web requests require a desktop profile launch.",
        );
    }
    if service == "web"
        && method == Method::GET
        && matches!(
            request_path.as_str(),
            "/web/bancho_connect.php" | "/web/osu-getfriends.php"
        )
    {
        if let Some(username) = crate::api::bancho_scores::query_value(&request_query, "u") {
            remember_session_username(&profile, &username);
        }
    }
    let routed_query = if let Some(index) = managed_index.filter(|_| switched_leaderboard) {
        let params = crate::api::bancho_scores::parse_query(&request_query);
        let login = params
            .get("us")
            .zip(params.get("ha"))
            .and_then(|(username, password)| managed::leaderboard_login(index, username, password));
        let Some((username, password)) = login else {
            return gateway_error(
                StatusCode::UNAUTHORIZED,
                "Unknown osu! leaderboard session.",
            );
        };
        crate::api::bancho_scores::route_profile_query(&params, &username, &password)
    } else if scores_request {
        route_score_username(&profile, &request_query)
    } else {
        request_query.clone()
    };
    let routed_path = if scores_request && !routed_query.is_empty() {
        format!("{request_path}?{routed_query}")
    } else {
        path.clone()
    };
    if service == "avatar" && method == Method::GET {
        if let Some(response) =
            profile::local_avatar_response(&request_path, &profile, current_user_id(&profile))
        {
            return response;
        }
    }
    // osu!stable builds this browser URL from its `-devserver` domain. Keep
    // the one-time challenge query intact, but open it on the real upstream
    // origin so the browser has the correct site cookies and origin.
    if method == Method::GET && request.uri().path() == "/client-verifications/create" {
        let location = format!("https://{upstream_host}{path}");
        let Ok(location) = HeaderValue::from_str(&location) else {
            return gateway_error(
                StatusCode::BAD_GATEWAY,
                "Could not build the upstream verification URL.",
            );
        };
        let mut response = StatusCode::FOUND.into_response();
        response.headers_mut().insert(header::LOCATION, location);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }

    // Bancho hides the friends/country/selected-mods tabs from accounts without
    // a supporter tag. Fill those tabs from the public osu! API instead; the
    // global tab and every failure fall through to the real Bancho response.
    if profile.osu_supporter && scores_request && upstream_host == "osu.ppy.sh" {
        let key = profile_key(&profile);
        let selection = crate::api::bancho_scores::observe_view(key, &routed_query);
        if let Some(response) =
            crate::api::bancho_scores::handle(key, &routed_query, selection).await
        {
            if response.status() == StatusCode::NO_CONTENT {
                return response;
            }
            return personalize_scores_response(
                response,
                current_user_id(&profile),
                &profile.local_nickname,
            )
            .await;
        }
    }

    let url = format!("https://{upstream_host}{routed_path}");
    let login_response = service == "bancho"
        && method == Method::POST
        && request.uri().path() == "/"
        && !request.headers().contains_key("osu-token");
    // The friend list is plain text; read it uncompressed so it can be cached
    // for the friends leaderboard while it is forwarded to the client.
    let friends_request = service == "web"
        && upstream_host == "osu.ppy.sh"
        && method == Method::GET
        && request_path == "/web/osu-getfriends.php";
    let fallback_query = routed_query.clone();
    let score_user_id = current_user_id(&profile);
    let score_nickname = profile.local_nickname.clone();
    let score_nickname_for_body = score_nickname.clone();
    let headers = request.headers().clone();
    let mut body = match to_bytes(request.into_body(), BODY_LIMIT).await {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!(%error, "failed to read proxied osu! request body");
            return gateway_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large.");
        }
    };
    if (public_asset || switched_leaderboard) && !body.is_empty() {
        return gateway_error(StatusCode::BAD_REQUEST, "Unexpected GET request body.");
    }
    let client_login = if login_response {
        mirror::clear(profile_key(&profile));
        if let Some(index) = managed_index {
            if let Some(login) = managed::take_prepared(&body) {
                return prepared_response(login);
            }
            let Some(rewritten) = managed::login_body(index, &body) else {
                return gateway_error(
                    StatusCode::FORBIDDEN,
                    "Open the selected profile through osu!ST.",
                );
            };
            let original = std::mem::replace(&mut body, rewritten.into());
            Some(original)
        } else {
            None
        }
    } else {
        None
    };
    if login_response {
        clear_session_identity(&profile);
    }
    let login_username = login_response
        .then(|| parse_client_login_username(&body))
        .flatten();
    let score_submit = service == "web"
        && method == Method::POST
        && request_path == "/web/osu-submit-modular-selector.php";
    if score_submit {
        if let Some(real_username) = current_session_username(&profile) {
            match rewrite_score_submission(&body, &headers, &profile, &real_username) {
                Ok(Some(rewritten)) => {
                    body = rewritten.into();
                    tracing::info!(profile = %profile.name, "restored the authenticated username in the submitted score");
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not restore the authenticated username in score submission")
                }
            }
        }
    }
    let pp_command =
        service == "bancho" && method == Method::POST && request_path == "/" && !login_response;
    let mut mirror_submission = None;
    let pp_reply = if pp_command {
        if managed_index.is_some() && !managed::poll_authorized(&headers) {
            return gateway_error(StatusCode::UNAUTHORIZED, "Unknown osu! session.");
        }
        let key = profile_key(&profile);
        mirror::observe_client(key, &body);
        let (mut forwarded, commands) = chat::process_client_messages(&body, &profile);
        let mut replies = trainer::take_reply(key);
        for command in commands {
            replies.extend(match command {
                chat::Command::Pp(command) => pp_chat_packet(profile_key(&profile), command).await,
                chat::Command::Train(argument) => trainer::start(key, &argument),
                chat::Command::Profile(name) => managed::switch(&name, &headers).await,
                chat::Command::Local(argument) => {
                    profile::local_command(&profile, current_user_id(&profile), &argument, &mut forwarded)
                }
                chat::Command::Mirror(command) => {
                    match mirror::links(key, command.destination(), &command.argument).await {
                        Ok(lines) => {
                            mirror_submission = Some((command.channel.clone(), lines.len()));
                            for line in lines {
                                command.append_message(&line, &mut forwarded);
                            }
                            Vec::new()
                        }
                        Err(message) => {
                            tracing::info!(target: "osu_st_mirror", %message, "mirror lookup unavailable");
                            chat::chat_packet_to(message, &command.channel)
                        }
                    }
                }
                chat::Command::Help => chat::help_packets(),
                chat::Command::Unknown => chat::chat_packet("Введи !help, чтобы посмотреть команды osu!ST."),
                chat::Command::Join => chat::join_channel(),
            });
        }
        body = forwarded.into();
        (!replies.is_empty()).then_some(replies)
    } else {
        None
    };
    let profile_restart = pp_reply.as_deref().is_some_and(managed::contains_restart);
    if profile_restart {
        mirror::clear(profile_key(&profile));
    }
    let login_host = upstream_host.clone();

    let result = tokio::task::spawn_blocking(move || {
        if body.is_empty() {
            if let Some(reply) = pp_reply.as_ref() {
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                );
                return Ok::<_, String>((StatusCode::OK, headers, Body::from(reply.clone())));
            }
        }
        let plain_response = service == "bancho"
            || friends_request
            || pp_reply.is_some()
            || (scores_request
                && headers.get(header::ACCEPT_ENCODING).is_some_and(|value| value == "identity"));
        let mut outgoing = agent().request(method.as_str(), &url);
        for (name, value) in &headers {
            if is_hop_by_hop(name)
                || (plain_response && name == header::ACCEPT_ENCODING)
                || (public_asset && name != header::ACCEPT)
                || (switched_leaderboard && name != header::ACCEPT && name != header::USER_AGENT)
            {
                continue;
            }
            if let Ok(value) = value.to_str() {
                outgoing = outgoing.set(name.as_str(), value);
            }
        }
        if plain_response {
            outgoing = outgoing.set("Accept-Encoding", "identity");
        }

        let upstream = if body.is_empty() && method != Method::POST {
            outgoing.call()
        } else {
            outgoing.send_bytes(&body)
        };
        let response = match upstream {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(error)) => {
                if mirror_submission.is_some() {
                    tracing::warn!(target: "osu_st_mirror", "mirror submission transport failure");
                }
                return Err(format!("upstream transport failed: {:?}", error.kind()));
            }
        };

        let status = StatusCode::from_u16(response.status()).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut pp_reply = pp_reply;
        if let Some((channel, count)) = mirror_submission {
            tracing::info!(target: "osu_st_mirror", mirrors = count, http_status = status.as_u16(), "mirror submission response");
            if let Some(notice) = chat::mirror_submission_notice(&channel, count, status.is_success()) {
                pp_reply.get_or_insert_with(Vec::new).extend(notice);
            }
        }
        // A poll may legitimately return 204, but our local reply needs a body.
        let status = if status == StatusCode::NO_CONTENT && pp_reply.is_some() {
            StatusCode::OK
        } else {
            status
        };
        let mut response_headers = HeaderMap::new();
        let original_length = response
            .header("Content-Length")
            .and_then(|value| value.parse::<u64>().ok());
        for name in response.headers_names() {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            if is_hop_by_hop_response(&name) || name == header::CONTENT_LENGTH {
                continue;
            }
            if let Some(value) = response.header(name.as_str()) {
                if let Ok(value) = HeaderValue::from_str(value) {
                    response_headers.insert(name, value);
                }
            }
        }

        if method == Method::HEAD || status == StatusCode::NOT_MODIFIED {
            if let Some(length) = response.header("Content-Length").and_then(|value| HeaderValue::from_str(value).ok()) {
                response_headers.insert(header::CONTENT_LENGTH, length);
            }
            return Ok((status, response_headers, Body::empty()));
        }
        if status == StatusCode::NO_CONTENT {
            return Ok((status, response_headers, Body::empty()));
        }
        if service != "bancho" && !friends_request && !scores_request && pp_reply.is_none() {
            if let Some(length) = original_length {
                if length > UPSTREAM_BODY_LIMIT as u64 {
                    return Err("upstream response exceeded the 256 MiB limit".to_string());
                }
                if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
                    response_headers.insert(header::CONTENT_LENGTH, value);
                }
            }
            return Ok((status, response_headers, stream_upstream(response.into_reader())));
        }

        let mut bytes = Vec::new();
        response
            .into_reader()
            .take((UPSTREAM_BODY_LIMIT as u64) + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("failed to read upstream response: {:?}", error.kind()))?;
        if bytes.len() > UPSTREAM_BODY_LIMIT {
            return Err("upstream response exceeded the 256 MiB limit".to_string());
        }
        if login_response && status.is_success() && managed::accepted_login(&bytes) {
            if let (Some(index), Some(original), Some(token)) = (
                managed_index,
                client_login.as_ref(),
                response_headers.get("cho-token"),
            ) {
                managed::save_login(index, token.clone(), original, &headers, &login_host);
            }
            bytes.extend(chat::open_channel());
        }

        if service == "bancho" {
            if status.is_success() {
                mirror::observe_server(profile_key(&profile), &bytes);
            }
            update_diagnostics::record(&bytes, login_response, status.as_u16());
            bytes = chat::rewrite_server_messages(&bytes, &profile);
            profile::remember(&profile, current_user_id(&profile), &bytes);
        }

        if scores_request {
            crate::api::bancho_scores::localize_score_names(
                &mut bytes,
                score_user_id,
                &score_nickname_for_body,
            );
        }

        if let Some(reply) = pp_reply {
            response_headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            bytes.extend_from_slice(&reply);
        }

        if login_response && apply_login_profile(&mut bytes, &profile, login_username.as_deref()) {
            tracing::info!(profile = %profile.name, "added local supporter privilege");
        }
        if service == "bancho" {
            let user = current_user_id(&profile);
            profile::personalize(&mut bytes, &profile::effective(&profile, user), user);
        }

        if friends_request && status == StatusCode::OK {
            if let Ok(body) = std::str::from_utf8(&bytes) {
                let username =
                    crate::api::bancho_scores::query_value(&request_query, "u").unwrap_or_default();
                crate::api::bancho_scores::remember_friends(&username, body);
            }
        }

        if let Some(length) =
            original_length.filter(|_| bytes.is_empty() && status == StatusCode::OK)
        {
            if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
                response_headers.insert(header::CONTENT_LENGTH, value);
            }
        } else if status != StatusCode::NO_CONTENT && status != StatusCode::NOT_MODIFIED {
            if let Ok(value) = HeaderValue::from_str(&bytes.len().to_string()) {
                response_headers.insert(header::CONTENT_LENGTH, value);
            }
        }

        Ok::<_, String>((status, response_headers, Body::from(bytes)))
    })
    .await;

    match result {
        Ok(Ok((status, headers, body))) => {
            if profile_restart {
                managed::trace(format_args!(
                    "sent reconnect packet in HTTP {}",
                    status.as_u16()
                ));
            }
            if status == StatusCode::UNAUTHORIZED && scores_request && upstream_host == "osu.ppy.sh"
            {
                if let Some(response) =
                    crate::api::bancho_scores::global_fallback(&fallback_query).await
                {
                    return personalize_scores_response(response, score_user_id, &score_nickname)
                        .await;
                }
            }
            let mut response = Response::new(body);
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            response
        }
        Ok(Err(error)) => {
            if profile_restart {
                managed::trace(format_args!(
                    "could not deliver reconnect packet: original server request failed"
                ));
            }
            tracing::warn!(%upstream_host, path = %request_path, %error, "osu! gateway upstream error");
            gateway_error(
                StatusCode::BAD_GATEWAY,
                "Could not reach official osu! servers.",
            )
        }
        Err(error) => {
            if profile_restart {
                managed::trace(format_args!(
                    "could not deliver reconnect packet: gateway worker failed"
                ));
            }
            tracing::error!(%error, "osu! gateway worker failed");
            gateway_error(StatusCode::BAD_GATEWAY, "Gateway request failed.")
        }
    }
}

async fn personalize_scores_response(
    response: Response,
    user_id: Option<i32>,
    nickname: &str,
) -> Response {
    if user_id.is_none() || nickname.trim().is_empty() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(body_bytes) = to_bytes(body, BODY_LIMIT).await else {
        return gateway_error(
            StatusCode::BAD_GATEWAY,
            "Could not read leaderboard response.",
        );
    };
    let mut bytes = body_bytes.to_vec();
    crate::api::bancho_scores::localize_score_names(&mut bytes, user_id, nickname);
    parts.headers.remove(header::CONTENT_LENGTH);
    if let Ok(length) = HeaderValue::from_str(&bytes.len().to_string()) {
        parts.headers.insert(header::CONTENT_LENGTH, length);
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// Capture the authenticated identity and apply the profile's client-side privileges.
fn apply_login_profile(
    response: &mut [u8],
    profile: &crate::config::GatewayProfile,
    login_username: Option<&str>,
) -> bool {
    if !wire::is_valid_stream(response) {
        tracing::warn!("left malformed Bancho login response unchanged");
        return false;
    }

    let mut user_id = None;
    let mut usernames = HashMap::new();
    let mut privilege_offsets = Vec::new();
    for packet in wire::packets(response).flatten() {
        if packet.flags != 0 {
            continue;
        }
        if packet.id == 5 && packet.payload.len() >= 4 {
            let id = i32::from_le_bytes([
                packet.payload[0],
                packet.payload[1],
                packet.payload[2],
                packet.payload[3],
            ]);
            if id > 0 {
                user_id = Some(id);
            }
        }
        if packet.id == 83 {
            let Some(id) = packet
                .payload
                .get(..4)
                .and_then(|bytes| bytes.try_into().ok())
                .map(i32::from_le_bytes)
            else {
                continue;
            };
            if id <= 0 {
                continue;
            }
            let mut cursor = 4;
            if let Some(username) = wire::read_osu_string(packet.payload, &mut cursor) {
                if !username.trim().is_empty() {
                    usernames.insert(id, username.to_string());
                }
            }
        }
        if profile.osu_supporter && packet.id == 71 && packet.payload.len() == 4 {
            privilege_offsets.push(packet.payload_offset);
        }
    }

    let mut changed = false;
    for offset in privilege_offsets {
        let Some(end) = offset.checked_add(4) else {
            continue;
        };
        let Some(bytes) = response.get_mut(offset..end) else {
            continue;
        };
        let current = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let updated = current | 4;
        changed |= updated != current;
        bytes.copy_from_slice(&updated.to_le_bytes());
    }

    if let Some(user_id) = user_id {
        if let Ok(mut identities) = SESSION_IDENTITIES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            let username = usernames
                .remove(&user_id)
                .or_else(|| login_username.map(str::to_string))
                .unwrap_or_default();
            let username_present = !username.is_empty();
            identities.insert(
                profile_key(profile).to_owned(),
                AuthenticatedIdentity { user_id, username },
            );
            tracing::info!(profile = %profile.name, domain = %profile.domain, user_id, username_present, "captured authenticated Bancho identity");
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supporter_setting_keeps_upstream_privileges_and_login_identity() {
        let mut profile = crate::config::GatewayProfile {
            id: "supporter-setting-test".into(),
            osu_supporter: false,
            ..Default::default()
        };
        let mut login = Vec::new();
        wire::append_packet(&mut login, 5, 0, &123_i32.to_le_bytes());
        wire::append_packet(&mut login, 71, 0, &1_u32.to_le_bytes());

        assert!(!apply_login_profile(&mut login, &profile, Some("player")));
        assert_eq!(current_user_id(&profile), Some(123));
        assert_eq!(wire::packets(&login).nth(1).unwrap().unwrap().payload, &1_u32.to_le_bytes());

        profile.osu_supporter = true;
        assert!(apply_login_profile(&mut login, &profile, Some("player")));
        profile.osu_supporter = false;
        assert!(!apply_login_profile(&mut login, &profile, Some("player")));
        assert_eq!(wire::packets(&login).nth(1).unwrap().unwrap().payload, &5_u32.to_le_bytes());
        clear_session_identity(&profile);
    }

    #[test]
    fn direct_routes_are_distinct_from_normal_game_requests() {
        for uri in ["/web/osu-search.php?q=test", "/web/osu-search-set.php", "/d/123n"] {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            assert!(is_direct_request(&request));
        }
        for uri in ["/web/osu-osz2-getscores.php", "/web/maps/map.osu", "/d/", "/d/123/extra"] {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            assert!(!is_direct_request(&request));
        }
    }
}
