use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use st_core::mirrors::{expand, MirrorId};

use super::wire;

const MAX_LINKS: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(4);
static ROOMS: LazyLock<Mutex<HashMap<String, Room>>> = LazyLock::new(Mutex::default);
static NEXT_ROOM: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, PartialEq, Eq)]
struct Map {
    id: i32,
    checksum: String,
}

impl Map {
    fn checksum(&self) -> Option<&str> {
        (self.checksum.len() == 32 && self.checksum.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(self.checksum.as_str())
    }
}

struct Room {
    id: u16,
    session: u64,
    map: Map,
    last_lookup: Option<Instant>,
}

pub(super) fn is_room_channel(channel: &str) -> bool {
    channel == "#multiplayer" || room_channel_id(channel).is_some()
}

fn room_channel_id(channel: &str) -> Option<u16> {
    channel
        .strip_prefix("#multi_")
        .or_else(|| channel.strip_prefix("#mp_"))?
        .parse()
        .ok()
}

fn read_match(payload: &[u8]) -> Option<(u16, Map)> {
    let id = u16::from_le_bytes(payload.get(..2)?.try_into().ok()?);
    // Lobby ID, two flags, and a four-byte mod bitmask precede the strings.
    let mut cursor = 8;
    for _ in 0..3 {
        wire::read_osu_string(payload, &mut cursor)?;
    }
    let map = i32::from_le_bytes(payload.get(cursor..cursor + 4)?.try_into().ok()?);
    cursor += 4;
    let checksum = wire::read_osu_string(payload, &mut cursor)?.to_ascii_lowercase();
    Some((id, Map { id: map, checksum }))
}

pub(super) fn clear(profile: &str) {
    ROOMS.lock().unwrap().remove(profile);
}

pub(super) fn observe_client(profile: &str, bytes: &[u8]) {
    if wire::is_valid_stream(bytes)
        && wire::packets(bytes)
            .flatten()
            .any(|packet| packet.flags == 0 && matches!(packet.id, 2 | 31 | 32 | 33))
    {
        clear(profile);
    }
}

pub(super) fn observe_server(profile: &str, bytes: &[u8]) {
    if !wire::is_valid_stream(bytes) {
        return;
    }
    let mut rooms = ROOMS.lock().unwrap();
    for packet in wire::packets(bytes)
        .flatten()
        .filter(|packet| packet.flags == 0)
    {
        match packet.id {
            36 => {
                if let Some((id, map)) = read_match(packet.payload) {
                    rooms.insert(
                        profile.to_owned(),
                        Room {
                            id,
                            session: NEXT_ROOM.fetch_add(1, Ordering::Relaxed),
                            map,
                            last_lookup: None,
                        },
                    );
                }
            }
            26 | 46 => {
                if let (Some((id, map)), Some(room)) =
                    (read_match(packet.payload), rooms.get_mut(profile))
                {
                    if room.id == id {
                        room.map = map;
                    }
                }
            }
            28 => {
                if let Ok(id) = <[u8; 4]>::try_from(packet.payload) {
                    if rooms
                        .get(profile)
                        .is_some_and(|room| i32::from(room.id) == i32::from_le_bytes(id))
                    {
                        rooms.remove(profile);
                    }
                }
            }
            37 | 86 => {
                rooms.remove(profile);
            }
            64 => {
                let mut cursor = 0;
                if let Some(id) =
                    wire::read_osu_string(packet.payload, &mut cursor).and_then(room_channel_id)
                {
                    if rooms.get(profile).is_none_or(|room| room.id != id) {
                        rooms.insert(
                            profile.to_owned(),
                            Room {
                                id,
                                session: NEXT_ROOM.fetch_add(1, Ordering::Relaxed),
                                map: Map {
                                    id: -1,
                                    checksum: String::new(),
                                },
                                last_lookup: None,
                            },
                        );
                    }
                }
            }
            66 => {
                let mut cursor = 0;
                if let (Some(channel), Some(room)) = (
                    wire::read_osu_string(packet.payload, &mut cursor),
                    rooms.get(profile),
                ) {
                    if channel == "#multiplayer" || room_channel_id(channel) == Some(room.id) {
                        rooms.remove(profile);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) async fn links(
    profile: &str,
    channel: &str,
    argument: &str,
) -> Result<Vec<String>, &'static str> {
    let explicit_id = if argument.is_empty() {
        None
    } else {
        Some(
            argument
                .parse::<u32>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or("Использование: !mirror или !mirror ID_набора.")?,
        )
    };
    let (session, map) = {
        let mut rooms = ROOMS.lock().unwrap();
        let room = rooms
            .get_mut(profile)
            .filter(|room| channel == "#multiplayer" || room_channel_id(channel) == Some(room.id))
            .ok_or("Войди в мультиплеерную комнату и повтори !mirror.")?;
        if explicit_id.is_none() && room.map.id <= 0 && room.map.checksum().is_none() {
            return Err("В комнате нет карты. Можно указать ID набора: !mirror ID_набора.");
        }
        if room
            .last_lookup
            .is_some_and(|last| last.elapsed() < Duration::from_secs(6))
        {
            return Err("Подожди несколько секунд перед повторным !mirror.");
        }
        room.last_lookup = Some(Instant::now());
        (room.session, room.map.clone())
    };
    let cached_set = crate::api::bancho_scores::selected_map(profile)
        .filter(|selected| !map.checksum.is_empty() && selected.checksum == map.checksum)
        .and_then(|selected| u32::try_from(selected.set_id).ok())
        .filter(|id| *id > 0);
    let lookup_map = map.clone();
    let messages = tokio::task::spawn_blocking(move || {
        let set = explicit_id
            .or(cached_set)
            .or_else(|| lookup_set(&lookup_map))
            .ok_or(
                "Не удалось найти набор для этой сложности. Укажи ID набора: !mirror ID_набора.",
            )?;
        Ok::<_, &'static str>(probe(set))
    })
    .await
    .map_err(|_| "Проверка зеркал завершилась с ошибкой.")??;
    let same_room =
        ROOMS.lock().unwrap().get(profile).is_some_and(|room| {
            room.session == session && (explicit_id.is_some() || room.map == map)
        });
    if !same_room {
        return Err("Комната или карта изменилась. Повтори !mirror.");
    }
    if messages.is_empty() {
        return Err("Ни одно зеркало не подтвердило доступность архива.");
    }
    Ok(messages)
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .https_only(true)
            .timeout(TIMEOUT)
            .redirects(3)
            .user_agent("osu!ST/0.1 (multiplayer mirror links)")
            .build()
    })
}

#[derive(Deserialize)]
struct BeatmapSet {
    #[serde(rename = "SetID")]
    id: u32,
}

fn lookup_set(map: &Map) -> Option<u32> {
    if map.id > 0 {
        if let Some(id) = lookup_set_path(&format!("b/{}/set", map.id)) {
            return Some(id);
        }
    }
    lookup_set_path(&format!("md5/{}/set", map.checksum()?))
}

fn lookup_set_path(path: &str) -> Option<u32> {
    let url = format!("https://mirror.hinamizawa.ai/api/{path}");
    let response = agent()
        .get(&url)
        .set("Accept", "application/json")
        .call()
        .ok()?;
    let set: BeatmapSet = serde_json::from_reader(response.into_reader().take(256 * 1024)).ok()?;
    (set.id > 0).then_some(set.id)
}

fn probe(set_id: u32) -> Vec<String> {
    std::thread::scope(|scope| {
        let workers: Vec<_> = MirrorId::ALL
            .into_iter()
            .filter(|mirror| !mirror.template().is_empty())
            .map(|mirror| {
                scope.spawn(move || {
                    let url = expand(mirror.template(), set_id, false);
                    let response = agent()
                        .get(&url)
                        .set("Range", "bytes=0-3")
                        .set("Accept-Encoding", "identity")
                        .call()
                        .ok()?;
                    if !matches!(response.status(), 200 | 206)
                        || !archive_header(response.into_reader())
                    {
                        return None;
                    }
                    Some(format!("{} - [{url} скачать]", mirror.label()))
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().ok().flatten())
            .take(MAX_LINKS)
            .collect()
    })
}

fn archive_header(mut input: impl Read) -> bool {
    let mut signature = [0; 4];
    input.read_exact(&mut signature).is_ok() && signature == *b"PK\x03\x04"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_packet(packet: u16, room: u16, map: i32) -> Vec<u8> {
        let mut payload = room.to_le_bytes().to_vec();
        payload.extend_from_slice(&[0; 6]);
        for value in ["Room", "", "Beatmap"] {
            wire::write_osu_string(value, &mut payload);
        }
        payload.extend_from_slice(&map.to_le_bytes());
        wire::write_osu_string("ABCD", &mut payload);
        let mut bytes = Vec::new();
        wire::append_packet(&mut bytes, packet, 0, &payload);
        bytes
    }

    #[test]
    fn only_tracks_the_joined_room() {
        let profile = "mirror-room-test";
        observe_server(profile, &map_packet(26, 4, 111));
        assert!(!ROOMS.lock().unwrap().contains_key(profile));
        observe_server(profile, &map_packet(36, 4, 222));
        observe_server(profile, &map_packet(26, 5, 333));
        assert_eq!(ROOMS.lock().unwrap()[profile].map.id, 222);
        observe_server(profile, &map_packet(26, 4, 444));
        assert_eq!(ROOMS.lock().unwrap()[profile].map.id, 444);

        let mut leave = Vec::new();
        wire::append_packet(&mut leave, 33, 0, &[]);
        observe_client(profile, &leave);
        assert!(!ROOMS.lock().unwrap().contains_key(profile));
    }

    #[test]
    fn recognizes_archive_bytes_and_the_mirror_set_identifier() {
        assert!(archive_header(&b"PK\x03\x04extra"[..]));
        assert!(!archive_header(&b"<html>"[..]));
        assert!(!archive_header(&b"PK"[..]));
        let set: BeatmapSet = serde_json::from_str(r#"{"SetID":332532}"#).unwrap();
        assert_eq!(set.id, 332532);
    }
}
