pub mod admin;
pub mod bancho;
pub mod bancho_scores;
pub mod gateway;
pub mod web;

use std::sync::Arc;
use std::time::Instant;

use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;

use crate::state::AppState;

/// Record request outcomes while keeping routine successful polls at debug level.
async fn access_log(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let is_bancho_poll = method == axum::http::Method::POST
        && path == "/"
        && request.headers().contains_key("osu-token");
    let query = request.uri().query().map(|value| {
        value
            .split('&')
            .map(|pair| {
                let (key, _) = pair.split_once('=').unwrap_or((pair, ""));
                if matches!(
                    key.to_ascii_lowercase().as_str(),
                    "h" | "ha" | "p" | "password" | "ch" | "challenge" | "token"
                ) {
                    format!("{key}=[redacted]")
                } else {
                    pair.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    });
    let started = Instant::now();

    let response = next.run(request).await;
    let status = response.status();
    let elapsed = started.elapsed().as_millis();

    if status.is_success() && (is_bancho_poll || path == "/admin/status") {
        tracing::debug!("{method} {path} -> {status} ({elapsed} ms)");
    } else if let Some(query) = query {
        tracing::info!("{method} {path}?{query} -> {status} ({elapsed} ms)");
    } else {
        tracing::info!("{method} {path} -> {status} ({elapsed} ms)");
    }

    response
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        // bancho (legacy) protocol
        .route("/", get(bancho::root_get).post(bancho::root_post))
        // client web endpoints
        .route("/web/bancho_connect.php", get(web::bancho_connect))
        .route("/web/osu-getfriends.php", get(web::get_friends))
        .route("/web/osu-search.php", get(web::search))
        .route("/web/osu-search-set.php", get(web::search_set))
        .route("/web/osu-getfavourites.php", get(web::get_favourites))
        .route("/web/osu-addfavourite.php", get(web::add_favourite))
        .route("/web/osu-osz2-getscores.php", get(web::get_scores))
        .route("/web/osu-getreplay.php", get(web::get_replay))
        .route("/web/osu-submit-modular-selector.php", post(web::submit))
        .route("/web/osu-getbeatmapinfo.php", post(web::get_beatmap_info))
        .route("/web/osu-rate.php", get(web::rate))
        .route("/web/osu-comment.php", post(web::comment))
        .route("/web/osu-markasread.php", get(web::mark_as_read))
        .route("/web/osu-getseasonal.php", get(web::seasonal))
        .route("/web/osu-screenshot.php", post(web::screenshot))
        .route("/web/check-updates.php", get(web::check_updates))
        // beatmap downloads
        .route("/d/{set_id}", get(web::get_osz))
        .route("/web/maps/{filename}", get(web::get_updated_map))
        .route("/ss/{filename}", get(web::get_screenshot))
        // osu!stable requests avatars from the `a.<domain>/<user_id>` host.
        .route("/{user_id}", get(web::get_avatar))
        // local administration (used by the desktop manager)
        .route("/admin/status", get(admin::status))
        // misc
        .route("/p/doyoureallywanttoaskpeppy", get(web::peppy))
        .route("/difficulty-rating", post(web::difficulty_rating))
        // osu!stable fetches beatmap thumbnails and audio previews from b.<domain>.
        .fallback(web::proxy_external_assets)
        .layer(middleware::from_fn(access_log))
        .with_state(state)
}

/// Local gateway mode keeps only osu!Direct endpoints on this server and sends
/// all other game requests to their matching official osu! host.
pub fn gateway_router(state: Arc<AppState>) -> Router {
    let remote = Router::new()
        .route("/web/osu-search.php", get(web::search))
        .route("/web/osu-search-set.php", get(web::search_set))
        .route("/d/{set_id}", get(web::get_osz))
        .fallback(gateway::forward)
        .layer(middleware::from_fn(access_log))
        .with_state(state.clone());
    Router::new()
        .route("/admin/status", get(admin::status))
        .fallback(move |request: Request| gateway::dispatch(request, remote.clone()))
        .with_state(state)
}
