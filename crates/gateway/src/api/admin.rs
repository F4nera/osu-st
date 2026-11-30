//! Local administration API used by the desktop manager app.
//!
//! These endpoints are meant for a loopback-only deployment; optionally they
//! can be protected with the `ADMIN_TOKEN` environment variable (sent as the
//! `x-admin-token` header).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct AdminSession {
    pub user_id: i32,
    pub username: String,
    pub mode: u8,
    pub action: u8,
    pub info_text: String,
    pub map_md5: String,
    pub map_id: i32,
    pub login_time: i64,
}

#[derive(Debug, Serialize)]
pub struct AdminCounts {
    pub users: i64,
    pub maps: i64,
    pub map_sets: i64,
    pub scores: i64,
    pub replays: i64,
    pub online: i64,
}

#[derive(Debug, Serialize)]
pub struct AdminStatus {
    pub name: &'static str,
    pub version: &'static str,
    /// Bump when the manager must restart old gateway processes for a fix.
    pub gateway_contract: u32,
    /// Opaque hash of the per-server display settings loaded by this process.
    pub gateway_profile_revision: String,
    pub started_at: i64,
    pub uptime: i64,
    pub host: String,
    pub port: u16,
    pub domain: String,
    pub domains: Vec<String>,
    pub download_mirror: String,
    pub gateway_mode: bool,
    /// Whether this process exits together with the osu! client it was
    /// started for. The manager restarts a manual gateway before connecting
    /// the game so auto-shutdown is always active.
    pub auto_exit: bool,
    pub database_url: String,
    pub data_dir: String,
    pub beatmaps_dir: String,
    pub counts: AdminCounts,
    pub sessions: Vec<AdminSession>,
}

fn unauthorized() -> Response {
    StatusCode::UNAUTHORIZED.into_response()
}

fn token_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.config.admin_token.as_deref() else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    headers
        .get("x-admin-token")
        .and_then(|value| value.to_str().ok())
        .map(|value| value == expected)
        .unwrap_or(false)
}

pub async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !token_ok(&state, &headers) {
        return unauthorized();
    }

    let mut sessions = Vec::new();
    for session in state.online_sessions().await {
        let status = session.status.lock().await;
        sessions.push(AdminSession {
            user_id: session.user_id,
            username: session.username.clone(),
            mode: status.mode as u8,
            action: status.action as u8,
            info_text: status.info_text.clone(),
            map_md5: status.map_md5.clone(),
            map_id: status.map_id,
            login_time: session.login_time,
        });
    }
    sessions.sort_by(|a, b| a.username.to_lowercase().cmp(&b.username.to_lowercase()));

    let count = |sql: &'static str| {
        let pool = state.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap_or(0)
        }
    };

    let users = count("SELECT COUNT(*) FROM users").await;
    let maps = count("SELECT COUNT(*) FROM maps").await;
    let map_sets = count("SELECT COUNT(DISTINCT set_id) FROM maps").await;
    let scores = count("SELECT COUNT(*) FROM scores").await;
    let replays = count("SELECT COUNT(*) FROM replays").await;

    let now = chrono::Utc::now().timestamp();
    let config = &state.config;

    Json(AdminStatus {
        name: if config.gateway_mode {
            "osu-direct-gateway"
        } else {
            "osu-local"
        },
        version: env!("CARGO_PKG_VERSION"),
        gateway_contract: 10,
        gateway_profile_revision: config.gateway_profile_revision.clone(),
        started_at: state.started_at,
        uptime: now - state.started_at,
        host: config.host.clone(),
        port: config.port,
        domain: config.domain.clone(),
        domains: config.tls_domains.clone(),
        download_mirror: config.download_mirror.clone(),
        gateway_mode: config.gateway_mode,
        auto_exit: config.auto_exit,
        database_url: config.database_url.clone(),
        data_dir: config.data_dir.to_string_lossy().to_string(),
        beatmaps_dir: config.beatmaps_dir.to_string_lossy().to_string(),
        counts: AdminCounts {
            users,
            maps,
            map_sets,
            scores,
            replays,
            online: sessions.len() as i64,
        },
        sessions,
    })
    .into_response()
}
