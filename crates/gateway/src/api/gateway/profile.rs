//! Display-only local profile substitutions in Bancho response packets.

use std::collections::HashMap;
use std::io::Read;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderValue};
use axum::response::Response;

use crate::config::GatewayProfile;

use super::wire;

static PERSONALIZATION_LOGGED: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct LocalValues {
    rank: Option<String>,
    pp: Option<String>,
    accuracy: Option<String>,
    nickname: Option<String>,
}

#[derive(Default)]
struct LocalState {
    overrides: LocalValues,
    stats: Option<Vec<u8>>,
    presence: Option<Vec<u8>>,
}

type Sessions = HashMap<(String, i32), LocalState>;
static LOCAL: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);

fn local_key(profile: &GatewayProfile, user: i32) -> (String, i32) {
    (super::profile_key(profile).to_owned(), user)
}

pub(super) fn effective(profile: &GatewayProfile, user: Option<i32>) -> GatewayProfile {
    let mut result = profile.clone();
    let states = LOCAL.lock().unwrap();
    if let Some(state) = user.and_then(|id| states.get(&local_key(profile, id))) {
        for (field, value) in [
            (&mut result.local_rank, &state.overrides.rank),
            (&mut result.local_pp, &state.overrides.pp),
            (&mut result.local_accuracy, &state.overrides.accuracy),
            (&mut result.local_nickname, &state.overrides.nickname),
        ] {
            if let Some(value) = value {
                field.clone_from(value);
            }
        }
    }
    result
}

fn parse_local(argument: &str) -> Result<LocalValues, &'static str> {
    const USAGE: &str = "Использование: !local rank=1 pp=10000 acc=100 nick=Имя";
    let separator = |character: char| character.is_whitespace() || character == ',';
    let mut result = LocalValues::default();
    let mut remaining = argument.trim();
    if remaining.is_empty() {
        return Err(USAGE);
    }
    while !remaining.is_empty() {
        let (key, tail) = remaining.split_once('=').ok_or(USAGE)?;
        // A space starts a new field only when it precedes the next assignment.
        // Spaces inside a nickname are part of its value.
        let boundary = tail.split_once('=')
            .and_then(|(before, _)| before.trim_end().rfind(separator))
            .unwrap_or(tail.len());
        let (value, rest) = tail.split_at(boundary);
        remaining = rest.trim_start_matches(separator);
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().trim_end_matches(separator);
        let value = if key == "acc" {
            value.strip_suffix('%').unwrap_or(value).trim()
        } else {
            value
        };
        let (field, valid) = match key.as_str() {
            "rank" => (
                &mut result.rank,
                value.parse::<i32>().is_ok_and(|rank| rank >= 0),
            ),
            "pp" => (
                &mut result.pp,
                parse_number(value).is_some_and(|pp| (0.0..=65535.0).contains(&pp)),
            ),
            "acc" => (
                &mut result.accuracy,
                parse_number(value).is_some_and(|acc| (0.0..=100.0).contains(&acc)),
            ),
            "nick" => (
                &mut result.nickname,
                !value.is_empty()
                    && !value.contains('=')
                    && value.chars().count() <= 32
                    && !value.chars().any(char::is_control),
            ),
            _ => return Err("Доступные поля !local: rank, pp, acc, nick."),
        };
        if !valid || field.is_some() {
            return Err("Проверь значения !local. Rank ≥ 0, PP от 0 до 65535, точность от 0 до 100, ник до 32 символов.");
        }
        *field = Some(value.to_owned());
    }
    Ok(result)
}

/// Save only display overrides, then refresh from the last real packets when available.
pub(super) fn local_command(
    profile: &GatewayProfile,
    user: Option<i32>,
    argument: &str,
    forwarded: &mut Vec<u8>,
) -> Vec<u8> {
    let Some(user) = user else {
        return super::chat::chat_packet("Дождись входа на сервер и повтори !local.");
    };
    let requested = match parse_local(argument) {
        Ok(requested) => requested,
        Err(message) => return super::chat::chat_packet(message),
    };
    let (stats, presence) = {
        let mut states = LOCAL.lock().unwrap();
        let state = states.entry(local_key(profile, user)).or_default();
        if let Some(value) = requested.rank {
            state.overrides.rank = Some(value);
        }
        if let Some(value) = requested.pp {
            state.overrides.pp = Some(value);
        }
        if let Some(value) = requested.accuracy {
            state.overrides.accuracy = Some(value);
        }
        if let Some(value) = requested.nickname {
            state.overrides.nickname = Some(value);
        }
        (state.stats.clone(), state.presence.clone())
    };
    let profile = effective(profile, Some(user));
    let mut reply = super::chat::chat_packet("Локальные значения обновлены.");
    if let Some(stats) = stats {
        let stats = rewrite_user_stats(&stats, user, &profile).unwrap_or(stats);
        wire::append_packet(&mut reply, 11, 0, &stats);
    } else {
        wire::append_packet(forwarded, 3, 0, &[]);
    }
    if let Some(presence) = presence {
        let presence = rewrite_user_presence(&presence, user, &profile).unwrap_or(presence);
        wire::append_packet(&mut reply, 83, 0, &presence);
    }
    reply
}

pub(super) fn remember(profile: &GatewayProfile, user: Option<i32>, response: &[u8]) {
    let Some(user) = user else { return };
    if !wire::is_valid_stream(response) {
        return;
    }
    let mut states = LOCAL.lock().unwrap();
    for packet in wire::packets(response).flatten() {
        if packet.flags != 0
            || !matches!(packet.id, 11 | 83)
            || read_i32(packet.payload, 0) != Some(user)
        {
            continue;
        }
        let state = states.entry(local_key(profile, user)).or_default();
        let stored = if packet.id == 11 {
            &mut state.stats
        } else {
            &mut state.presence
        };
        *stored = Some(packet.payload.to_vec());
    }
}

pub(super) fn local_avatar_response(
    request_path: &str,
    profile: &GatewayProfile,
    current_user_id: Option<i32>,
) -> Option<Response> {
    let requested_user = request_path.trim_matches('/').parse::<i32>().ok()?;
    if requested_user <= 0 || current_user_id != Some(requested_user) {
        return None;
    }

    const MAX_AVATAR_BYTES: u64 = 8 * 1024 * 1024;
    let file = std::fs::File::open(&profile.local_avatar).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_AVATAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_AVATAR_BYTES {
        return None;
    }
    let content_type = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else {
        return None;
    };

    let mut response = Response::new(Body::from(bytes));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Some(response)
}

pub(super) fn personalize(
    response: &mut Vec<u8>,
    profile: &GatewayProfile,
    current_user_id: Option<i32>,
) {
    let Some(user_id) = current_user_id else {
        return;
    };
    let has_overrides = !profile.local_nickname.trim().is_empty()
        || parse_number(&profile.local_accuracy).is_some()
        || parse_number(&profile.local_pp).is_some()
        || parse_rank(&profile.local_rank).is_some();
    if !has_overrides {
        return;
    }
    if !wire::is_valid_stream(response) {
        tracing::warn!("left malformed Bancho response unchanged during profile personalization");
        return;
    }

    let mut output = Vec::with_capacity(response.len());
    let mut changed = false;
    for packet in wire::packets(response).flatten() {
        let replacement = if packet.flags == 0 {
            match packet.id {
                11 => rewrite_user_stats(packet.payload, user_id, profile),
                83 => rewrite_user_presence(packet.payload, user_id, profile),
                7 => rewrite_chat_sender(packet.payload, user_id, profile.local_nickname.trim()),
                _ => None,
            }
        } else {
            None
        };

        if let Some(payload) = replacement {
            if !wire::append_packet(&mut output, packet.id, packet.flags, &payload) {
                tracing::warn!("could not encode personalized Bancho packet; preserving response");
                return;
            }
            changed = true;
        } else {
            output.extend_from_slice(packet.raw);
        }
    }

    if changed {
        *response = output;
        if !PERSONALIZATION_LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!("applied local profile overrides to the authenticated player's packets");
        }
    }
}

fn rewrite_user_presence(
    payload: &[u8],
    user_id: i32,
    profile: &GatewayProfile,
) -> Option<Vec<u8>> {
    if read_i32(payload, 0)? != user_id {
        return None;
    }
    let mut cursor = 4;
    let old_name = wire::read_osu_string(payload, &mut cursor)?;
    let name_end = cursor;
    let _timezone = take_range(payload, &mut cursor, 1)?;
    let _country = take_range(payload, &mut cursor, 1)?;
    let _mode_and_privileges = take_range(payload, &mut cursor, 1)?;
    let _longitude = take_range(payload, &mut cursor, 4)?;
    let _latitude = take_range(payload, &mut cursor, 4)?;
    let global_rank = take_range(payload, &mut cursor, 4)?;
    if cursor != payload.len() {
        return None;
    }
    let rank_tail_offset = global_rank.start.checked_sub(name_end)?;

    let nickname = profile.local_nickname.trim();
    let new_name = if nickname.is_empty() || nickname == old_name {
        old_name
    } else {
        nickname
    };
    let rank = parse_rank(&profile.local_rank);
    if new_name == old_name && rank.is_none() {
        return None;
    }

    let mut rewritten = Vec::with_capacity(payload.len() + new_name.len());
    rewritten.extend_from_slice(&payload[..4]);
    wire::write_osu_string(new_name, &mut rewritten);
    rewritten.extend_from_slice(&payload[name_end..]);
    if let Some(rank) = rank {
        let rank_start = rewritten.len().checked_sub(payload.len() - name_end)?;
        let offset = rank_start.checked_add(rank_tail_offset)?;
        let end = offset.checked_add(4)?;
        rewritten
            .get_mut(offset..end)?
            .copy_from_slice(&rank.to_le_bytes());
    }
    Some(rewritten)
}

fn rewrite_chat_sender(payload: &[u8], user_id: i32, nickname: &str) -> Option<Vec<u8>> {
    if nickname.is_empty() {
        return None;
    }
    let mut cursor = 0;
    let sender = wire::read_osu_string(payload, &mut cursor)?;
    let sender_end = cursor;
    wire::read_osu_string(payload, &mut cursor)?;
    wire::read_osu_string(payload, &mut cursor)?;
    if cursor.checked_add(4)? != payload.len()
        || read_i32(payload, cursor)? != user_id
        || sender == nickname
    {
        return None;
    }
    let mut rewritten = Vec::with_capacity(payload.len() + nickname.len());
    wire::write_osu_string(nickname, &mut rewritten);
    rewritten.extend_from_slice(&payload[sender_end..]);
    Some(rewritten)
}

fn rewrite_user_stats(payload: &[u8], user_id: i32, profile: &GatewayProfile) -> Option<Vec<u8>> {
    if read_i32(payload, 0)? != user_id {
        return None;
    }
    let mut cursor = 5; // user id followed by the action byte
    wire::read_osu_string(payload, &mut cursor)?;
    wire::read_osu_string(payload, &mut cursor)?;
    let _mods = take_range(payload, &mut cursor, 4)?;
    let _mode = take_range(payload, &mut cursor, 1)?;
    let _beatmap_id = take_range(payload, &mut cursor, 4)?;
    let _ranked_score = take_range(payload, &mut cursor, 8)?;
    let accuracy_range = take_range(payload, &mut cursor, 4)?;
    let _plays = take_range(payload, &mut cursor, 4)?;
    let _total_score = take_range(payload, &mut cursor, 8)?;
    let global_rank_range = take_range(payload, &mut cursor, 4)?;
    let performance_range = take_range(payload, &mut cursor, 2)?;
    if cursor != payload.len() {
        return None;
    }

    let local_accuracy = parse_number(&profile.local_accuracy);
    let local_pp = parse_number(&profile.local_pp);
    let local_rank = parse_rank(&profile.local_rank);
    if local_accuracy.is_none() && local_pp.is_none() && local_rank.is_none() {
        return None;
    }

    let mut rewritten = payload.to_vec();
    if let Some(accuracy) = local_accuracy {
        let value = (accuracy.clamp(0.0, 100.0) / 100.0) as f32;
        rewritten[accuracy_range].copy_from_slice(&value.to_le_bytes());
    }
    if let Some(pp) = local_pp {
        let value = pp.round().clamp(0.0, f64::from(u16::MAX)) as u16;
        rewritten[performance_range].copy_from_slice(&value.to_le_bytes());
    }
    if let Some(rank) = local_rank {
        rewritten[global_rank_range].copy_from_slice(&rank.to_le_bytes());
    }
    Some(rewritten)
}

fn read_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    Some(i32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn take_range(bytes: &[u8], cursor: &mut usize, length: usize) -> Option<Range<usize>> {
    let start = *cursor;
    let end = start.checked_add(length)?;
    bytes.get(start..end)?;
    *cursor = end;
    Some(start..end)
}

fn parse_rank(value: &str) -> Option<i32> {
    value
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|rank| *rank >= 0)
        .map(|rank| rank.min(i64::from(i32::MAX)) as i32)
}

fn parse_number(value: &str) -> Option<f64> {
    let normalized = value.trim().replace(',', ".");
    if normalized.is_empty() {
        return None;
    }
    normalized
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_values_refresh_only_the_authenticated_players_stats() {
        let profile = GatewayProfile {
            id: "local-command-test".into(),
            ..Default::default()
        };
        let user = 482i32;
        let mut raw = user.to_le_bytes().to_vec();
        raw.extend_from_slice(&[0; 42]);
        let mut packet = Vec::new();
        wire::append_packet(&mut packet, 11, 0, &raw);
        remember(&profile, Some(user), &packet);
        let mut forwarded = Vec::new();
        let reply = local_command(
            &profile,
            Some(user),
            "rank=1 nick=Local Alias pp = 10000 acc = 100%",
            &mut forwarded,
        );
        assert!(forwarded.is_empty());
        let stats = wire::packets(&reply)
            .flatten()
            .find(|packet| packet.id == 11)
            .unwrap()
            .payload;
        assert_eq!(f32::from_le_bytes(stats[24..28].try_into().unwrap()), 1.0);
        assert_eq!(i32::from_le_bytes(stats[40..44].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(stats[44..46].try_into().unwrap()), 10000);
        assert_eq!(effective(&profile, Some(user)).local_nickname, "Local Alias");
        assert!(effective(&profile, Some(user + 1)).local_pp.is_empty());
        assert!(parse_local("rank=5, acc=101").is_err());
        let legacy = parse_local("rank=5, acc = 97%, nick=Old Alias").unwrap();
        assert_eq!(legacy.accuracy.as_deref(), Some("97"));
        assert_eq!(legacy.nickname.as_deref(), Some("Old Alias"));
        assert!(parse_local("rank=1 rank=2").is_err());
    }

    #[test]
    fn substitutes_presence_nickname_with_the_stable_packet_layout() {
        let profile = GatewayProfile {
            local_nickname: "Alias".into(),
            ..Default::default()
        };
        let mut payload = 42i32.to_le_bytes().to_vec();
        wire::write_osu_string("Player", &mut payload);
        let tail = [0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
        payload.extend_from_slice(&tail);
        let rewritten = rewrite_user_presence(&payload, 42, &profile).unwrap();
        let mut cursor = 4;
        assert_eq!(
            wire::read_osu_string(&rewritten, &mut cursor),
            Some("Alias")
        );
        assert_eq!(&rewritten[cursor..], &tail);
        assert!(rewrite_user_presence(&payload, 43, &profile).is_none());
    }
}
