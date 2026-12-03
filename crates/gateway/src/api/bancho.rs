use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bancho_protocol::messages::client::{
    AddFriend, ChangeAction, JoinChannel, LeaveChannel, PrivateChatMessage, PublicChatMessage,
    ReceiveUpdates, RemoveFriend, RequestAllPresences, RequestPresences, SetAwayMessage,
    UserStatsRequest,
};
use bancho_protocol::messages::server::{
    Alert, ChannelAutoJoin, ChannelInfo, ChannelInfoEnd, ChannelJoinSuccess, ChannelKick,
    ChatMessage, FriendsList, LoginResult, MainMenuIcon, ProtocolVersion, Restart, SilenceEnd,
    UserLogout, UserPrivileges,
};
use bancho_protocol::messages::{Message, MessageType};
use bancho_protocol::serde::{BinaryDeserialize, BinaryReader};
use bancho_protocol::structures::{Action, Country, IrcMessage, Mode};
use sqlx::SqlitePool;

use crate::models::{User, UserStats};
use crate::packets;
use crate::state::{AppState, Session};

pub async fn root_get() -> &'static str {
    "osu-local is running"
}

pub async fn root_post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(token) = headers
        .get("osu-token")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    {
        return poll(state, &token, body).await;
    }

    login(state, body).await
}

struct LoginData {
    username: String,
    password_md5: String,
    utc_offset: i8,
    pm_private: bool,
}

fn parse_login(body: &[u8]) -> Option<LoginData> {
    let text = std::str::from_utf8(body)
        .ok()?
        .trim_end_matches(['\n', '\r']);
    let mut parts = text.splitn(3, '\n');
    let username = parts.next()?.trim().to_string();
    let password_md5 = parts.next()?.trim().to_string();
    let remainder = parts.next().unwrap_or("");
    let mut fields = remainder.splitn(5, '|');
    let _osu_version = fields.next().unwrap_or("");
    let utc_offset = fields
        .next()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .map(|v| v.round() as i8)
        .unwrap_or(0);
    let _display_city = fields.next().unwrap_or("0");
    let _client_hashes = fields.next().unwrap_or("");
    let pm_private = fields.next().unwrap_or("0").trim() == "1";

    Some(LoginData {
        username,
        password_md5,
        utc_offset,
        pm_private,
    })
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

async fn session_stats(state: &AppState, session: &Session) -> UserStats {
    let mode = {
        let status = session.status.lock().await;
        if state.config.managed_local {
            status.local_score_mode()
        } else {
            status.mode as i64
        }
    };
    fetch_stats(&state.pool, session.user_id as i64, mode).await
}

async fn panel(state: &AppState, session: &Session) -> Vec<u8> {
    let stats = session_stats(state, session).await;
    packets::user_panel(session, &stats).await
}

async fn publish_selected_stats(state: &AppState, session: &Session, mode: i64) {
    let stats = fetch_stats(&state.pool, session.user_id as i64, mode).await;
    let status = session.status.lock().await;
    if status.local_score_mode() == mode {
        session
            .enqueue(&packets::stats_for_status(session, &status, &stats))
            .await;
    }
}

pub(super) async fn select_leaderboard(
    state: &AppState,
    session: &Session,
    checksum: &str,
    ruleset: i64,
    view: i64,
    mods: Option<i64>,
) {
    const VARIANT_MODS: u32 = (1 << 7) | (1 << 13);
    let mut status = session.status.lock().await;
    status.selected_map =
        crate::local_server::valid_checksum(checksum).then(|| checksum.to_owned());
    let Some(mods) = mods.and_then(|mods| u32::try_from(mods).ok()) else {
        return;
    };
    let Ok(ruleset) = Mode::try_from(ruleset as u8) else {
        return;
    };
    if status.has_active_play() {
        return;
    }
    let variant = if ruleset == Mode::Standard {
        mods & VARIANT_MODS
    } else {
        0
    };
    // Other leaderboard tabs may send zero even if a mod is selected.
    // Clear the variant from the same view that reported it, or from the
    // selected-mods tab where zero is explicitly the NoMod selection.
    if ruleset == status.mode
        && variant == 0
        && view != 2
        && status.leaderboard_mods_view != Some(view)
    {
        return;
    }
    let previous = status.local_score_mode();
    status.mode = ruleset;
    status.mods = (status.mods & !VARIANT_MODS) | variant;
    status.leaderboard_mods_view = (variant != 0).then_some(view);
    let mode = status.local_score_mode();
    drop(status);
    if mode != previous {
        publish_selected_stats(state, session, mode).await;
    }
}

pub(super) async fn publish_completed_score(
    state: &AppState,
    user_id: i32,
    map_md5: &str,
    mode: i64,
    passed: bool,
    stats: &UserStats,
) {
    let Some(session) = state.session_by_user(user_id).await else {
        return;
    };
    let mut status = session.status.lock().await;
    status.record_local_submission(map_md5, mode, passed);
    if status.local_score_mode() != mode {
        return;
    }
    session
        .enqueue(&packets::stats_for_status(&session, &status, stats))
        .await;
}

/// osu!stable reads the `cho-token` header unconditionally, even when the
/// login is rejected. bancho.py therefore always answers with a token-like
/// value; without it the client throws a NullReferenceException in its login
/// delegate and retries in a loop instead of showing the error message.
fn login_error(token: &str, message: &str) -> Response {
    let mut data = Message::serialize(Alert { message });
    data.extend(Message::serialize(LoginResult { user_id: -1 }));
    let mut response = (StatusCode::OK, data).into_response();
    if let Ok(value) = HeaderValue::from_str(token) {
        response.headers_mut().insert("cho-token", value);
    }
    response
}

pub(crate) async fn login(state: Arc<AppState>, body: Bytes) -> Response {
    let Some(data) = parse_login(&body) else {
        return login_error("invalid-request", "Please restart your osu! and try again.");
    };

    let user = sqlx::query_as::<_, User>(
        "SELECT * FROM users WHERE lower(safe_username) = lower(?) LIMIT 1",
    )
    .bind(data.username.to_lowercase().replace(' ', "_"))
    .fetch_optional(&state.pool)
    .await;

    let user = match user {
        Ok(Some(user)) => user,
        Ok(None) => {
            tracing::warn!(
                "login failed for {:?}: no such local account (create one in the manager)",
                data.username
            );
            return login_error(
                "incorrect-credentials",
                &format!(
                    "{}: Incorrect credentials (local accounts only).",
                    state.config.domain
                ),
            );
        }
        Err(err) => {
            tracing::error!("login query failed: {err}");
            return login_error("internal-error", "Internal server error.");
        }
    };

    let password_ok = bcrypt::verify(&data.password_md5, &user.password_hash).unwrap_or(false);
    if !password_ok {
        tracing::warn!(
            "login failed for {} (#{}): wrong password",
            user.username,
            user.id
        );
        return login_error(
            "incorrect-credentials",
            &format!("{}: Incorrect credentials.", state.config.domain),
        );
    }

    let country =
        Country::try_from_iso3166_2(&user.country.to_uppercase()).unwrap_or(Country::Unknown);
    let mode = Mode::try_from(user.preferred_mode as u8).unwrap_or(Mode::Standard);
    let token = format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    );

    let session = Arc::new(Session::new(
        token.clone(),
        user.id as i32,
        user.username.clone(),
        user.privileges as u32,
        country,
        data.utc_offset,
        mode,
        user.silence_end,
        data.pm_private,
    ));

    let friends: Vec<i32> = sqlx::query_scalar::<_, i64>(
        "SELECT user2 FROM relationships WHERE user1 = ? AND kind = 0",
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|id| id as i32)
    .collect();
    *session.friends.lock().await = friends.clone();

    sqlx::query("UPDATE users SET latest_activity = ? WHERE id = ?")
        .bind(chrono::Utc::now().timestamp())
        .bind(user.id)
        .execute(&state.pool)
        .await
        .ok();

    let mut privs = session.bancho_privileges();
    if state.config.managed_local && !state.config.local_supporter {
        privs.remove(bancho_protocol::structures::Privileges::Supporter);
    }
    let mut response_data = Message::serialize(ProtocolVersion { version: 19 });
    response_data.extend(Message::serialize(LoginResult {
        user_id: session.user_id,
    }));
    response_data.extend(Message::serialize(UserPrivileges { privileges: privs }));
    response_data.extend(Message::serialize(Alert {
        message: &state.config.welcome_message,
    }));

    let channels: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, topic FROM channels WHERE auto_join = 1 AND read_priv <= ? ORDER BY name",
    )
    .bind(user.privileges)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();

    {
        let mut joined = session.channels.lock().await;
        for (name, topic) in &channels {
            if state.config.managed_local && name == "#osu!ST" {
                response_data.extend(Message::serialize(ChannelAutoJoin {
                    name,
                    topic,
                    user_count: 1,
                }));
                joined.push(name.clone());
                continue;
            }
            response_data.extend(Message::serialize(ChannelInfo {
                name,
                topic,
                user_count: 1,
            }));
            joined.push(name.clone());
        }
    }
    response_data.extend(Message::serialize(ChannelInfoEnd));
    if state.config.managed_local {
        response_data.extend(Message::serialize(ChannelJoinSuccess { name: "#osu!ST" }));
    } else {
        response_data.extend(Message::serialize(MainMenuIcon::new(
            &state.config.menu_icon_url,
            &state.config.menu_onclick_url,
        )));
    }
    response_data.extend(Message::serialize(FriendsList::from(friends)));

    let remaining_silence = (session.silence_end - chrono::Utc::now().timestamp()).max(0);
    if remaining_silence > 0 {
        response_data.extend(Message::serialize(SilenceEnd {
            seconds_left: remaining_silence as u32,
        }));
    }

    response_data.extend(panel(&state, &session).await);
    if state.config.managed_local {
        if let Some(previous) = state.session_by_user(session.user_id).await {
            state.remove_session(&previous.token).await;
        }
    }
    state.add_session(session.clone()).await;

    // send everyone else to us, and us to everyone else
    let self_panel = panel(&state, &session).await;
    let others = state.online_sessions().await;
    let online_count = others.len();
    for other in others.iter() {
        if other.user_id == session.user_id {
            continue;
        }
        other.enqueue(&self_panel).await;
        response_data.extend(panel(&state, other).await);
    }

    tracing::info!("{} logged in ({} online)", session.username, online_count);

    let mut response = (StatusCode::OK, response_data).into_response();
    if let Ok(value) = HeaderValue::from_str(&token) {
        response.headers_mut().insert("cho-token", value);
    }
    response
}

fn keepalive_only(body: &[u8]) -> bool {
    const PING: [u8; 7] = [MessageType::Ping as u8, 0, 0, 0, 0, 0, 0];
    let packets = body.chunks_exact(PING.len());
    packets.remainder().is_empty() && packets.into_iter().all(|packet| packet == PING)
}

async fn poll(state: Arc<AppState>, token: &str, body: Bytes) -> Response {
    let Some(session) = state.session_by_token(token).await else {
        let mut data = Message::serialize(Alert {
            message: "Server has restarted, reconnecting.",
        });
        data.extend(Message::serialize(Restart { milliseconds: 0 }));
        return (StatusCode::OK, data).into_response();
    };

    if state.config.managed_local && keepalive_only(&body) {
        let mut data = session.wait_and_drain(Duration::from_millis(250)).await;
        for _ in body.chunks_exact(7) {
            data.extend(packets::pong());
        }
        return (StatusCode::OK, data).into_response();
    }

    let mut offset = 0usize;
    while offset + 7 <= body.len() {
        let message_id = u16::from_le_bytes([body[offset], body[offset + 1]]);
        let args_len = u32::from_le_bytes([
            body[offset + 3],
            body[offset + 4],
            body[offset + 5],
            body[offset + 6],
        ]) as usize;
        let payload_start = offset + 7;
        let payload_end = payload_start + args_len;
        if payload_end > body.len() {
            break;
        }
        let payload = &body[payload_start..payload_end];
        offset = payload_end;

        let Ok(message_type) = MessageType::try_from(message_id) else {
            continue;
        };
        if !handle_packet(&state, &session, message_type, payload).await {
            return (StatusCode::OK, Vec::new()).into_response();
        }
    }

    let data = session.drain().await;
    (StatusCode::OK, data).into_response()
}

async fn handle_packet(
    state: &Arc<AppState>,
    session: &Arc<Session>,
    message_type: MessageType,
    payload: &[u8],
) -> bool {
    let mut reader = BinaryReader::from(payload);

    match message_type {
        MessageType::Ping => {
            session.enqueue(&packets::pong()).await;
        }
        MessageType::Logout => {
            handle_logout(state, session).await;
            return false;
        }
        MessageType::ChangeAction => {
            if let Ok(packet) = ChangeAction::read_from(&mut reader) {
                let mut status = session.status.lock().await;
                let previous_mode = status.local_score_mode();
                let refresh_submission = matches!(status.action, Action::Submitting | Action::Ranking)
                    || packet.action.action == Action::Submitting;
                status.action = packet.action.action;
                status.info_text = packet.action.info_text.to_string();
                let checksum = packet.action.beatmap_md5;
                let map_changed = !checksum.eq_ignore_ascii_case(&status.map_md5)
                    && (crate::local_server::valid_checksum(checksum)
                        || crate::local_server::valid_checksum(&status.map_md5));
                if (map_changed || status.mode != packet.action.mode)
                    && status
                        .selected_map
                        .as_ref()
                        .is_some_and(|selected| !selected.eq_ignore_ascii_case(checksum))
                {
                    status.selected_map = None;
                }
                status.map_md5 = checksum.to_owned();
                status.mods = packet.action.mods.bits();
                status.mode = packet.action.mode;
                status.map_id = packet.action.beatmap_id;
                if state.config.managed_local {
                    status.local_action_changed();
                }
                let mode = status.local_score_mode();
                if mode != previous_mode {
                    status.leaderboard_mods_view = None;
                }
                drop(status);

                if state.config.managed_local && (mode != previous_mode || refresh_submission) {
                    publish_selected_stats(state, session, mode).await;
                }
                let panel = panel(&state, session).await;
                state.broadcast(&panel, Some(session.user_id)).await;
            }
        }
        MessageType::UpdateStatsRequest => {
            let panel = panel(&state, session).await;
            session.enqueue(&panel).await;
        }
        MessageType::UserStatsRequest => {
            if let Ok(packet) = UserStatsRequest::read_from(&mut reader) {
                for user_id in packet.user_ids.0 {
                    send_user_panel(state, session, user_id).await;
                }
            }
        }
        MessageType::RequestPresences => {
            if let Ok(packet) = RequestPresences::read_from(&mut reader) {
                for user_id in packet.user_ids.0 {
                    send_user_panel(state, session, user_id).await;
                }
            }
        }
        MessageType::RequestAllPresences => {
            let _ = RequestAllPresences::read_from(&mut reader);
            for other in state.online_sessions().await {
                let panel = panel(&state, &other).await;
                session.enqueue(&panel).await;
            }
        }
        MessageType::ReceiveUpdates => {
            if let Ok(_packet) = ReceiveUpdates::read_from(&mut reader) {
                for other in state.online_sessions().await {
                    let panel = panel(&state, &other).await;
                    session.enqueue(&panel).await;
                }
            }
        }
        MessageType::PublicChatMessage => {
            if let Ok(packet) = PublicChatMessage::read_from(&mut reader) {
                let target = packet.message.recipient.to_string();
                let text = packet.message.text.to_string();
                handle_public_chat(state, session, &target, &text).await;
            }
        }
        MessageType::PrivateChatMessage => {
            if let Ok(packet) = PrivateChatMessage::read_from(&mut reader) {
                let target = packet.message.recipient.to_string();
                let text = packet.message.text.to_string();
                handle_private_chat(state, session, &target, &text).await;
            }
        }
        MessageType::JoinChannel => {
            if let Ok(packet) = JoinChannel::read_from(&mut reader) {
                let name = packet.name.to_string();
                handle_join_channel(state, session, &name).await;
            }
        }
        MessageType::LeaveChannel => {
            if let Ok(packet) = LeaveChannel::read_from(&mut reader) {
                let name = packet.name.to_string();
                let mut channels = session.channels.lock().await;
                channels.retain(|c| c != &name);
                drop(channels);
                session
                    .enqueue(&Message::serialize(ChannelKick { name: &name }))
                    .await;
            }
        }
        MessageType::AddFriend => {
            if let Ok(packet) = AddFriend::read_from(&mut reader) {
                add_friend(state, session, packet.target_id).await;
            }
        }
        MessageType::RemoveFriend => {
            if let Ok(packet) = RemoveFriend::read_from(&mut reader) {
                remove_friend(state, session, packet.target_id).await;
            }
        }
        MessageType::SetAwayMessage => {
            if let Ok(packet) = SetAwayMessage::read_from(&mut reader) {
                let away = packet.message.text.trim() == "afk";
                let mut status = session.status.lock().await;
                if away {
                    status.action = bancho_protocol::structures::Action::AFK;
                } else if status.action == bancho_protocol::structures::Action::AFK {
                    status.action = bancho_protocol::structures::Action::Idle;
                }
            }
        }
        _ => {}
    }

    true
}

async fn send_user_panel(state: &Arc<AppState>, session: &Arc<Session>, user_id: i32) {
    if let Some(target) = state.session_by_user(user_id).await {
        let panel = panel(&state, &target).await;
        session.enqueue(&panel).await;
    }
}

async fn handle_logout(state: &Arc<AppState>, session: &Arc<Session>) {
    state.remove_session(&session.token).await;
    let packet = Message::serialize(UserLogout::new(session.user_id));
    state.broadcast(&packet, None).await;
    tracing::info!("{} logged out", session.username);
}

async fn handle_public_chat(
    state: &Arc<AppState>,
    session: &Arc<Session>,
    target: &str,
    text: &str,
) {
    if text.trim().is_empty() {
        return;
    }

    let command = text.split_whitespace().next().unwrap_or_default();
    if state.config.managed_local && command.eq_ignore_ascii_case("!status") {
        if target == "#osu!ST" {
            let argument = text.split_whitespace().nth(1);
            let target_map = {
                let status = session.status.lock().await;
                let active = status
                    .has_active_play()
                    .then_some(status.map_md5.as_str())
                    .filter(|md5| crate::local_server::valid_checksum(md5));
                match (status.selected_map.as_deref(), active) {
                    (Some(selected), Some(active)) if !selected.eq_ignore_ascii_case(active) => {
                        None
                    }
                    (selected, active) => selected.or(active).map(str::to_ascii_lowercase),
                }
            };
            let reply = if let Some(md5) = target_map {
                crate::local_server::map_status(state, &md5, argument).await
            } else {
                "Сначала открой лидерборд нужной сложности, затем повтори !status.".into()
            };
            let message = IrcMessage {
                sender: "osu!ST",
                text: &reply,
                recipient: target,
                sender_id: -1,
            };
            session
                .enqueue(&Message::serialize(ChatMessage(&message)))
                .await;
        }
        return;
    }
    if state.config.managed_local && command.eq_ignore_ascii_case("!help") && target != "#osu!ST" {
        return;
    }
    if let Some(reply) = run_command(state, session, text).await {
        let message = IrcMessage {
            sender: if state.config.managed_local {
                "osu!ST"
            } else {
                "osu-local"
            },
            text: &reply,
            recipient: target,
            sender_id: -1,
        };
        session
            .enqueue(&Message::serialize(ChatMessage(&message)))
            .await;
        return;
    }

    let members = session.channels.lock().await.clone();
    if target.starts_with('#') && !members.iter().any(|c| c == target) {
        return;
    }

    let message = IrcMessage {
        sender: &session.username,
        text,
        recipient: target,
        sender_id: session.user_id,
    };
    let packet = Message::serialize(ChatMessage(&message));

    for other in state.online_sessions().await {
        let channels = other.channels.lock().await;
        if channels.iter().any(|c| c == target) {
            drop(channels);
            other.enqueue(&packet).await;
        }
    }
}

async fn handle_private_chat(
    state: &Arc<AppState>,
    session: &Arc<Session>,
    target: &str,
    text: &str,
) {
    let target_session = state
        .online_sessions()
        .await
        .into_iter()
        .find(|other| other.username.eq_ignore_ascii_case(target));

    let Some(target_session) = target_session else {
        let message = IrcMessage {
            sender: "osu-local",
            text: "The user is not online.",
            recipient: &session.username,
            sender_id: -1,
        };
        session
            .enqueue(&Message::serialize(ChatMessage(&message)))
            .await;
        return;
    };

    let message = IrcMessage {
        sender: &session.username,
        text,
        recipient: &target_session.username,
        sender_id: session.user_id,
    };
    target_session
        .enqueue(&Message::serialize(ChatMessage(&message)))
        .await;
}

async fn run_command(state: &Arc<AppState>, session: &Arc<Session>, text: &str) -> Option<String> {
    let text = text.trim();
    let prefix = if text.starts_with('!') {
        '!'
    } else if text.starts_with('/') {
        '/'
    } else {
        return None;
    };

    let mut parts = text[1..].split_whitespace();
    let command = parts.next().unwrap_or("").to_lowercase();

    match command.as_str() {
        "help" if state.config.managed_local => Some("!status [ranked|approved|qualified|loved|pending|auto] (in #osu!ST), !stats, !roll [max], !online".to_string()),
        "help" => Some(
            "Commands: !help, !roll [max], !stats, !online; moderators: /rank [beatmap_id], /unrank [beatmap_id]".to_string(),
        ),
        "roll" => {
            let max = parts
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(100)
                .max(1);
            Some(format!("{} rolls {}.", session.username, rand::random::<u64>() % max + 1))
        }
        "online" => {
            let count = state.online_sessions().await.len();
            Some(format!("{count} player(s) online."))
        }
        "stats" => {
            let stats = session_stats(state, session).await;
            Some(format!(
                "{}: {:.2}pp | {:.2}% | {} plays | rank #{}",
                session.username, stats.pp, stats.acc, stats.plays, stats.rank
            ))
        }
        "rank" | "unrank" if state.config.managed_local => Some("Use !status in #osu!ST.".to_string()),
        "rank" if prefix == '/' || prefix == '!' => {
            Some(set_local_map_rank(state, session, parts.next(), 2).await)
        }
        "unrank" if prefix == '/' || prefix == '!' => {
            Some(set_local_map_rank(state, session, parts.next(), 0).await)
        }
        _ => Some(format!("Unknown command: {prefix}{command}")),
    }
}

async fn set_local_map_rank(
    state: &Arc<AppState>,
    session: &Arc<Session>,
    map_id_arg: Option<&str>,
    new_status: i64,
) -> String {
    if session.privileges & 2 == 0 {
        return "This command requires moderator privileges.".to_string();
    }

    let current = session.status.lock().await.clone();
    let md5 = if let Some(value) = map_id_arg {
        let Ok(id) = value.parse::<i64>() else {
            return "Usage: /rank [beatmap_id]".to_string();
        };
        sqlx::query_scalar::<_, String>(
            "SELECT md5 FROM maps WHERE akatsuki_id = ? OR id = ? \
             ORDER BY CASE WHEN akatsuki_id = ? THEN 0 ELSE 1 END LIMIT 1",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
    } else if !current.map_md5.is_empty() {
        Some(current.map_md5)
    } else if current.map_id > 0 {
        sqlx::query_scalar::<_, String>(
            "SELECT md5 FROM maps WHERE akatsuki_id = ? OR id = ? LIMIT 1",
        )
        .bind(current.map_id as i64)
        .bind(current.map_id as i64)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let Some(md5) = md5 else {
        return "No known beatmap. Open a map or provide its beatmap ID.".to_string();
    };
    let map: Option<(String, String, String)> =
        sqlx::query_as("SELECT artist, title, version FROM maps WHERE md5 = ? LIMIT 1")
            .bind(&md5)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
    let Some((artist, title, version)) = map else {
        return "Beatmap was not found in the local database.".to_string();
    };

    match sqlx::query("UPDATE maps SET status = ?, frozen = 1, status_checked_at = ? WHERE md5 = ?")
        .bind(new_status)
        .bind(chrono::Utc::now().timestamp())
        .bind(md5)
        .execute(&state.pool)
        .await
    {
        Ok(result) if result.rows_affected() > 0 => {
            let state = if new_status == 2 {
                "ranked"
            } else {
                "unranked"
            };
            format!("{artist} - {title} [{version}] set to {state} locally (Akatsuki sync frozen).")
        }
        Ok(_) => "Beatmap was not found in the local database.".to_string(),
        Err(error) => format!("Could not update beatmap status: {error}"),
    }
}

async fn handle_join_channel(state: &Arc<AppState>, session: &Arc<Session>, name: &str) {
    let accessible: Option<i64> =
        sqlx::query_scalar("SELECT read_priv FROM channels WHERE name = ?")
            .bind(name)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();

    let allowed =
        accessible.is_some_and(|priv_needed| (session.privileges as i64) & priv_needed != 0);
    if !allowed {
        session
            .enqueue(&Message::serialize(ChannelKick { name }))
            .await;
        return;
    }

    {
        let mut channels = session.channels.lock().await;
        if !channels.iter().any(|c| c == name) {
            channels.push(name.to_string());
        }
    }

    session
        .enqueue(&Message::serialize(ChannelJoinSuccess { name }))
        .await;
}

async fn add_friend(state: &Arc<AppState>, session: &Arc<Session>, target_id: i32) {
    if target_id == session.user_id {
        return;
    }
    sqlx::query("INSERT OR IGNORE INTO relationships (user1, user2, kind) VALUES (?, ?, 0)")
        .bind(session.user_id as i64)
        .bind(target_id as i64)
        .execute(&state.pool)
        .await
        .ok();
    update_friends(state, session).await;
}

async fn remove_friend(state: &Arc<AppState>, session: &Arc<Session>, target_id: i32) {
    sqlx::query("DELETE FROM relationships WHERE user1 = ? AND user2 = ? AND kind = 0")
        .bind(session.user_id as i64)
        .bind(target_id as i64)
        .execute(&state.pool)
        .await
        .ok();
    update_friends(state, session).await;
}

async fn update_friends(state: &Arc<AppState>, session: &Arc<Session>) {
    let friends: Vec<i32> = sqlx::query_scalar::<_, i64>(
        "SELECT user2 FROM relationships WHERE user1 = ? AND kind = 0",
    )
    .bind(session.user_id as i64)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|id| id as i32)
    .collect();
    *session.friends.lock().await = friends.clone();
    session
        .enqueue(&Message::serialize(FriendsList::from(friends)))
        .await;
}
