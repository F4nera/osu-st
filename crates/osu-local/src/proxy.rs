use std::time::Instant;

use axum::body::Body;
use axum::http::{header, HeaderName, Method, Request, StatusCode};
use axum::response::Response;
use st_core::profile::{GatewayProfile, Service};

use crate::state::AppState;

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
    )
}

/// Bancho sets cookies for `.ppy.sh`; the game talks to `.bancho.osu-st.local`.
/// Dropping the `Domain` attribute turns them into host-only cookies for the
/// local domain.
fn rewrite_set_cookie(value: &header::HeaderValue) -> header::HeaderValue {
    let Ok(text) = value.to_str() else {
        return value.clone();
    };
    let parts: Vec<&str> = text
        .split(';')
        .filter(|part| !part.trim().to_ascii_lowercase().starts_with("domain="))
        .collect();
    header::HeaderValue::from_str(&parts.join(";")).unwrap_or_else(|_| value.clone())
}

/// Keeps redirects on the local gateway instead of leaking `*.ppy.sh`.
fn rewrite_location(value: &header::HeaderValue, profile: &GatewayProfile) -> header::HeaderValue {
    let Ok(text) = value.to_str() else {
        return value.clone();
    };
    let mut rewritten = text.to_string();
    for service in Service::ALL {
        let remote = profile.server.host_for(service);
        let local = format!("{}.{}", service.prefix(), profile.domain);
        rewritten = rewritten.replace(&format!("//{remote}"), &format!("//{local}"));
    }
    rewritten = rewritten.replace(
        &format!("//{}", profile.server.base_domain),
        &format!("//{}", profile.domain),
    );
    header::HeaderValue::from_str(&rewritten).unwrap_or_else(|_| value.clone())
}

/// Forwards a request to the remote server selected by the profile.
pub async fn forward(
    state: &AppState,
    profile: &GatewayProfile,
    service: Service,
    request: Request<Body>,
) -> Response {
    forward_inner(state, profile, service, request, None).await
}

/// Forwards a request and lets the caller rewrite the (buffered) response.
///
/// Only used for small text/binary endpoints such as scoreboards and replays;
/// regular traffic stays streamed.
pub async fn forward_rewrite(
    state: &AppState,
    profile: &GatewayProfile,
    service: Service,
    request: Request<Body>,
    rewriter: impl FnOnce(&[u8]) -> Option<Vec<u8>> + Send,
) -> Response {
    forward_inner(state, profile, service, request, Some(Box::new(rewriter))).await
}

/// Handles a Bancho `POST /` poll.
///
/// Login requests (no `osu-token`) go through the regular forwarder so the
/// user id can be learned. Authenticated polls are inspected for local `!pp`
/// commands: the command packet is removed before forwarding and the answer is
/// appended to the (buffered) Bancho response as packet 7.
pub async fn forward_bancho(
    state: &AppState,
    profile: &GatewayProfile,
    service: Service,
    request: Request<Body>,
) -> Response {
    const MAX_REQUEST_BODY: usize = 2 * 1024 * 1024;

    if request.method() != Method::POST || !request.headers().contains_key("osu-token") {
        return forward(state, profile, service, request).await;
    }

    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_REQUEST_BODY).await {
        Ok(bytes) => bytes,
        Err(err) => {
            state
                .log
                .warn(format!("bancho: cannot buffer request body: {err}"));
            return error_response(
                StatusCode::BAD_REQUEST,
                "osu!ST gateway: request body is too large",
            );
        }
    };

    let Some(parsed) = crate::chat::extract(&bytes) else {
        let request = Request::from_parts(parts, Body::from(bytes));
        return forward(state, profile, service, request).await;
    };

    let mut replies = Vec::with_capacity(parsed.commands.len());
    for command in &parsed.commands {
        // Private replies are addressed to the player, public ones stay in the
        // channel where the command was typed.
        let target = if command.private {
            state
                .username(&profile.domain)
                .await
                .unwrap_or_else(|| command.target.clone())
        } else {
            command.target.clone()
        };
        let text = crate::chat::respond(state, &profile.domain, command).await;
        state.log.info(format!(
            "!pp: {} -> {:?}",
            profile.domain,
            text.chars().take(120).collect::<String>()
        ));
        replies.push(crate::chat::reply_packet(&text, &target));
    }

    let request = Request::from_parts(parts, Body::from(parsed.body));
    forward_rewrite(state, profile, service, request, move |body| {
        if replies.is_empty() {
            return None;
        }
        let extra: usize = replies.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(body.len() + extra);
        out.extend_from_slice(body);
        for reply in &replies {
            out.extend_from_slice(reply);
        }
        Some(out)
    })
    .await
}

type Rewriter<'a> = Box<dyn FnOnce(&[u8]) -> Option<Vec<u8>> + Send + 'a>;

async fn forward_inner(
    state: &AppState,
    profile: &GatewayProfile,
    service: Service,
    request: Request<Body>,
    rewriter: Option<Rewriter<'_>>,
) -> Response {
    let method = request.method().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let is_login = matches!(
        service,
        Service::Bancho | Service::Bancho4 | Service::BanchoEvent
    ) && method == Method::POST
        && request.uri().path() == "/"
        && !request.headers().contains_key("osu-token");
    let known_id = profile
        .display
        .avatar_user_id
        .or(state.user_id(&profile.domain).await);
    // Always inspect login replies: the client needs the local SUPPORTER flag
    // even when no display overrides are configured.
    let detect_login = is_login;
    let upstream_host = profile.server.host_for(service);
    let url = format!("https://{upstream_host}{path_and_query}");

    let mut builder = state.http.request(method.clone(), &url);
    for (name, value) in request.headers() {
        if is_hop_by_hop(name) || name == header::ACCEPT_ENCODING {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    builder = builder.header(header::ACCEPT_ENCODING, "identity");

    let stream = request.into_body().into_data_stream();
    builder = builder.body(reqwest::Body::wrap_stream(stream));

    let started = Instant::now();
    match builder.send().await {
        Ok(upstream) => {
            let status =
                StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            // Bancho sends its own binary packet stream and scoreboards/replays
            // are small text/binary files. Buffer them so local display
            // overrides can be applied without touching the server. The login
            // response is also buffered so the user id can be learned without
            // asking the user to enter it manually.
            let rewrite_bancho = matches!(
                service,
                Service::Bancho | Service::Bancho4 | Service::BanchoEvent
            ) && known_id.is_some();
            let buffered = rewrite_bancho || detect_login || rewriter.is_some();
            // A rewritten body can change size; drop the upstream length and
            // let the server set the real one.
            let headers: Vec<_> = upstream
                .headers()
                .iter()
                .filter(|(name, _)| {
                    !is_hop_by_hop(name) && !(buffered && *name == header::CONTENT_LENGTH)
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();

            let body = if buffered {
                const MAX_REWRITE_BODY: usize = 64 * 1024 * 1024;
                match axum::body::to_bytes(
                    Body::from_stream(upstream.bytes_stream()),
                    MAX_REWRITE_BODY,
                )
                .await
                {
                    Ok(bytes) => {
                        let mut bytes = bytes.to_vec();
                        if let Some(rewriter) = rewriter {
                            if let Some(rewritten) = rewriter(&bytes) {
                                bytes = rewritten;
                            }
                        }
                        if detect_login {
                            if let Some(id) = crate::bancho::login_user_id(&bytes) {
                                if known_id != Some(id) {
                                    state.log.info(format!(
                                        "bancho: user id {id} detected for {}",
                                        profile.domain
                                    ));
                                }
                                state.set_user_id(&profile.domain, id).await;
                                let id = profile.display.avatar_user_id.unwrap_or(id);
                                if let Some(rewritten) =
                                    crate::bancho::rewrite(&bytes, &profile.display, Some(id))
                                {
                                    bytes = rewritten;
                                }
                            }
                        } else if rewrite_bancho {
                            if let Some(id) = known_id {
                                if let Some(rewritten) =
                                    crate::bancho::rewrite(&bytes, &profile.display, Some(id))
                                {
                                    bytes = rewritten;
                                }
                            }
                        }
                        Body::from(bytes)
                    }
                    Err(err) => {
                        state.log.warn(format!("cannot buffer response: {err}"));
                        return error_response(
                            StatusCode::BAD_GATEWAY,
                            "osu!ST gateway: the response is too large to rewrite",
                        );
                    }
                }
            } else {
                Body::from_stream(upstream.bytes_stream())
            };

            let mut response = Response::new(body);
            *response.status_mut() = status;
            for (name, value) in headers {
                let value = if name == header::SET_COOKIE {
                    rewrite_set_cookie(&value)
                } else if name == header::LOCATION {
                    rewrite_location(&value, profile)
                } else {
                    value
                };
                response.headers_mut().append(name, value);
            }
            state.log.debug(format!(
                "{} {} -> {} {} ({} ms)",
                method,
                path_and_query,
                upstream_host,
                status.as_u16(),
                started.elapsed().as_millis()
            ));
            response
        }
        Err(err) => {
            state.log.warn(format!(
                "{} {} -> {} failed: {err}",
                method, path_and_query, upstream_host
            ));
            error_response(
                StatusCode::BAD_GATEWAY,
                "osu!ST gateway: upstream request failed",
            )
        }
    }
}

fn error_response(status: StatusCode, message: &'static str) -> Response {
    let mut response = Response::new(Body::from(message));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}
