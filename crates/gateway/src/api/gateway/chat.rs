//! Direction-aware chat packet rewrites for local map links and !pp.

use crate::config::GatewayProfile;
use bancho_protocol::messages::server::{ChannelAutoJoin, ChannelJoinSuccess};
use bancho_protocol::messages::Message;
use std::collections::HashSet;

use super::wire;

#[derive(Clone, Copy)]
pub(super) struct PpOptions {
    pub accuracy: Option<f64>,
    pub mods: Option<u32>,
}

pub(super) struct PpCommand {
    pub options: Result<PpOptions, ()>,
    pub with: bool,
}

pub(super) const CHANNEL: &str = "#osu!ST";

pub(super) enum Command {
    Pp(PpCommand),
    Train(String),
    Profile(String),
    Mirror(MirrorCommand),
    Local(String),
    Help,
    Unknown,
    Join,
}

pub(super) struct MirrorCommand {
    pub channel: String,
    pub argument: String,
    sender: Option<(String, [u8; 4])>,
}

impl MirrorCommand {
    pub fn destination(&self) -> &str {
        if self.channel.eq_ignore_ascii_case(CHANNEL) {
            "#multiplayer"
        } else {
            &self.channel
        }
    }

    pub fn append_message(&self, text: &str, outgoing: &mut Vec<u8>) {
        let mut payload = Vec::new();
        let (sender, sender_id) = self
            .sender
            .as_ref()
            .map_or(("", [0; 4]), |(sender, id)| (sender.as_str(), *id));
        wire::write_osu_string(sender, &mut payload);
        wire::write_osu_string(text, &mut payload);
        wire::write_osu_string(self.destination(), &mut payload);
        payload.extend_from_slice(&sender_id);
        wire::append_packet(outgoing, 1, 0, &payload);
    }
}

pub(super) fn open_channel() -> Vec<u8> {
    let mut packets = Message::serialize(ChannelAutoJoin {
        name: CHANNEL,
        topic: "osu!ST · !help — список команд",
        user_count: 1,
    });
    packets.extend(join_channel());
    packets
}

pub(super) fn join_channel() -> Vec<u8> {
    Message::serialize(ChannelJoinSuccess { name: CHANNEL })
}

struct ChatPayload<'a> {
    sender: &'a str,
    text: &'a str,
    recipient: &'a str,
    sender_id: &'a [u8],
}

/// Rewrites only server-originated chat messages (Bancho packet 7).
pub(super) fn rewrite_server_messages(bytes: &[u8], profile: &GatewayProfile) -> Vec<u8> {
    transform_messages(bytes, profile, Direction::ServerToClient, false).0
}

/// Rewrites client chat links and extracts local PP commands.
pub(super) fn process_client_messages(
    bytes: &[u8],
    profile: &GatewayProfile,
) -> (Vec<u8>, Vec<Command>) {
    transform_messages(bytes, profile, Direction::ClientToServer, false)
}

pub(super) fn process_local_messages(
    bytes: &[u8],
    profile: &GatewayProfile,
) -> (Vec<u8>, Vec<Command>) {
    transform_messages(bytes, profile, Direction::ClientToServer, true)
}

#[derive(Clone, Copy)]
enum Direction {
    ClientToServer,
    ServerToClient,
}

fn transform_messages(
    bytes: &[u8],
    profile: &GatewayProfile,
    direction: Direction,
    local: bool,
) -> (Vec<u8>, Vec<Command>) {
    if !wire::is_valid_stream(bytes) {
        tracing::warn!("left malformed Bancho packet stream unchanged");
        return (bytes.to_vec(), Vec::new());
    }

    let mut output = Vec::with_capacity(bytes.len());
    let mut commands = Vec::new();
    let mut changed = false;

    for packet in wire::packets(bytes).flatten() {
        let from_client = matches!(direction, Direction::ClientToServer);
        if from_client && packet.flags == 0 && matches!(packet.id, 63 | 78) {
            let mut cursor = 0;
            if wire::read_osu_string(packet.payload, &mut cursor)
                .is_some_and(|name| name.eq_ignore_ascii_case(CHANNEL))
                && cursor == packet.payload.len()
            {
                if packet.id == 63 {
                    commands.push(Command::Join);
                }
                changed = true;
                continue;
            }
        }
        let is_chat_packet = match direction {
            Direction::ClientToServer => matches!(packet.id, 1 | 25),
            Direction::ServerToClient => packet.id == 7,
        };
        if packet.flags != 0 || !is_chat_packet {
            output.extend_from_slice(packet.raw);
            continue;
        }

        let chat = parse_chat_payload(packet.payload);
        if from_client {
            let message = chat
                .as_ref()
                .map(|chat| (chat.sender, chat.text, chat.recipient))
                .or_else(|| parse_compact_message(packet.id, packet.payload));
            if let Some((_, text, recipient)) = message.filter(|(_, _, recipient)| {
                recipient.eq_ignore_ascii_case(CHANNEL)
                    || (packet.id == 1 && super::mirror::is_room_channel(recipient))
            }) {
                let text = text.trim();
                let (keyword, argument) =
                    text.split_once(char::is_whitespace).unwrap_or((text, ""));
                if keyword.eq_ignore_ascii_case("!mirror") {
                    commands.push(Command::Mirror(MirrorCommand {
                        channel: recipient.to_owned(),
                        argument: argument.trim().to_owned(),
                        sender: chat.as_ref().and_then(|chat| {
                            Some((chat.sender.to_owned(), chat.sender_id.try_into().ok()?))
                        }),
                    }));
                    changed = true;
                    continue;
                }
            }
            if let Some((_, text, _)) =
                message.filter(|(_, _, recipient)| recipient.eq_ignore_ascii_case(CHANNEL))
            {
                let text = text.trim();
                let (keyword, argument) =
                    text.split_once(char::is_whitespace).unwrap_or((text, ""));
                let with = keyword.eq_ignore_ascii_case("!with");
                let command = if with || keyword.eq_ignore_ascii_case("!pp") {
                    let options = if with {
                        let mods = text
                            .trim()
                            .split_once(char::is_whitespace)
                            .and_then(|(_, value)| parse_mod_string(value.trim().trim_matches('"')))
                            .ok_or(());
                        mods.map(|mods| PpOptions {
                            accuracy: None,
                            mods: Some(mods),
                        })
                    } else {
                        parse_pp_options(text)
                    };
                    Command::Pp(PpCommand { options, with })
                } else if keyword.eq_ignore_ascii_case("!train") || keyword.eq_ignore_ascii_case("!trainer") {
                    Command::Train(argument.trim().to_owned())
                } else if keyword.eq_ignore_ascii_case("!profile") {
                    Command::Profile(argument.trim().to_owned())
                } else if keyword.eq_ignore_ascii_case("!local") {
                    Command::Local(argument.trim().to_owned())
                } else if keyword.eq_ignore_ascii_case("!help") {
                    Command::Help
                } else {
                    if local {
                        output.extend_from_slice(packet.raw);
                        continue;
                    }
                    Command::Unknown
                };
                commands.push(command);
                changed = true;
                continue;
            }
        }
        let Some(chat) = chat else {
            output.extend_from_slice(packet.raw);
            continue;
        };

        let rewritten_text = rewrite_map_links(chat.text, profile, direction);
        if rewritten_text == chat.text {
            output.extend_from_slice(packet.raw);
            continue;
        }

        let mut payload = Vec::with_capacity(packet.payload.len() + rewritten_text.len());
        wire::write_osu_string(chat.sender, &mut payload);
        wire::write_osu_string(&rewritten_text, &mut payload);
        wire::write_osu_string(chat.recipient, &mut payload);
        payload.extend_from_slice(chat.sender_id);
        if !wire::append_packet(&mut output, packet.id, packet.flags, &payload) {
            tracing::warn!("could not encode rewritten Bancho chat packet; preserving request");
            return (bytes.to_vec(), Vec::new());
        }
        changed = true;
    }

    if !changed {
        (bytes.to_vec(), Vec::new())
    } else {
        (output, commands)
    }
}

fn parse_chat_payload(payload: &[u8]) -> Option<ChatPayload<'_>> {
    let mut cursor = 0;
    let sender = wire::read_osu_string(payload, &mut cursor)?;
    let text = wire::read_osu_string(payload, &mut cursor)?;
    let recipient = wire::read_osu_string(payload, &mut cursor)?;
    let sender_id_end = cursor.checked_add(4)?;
    let sender_id = payload.get(cursor..sender_id_end)?;
    (sender_id_end == payload.len()).then_some(ChatPayload {
        sender,
        text,
        recipient,
        sender_id,
    })
}

fn parse_compact_message(id: u16, payload: &[u8]) -> Option<(&str, &str, &str)> {
    let mut cursor = 0;
    let first = wire::read_osu_string(payload, &mut cursor)?;
    let second = wire::read_osu_string(payload, &mut cursor)?;
    if cursor != payload.len() {
        return None;
    }
    match id {
        1 => Some(("", first, second)),
        25 => Some(("", second, first)),
        _ => None,
    }
}

fn rewrite_map_links(message: &str, profile: &GatewayProfile, direction: Direction) -> String {
    let local_domain = profile.domain.trim().trim_end_matches('.');
    let local_host = format!("osu.{local_domain}");
    let upstream = profile
        .upstream_domain
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if local_host.len() <= 4 || upstream.is_empty() {
        return message.to_owned();
    }

    let upstream_host = if upstream == "ppy.sh" {
        "osu.ppy.sh".to_owned()
    } else {
        format!("osu.{upstream}")
    };

    let (mut source_hosts, target_host) = match direction {
        Direction::ClientToServer => (
            vec![local_host.clone(), local_domain.to_owned()],
            upstream_host,
        ),
        Direction::ServerToClient => {
            let mut hosts = vec![upstream_host, "osu.ppy.sh".to_owned(), upstream];
            hosts.sort_by_key(|host| std::cmp::Reverse(host.len()));
            hosts.dedup();
            (hosts, local_host)
        }
    };

    let mut rewritten = message.to_owned();
    source_hosts.sort_by_key(|host| std::cmp::Reverse(host.len()));
    source_hosts.dedup();
    for source_host in source_hosts {
        if source_host.trim().is_empty() {
            continue;
        }
        rewritten = replace_map_host(&rewritten, &source_host, &target_host);
    }
    rewritten
}

fn replace_map_host(message: &str, source_host: &str, target_host: &str) -> String {
    let mut output = message.to_owned();
    for scheme in ["https://", "http://"] {
        let source = format!("{scheme}{source_host}/beatmapsets/");
        let target = format!("{scheme}{target_host}/beatmapsets/");
        output = replace_ascii_case_insensitive(&output, &source, &target);
    }
    output
}

fn replace_ascii_case_insensitive(value: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return value.to_owned();
    }
    let lower_value = value.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;

    while cursor <= value.len() {
        let Some(relative) = lower_value[cursor..].find(&lower_needle) else {
            break;
        };
        let start = cursor + relative;
        let end = start + needle.len();
        output.push_str(&value[cursor..start]);
        output.push_str(replacement);
        cursor = end;
    }
    output.push_str(&value[cursor..]);
    output
}

fn parse_pp_options(command: &str) -> Result<PpOptions, ()> {
    let mut accuracy = None;
    let mut mod_parts = Vec::new();
    for argument in command.split_whitespace().skip(1) {
        let number = argument.trim_end_matches('%');
        if let Ok(value) = number.parse::<f64>() {
            if !value.is_finite() || !(1.0..=100.0).contains(&value) || accuracy.is_some() {
                return Err(());
            }
            accuracy = Some(value);
        } else {
            mod_parts.push(argument);
        }
    }

    let mods = if !mod_parts.is_empty() {
        Some(parse_mod_string(&mod_parts.join("")).ok_or(())?)
    } else if accuracy.is_none() {
        Some(0)
    } else {
        None
    };
    Ok(PpOptions { accuracy, mods })
}

fn parse_mod_string(input: &str) -> Option<u32> {
    let normalized: String = input
        .chars()
        .filter(|character| !character.is_whitespace() && !matches!(character, '+' | ',' | '_'))
        .flat_map(char::to_lowercase)
        .collect();
    if normalized == "nm" {
        return Some(0);
    }

    const MODS: [(&str, u32); 14] = [
        ("nf", 1),
        ("ez", 2),
        ("td", 4),
        ("hd", 8),
        ("hr", 16),
        ("sd", 32),
        ("dt", 64),
        ("rx", 128),
        ("ht", 256),
        ("nc", 512 | 64),
        ("fl", 1024),
        ("ap", 8192),
        ("so", 4096),
        ("pf", 16384 | 32),
    ];
    if normalized.is_empty() {
        return None;
    }

    let mut mods = 0;
    let mut seen = HashSet::new();
    let mut remaining = normalized.as_str();
    while !remaining.is_empty() {
        let (token, bits) = MODS
            .iter()
            .find(|(token, _)| remaining.starts_with(token))?;
        if !seen.insert(*token) {
            return None;
        }
        mods |= *bits;
        remaining = &remaining[token.len()..];
    }
    Some(mods)
}

pub(super) fn mods_label(mods: u32) -> String {
    if mods == 0 {
        return "NM".to_owned();
    }
    let flags = [
        ("NF", 1),
        ("EZ", 2),
        ("TD", 4),
        ("HD", 8),
        ("HR", 16),
        ("SD", 32),
        ("DT", 64),
        ("HT", 256),
        ("FL", 1024),
        ("AP", 8192),
        ("SO", 4096),
        ("PF", 16384),
    ];
    let mut label = String::new();
    for (name, bit) in flags {
        if mods & bit != 0
            && !(name == "DT" && mods & 512 != 0)
            && !(name == "SD" && mods & 16384 != 0)
        {
            label.push_str(name);
        }
    }
    if mods & 512 != 0 {
        label.push_str("NC");
    }
    if mods & 128 != 0 {
        label.push_str("RX");
    }
    if label.is_empty() {
        "NM".to_owned()
    } else {
        label
    }
}

pub(super) fn chat_packet(text: &str) -> Vec<u8> {
    chat_packet_to(text, CHANNEL)
}

pub(super) fn help_packets() -> Vec<u8> {
    [
        "!help — показать список команд osu!ST.",
        "!profile Имя — переключить серверный профиль. Например, !profile Akatsuki",
        "!pp — рассчитать PP выбранной карты в No Mod. Можно указать моды и точность, например !pp 98 HDDT",
        "!with Моды — пересчитать PP последней карты из !pp с другими модами. Например, !with HDDT",
        "!train — создать тренировочную карту. Например, !train rate=1.2 ar=9.5 od=8 или !train bpm=220 cs=4 nospinners.",
        "!mirror — отправить в чат текущей комнаты до четырёх ссылок на зеркала. Можно указать ID набора, например !mirror 332532",
        "!local — изменить ранг, PP, точность или ник, видимые только тебе. Например, !local rank=1 pp=10000 acc=100 nick=Имя",
    ]
    .into_iter()
    .flat_map(chat_packet)
    .collect()
}

pub(super) fn chat_packet_to(text: &str, channel: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    wire::write_osu_string("osu!ST", &mut payload);
    wire::write_osu_string(text, &mut payload);
    wire::write_osu_string(channel, &mut payload);
    payload.extend_from_slice(&(-1i32).to_le_bytes());

    let mut packet = Vec::with_capacity(payload.len() + 7);
    let _ = wire::append_packet(&mut packet, 7, 0, &payload);
    packet
}

pub(super) fn mirror_submission_notice(
    channel: &str,
    count: usize,
    success: bool,
) -> Option<Vec<u8>> {
    success.then(|| chat_packet_to(&format!("Ссылок передано серверу: {count}."), channel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intercepts_pp_in_the_osu_st_channel() {
        let mut payload = Vec::new();
        for field in ["", "!pp 98 HDDT", CHANNEL] {
            wire::write_osu_string(field, &mut payload);
        }
        payload.extend_from_slice(&0i32.to_le_bytes());
        let mut bytes = Vec::new();
        wire::append_packet(&mut bytes, 1, 0, &payload);
        wire::append_packet(&mut bytes, 4, 0, &[]);
        let (forwarded, command) = process_client_messages(&bytes, &GatewayProfile::default());
        assert_eq!(wire::packets(&forwarded).next().unwrap().unwrap().id, 4);
        let Command::Pp(command) = &command[0] else {
            panic!("expected !pp")
        };
        assert_eq!(command.options.unwrap().accuracy, Some(98.0));
        assert_eq!(command.options.unwrap().mods, Some(8 | 64));
    }

    #[test]
    fn pp_without_arguments_explicitly_selects_no_mod() {
        let options = parse_pp_options("!pp  ").unwrap();
        assert_eq!(options.mods, Some(0));
        assert_eq!(options.accuracy, None);

        let accuracy_only = parse_pp_options("!pp 98%").unwrap();
        assert_eq!(accuracy_only.mods, None);
        assert_eq!(accuracy_only.accuracy, Some(98.0));
    }

    #[test]
    fn mirror_sends_a_canonical_public_message_to_the_room() {
        for compact in [false, true] {
            let mut payload = Vec::new();
            if !compact {
                wire::write_osu_string("Player", &mut payload);
            }
            wire::write_osu_string("!mirror 332532", &mut payload);
            wire::write_osu_string("#multiplayer", &mut payload);
            if !compact {
                payload.extend_from_slice(&42i32.to_le_bytes());
            }
            let mut original = Vec::new();
            wire::append_packet(&mut original, 1, 0, &payload);
            let (mut forwarded, commands) =
                process_client_messages(&original, &GatewayProfile::default());
            assert!(forwarded.is_empty());
            let [Command::Mirror(command)] = commands.as_slice() else {
                panic!("expected a mirror command");
            };
            assert_eq!(command.argument, "332532");
            command.append_message(
                "osu.direct - https://osu.direct/api/d/332532",
                &mut forwarded,
            );
            let packet = wire::packets(&forwarded).next().unwrap().unwrap();
            assert_eq!(packet.id, 1);
            let message = parse_chat_payload(packet.payload).unwrap();
            assert_eq!(message.recipient, "#multiplayer");
            assert!(message.text.starts_with("osu.direct - "));
            if compact {
                assert_eq!(message.sender, "");
                assert_eq!(message.sender_id, &[0; 4]);
            } else {
                assert_eq!(message.sender, "Player");
                assert_eq!(message.sender_id, &42i32.to_le_bytes());
            }
        }

        let mut payload = Vec::new();
        wire::write_osu_string("!mirror", &mut payload);
        wire::write_osu_string("#lobby", &mut payload);
        let mut original = Vec::new();
        wire::append_packet(&mut original, 1, 0, &payload);
        let (forwarded, commands) = process_client_messages(&original, &GatewayProfile::default());
        assert_eq!(forwarded, original);
        assert!(commands.is_empty());
    }

    #[test]
    fn local_chat_can_request_mirrors_and_profile_changes() {
        let mut original = Vec::new();
        for text in ["!mirror", "!local rank=1, pp = 10000, acc = 100"] {
            let mut payload = Vec::new();
            wire::write_osu_string(text, &mut payload);
            wire::write_osu_string(CHANNEL, &mut payload);
            wire::append_packet(&mut original, 1, 0, &payload);
        }
        let (forwarded, commands) = process_client_messages(&original, &GatewayProfile::default());
        assert!(forwarded.is_empty());
        let [Command::Mirror(mirror), Command::Local(values)] = commands.as_slice() else {
            panic!("expected mirror and local commands");
        };
        assert_eq!(mirror.channel, CHANNEL);
        assert_eq!(mirror.destination(), "#multiplayer");
        assert_eq!(values, "rank=1, pp = 10000, acc = 100");
    }

    #[test]
    fn help_is_local_and_lists_all_commands() {
        for channel in [CHANNEL, "#multiplayer"] {
            let mut payload = Vec::new();
            wire::write_osu_string("!help", &mut payload);
            wire::write_osu_string(channel, &mut payload);
            let mut original = Vec::new();
            wire::append_packet(&mut original, 1, 0, &payload);
            let (forwarded, commands) =
                process_client_messages(&original, &GatewayProfile::default());
            if channel == CHANNEL {
                assert!(forwarded.is_empty());
                assert!(matches!(commands.as_slice(), [Command::Help]));
            } else {
                assert_eq!(forwarded, original);
                assert!(commands.is_empty());
            }
        }

        let help = help_packets();
        let commands: Vec<_> = wire::packets(&help)
            .map(|packet| {
                let message = parse_chat_payload(packet.unwrap().payload).unwrap();
                assert_eq!(message.recipient, CHANNEL);
                message
                    .text
                    .split_once(" — ")
                    .unwrap()
                    .0
                    .split_whitespace()
                    .next()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            commands,
            ["!help", "!profile", "!pp", "!with", "!train", "!mirror", "!local"]
        );
    }

    #[test]
    fn mirror_notice_contains_a_count_and_requires_http_success() {
        assert!(mirror_submission_notice(CHANNEL, 3, false).is_none());
        let notice = mirror_submission_notice(CHANNEL, 3, true).unwrap();
        let packet = wire::packets(&notice).next().unwrap().unwrap();
        let message = parse_chat_payload(packet.payload).unwrap();
        assert_eq!(message.recipient, CHANNEL);
        assert_eq!(message.text, "Ссылок передано серверу: 3.");
    }

    #[test]
    fn leaves_commands_in_other_channels_for_the_server() {
        let mut payload = Vec::new();
        wire::write_osu_string("!with \"HDDT\"", &mut payload);
        wire::write_osu_string("#announce", &mut payload);
        let mut bytes = Vec::new();
        wire::append_packet(&mut bytes, 1, 0, &payload);
        let (forwarded, command) = process_client_messages(&bytes, &GatewayProfile::default());
        assert_eq!(forwarded, bytes);
        assert!(command.is_empty());
    }

    #[test]
    fn a_profile_name_can_contain_spaces_without_quotes() {
        let mut payload = Vec::new();
        wire::write_osu_string("!profile My Akatsuki", &mut payload);
        wire::write_osu_string(CHANNEL, &mut payload);
        let mut bytes = Vec::new();
        wire::append_packet(&mut bytes, 1, 0, &payload);
        let (forwarded, commands) = process_client_messages(&bytes, &GatewayProfile::default());
        assert!(forwarded.is_empty());
        assert!(matches!(&commands[..], [Command::Profile(name)] if name == "My Akatsuki"));
        let reply = chat_packet("ok");
        let packet = wire::packets(&reply).next().unwrap().unwrap();
        assert_eq!(
            parse_chat_payload(packet.payload).unwrap().recipient,
            CHANNEL
        );
    }
}
