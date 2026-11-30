//! Local chat commands (`!pp`).
//!
//! osu!stable sends chat through Bancho packets on `POST /`: public messages
//! are packet 1, private messages are packet 25. The gateway removes `!pp`
//! packets before forwarding and answers through packet 7, so the remote
//! server never sees the command and the local Songs folder is never touched
//! by anything else.

use std::time::Duration;

use crate::packet::{self, write_string, Reader};
use crate::pp;
use crate::state::AppState;

const CLIENT_PUBLIC_MESSAGE: u16 = 1;
const CLIENT_PRIVATE_MESSAGE: u16 = 25;
const SERVER_SEND_MESSAGE: u16 = 7;

/// A parsed `!pp` command.
#[derive(Clone, Debug)]
pub struct Command {
    /// Everything after `!pp`, e.g. `98.5% +HDDT 500x`.
    pub args: String,
    /// Channel (`#osu`) or the player a private message was sent to.
    pub target: String,
    pub private: bool,
}

/// A Bancho request with every `!pp` packet removed.
pub struct ParsedRequest {
    /// Packet stream that should be forwarded upstream. May be empty.
    pub body: Vec<u8>,
    pub commands: Vec<Command>,
}

/// Splits a Bancho request and extracts `!pp` commands.
///
/// Returns `None` when the body is not a complete packet stream, when it is
/// compressed, or when it contains no command. Callers then forward the
/// original bytes untouched.
pub fn extract(data: &[u8]) -> Option<ParsedRequest> {
    let packets = packet::packets(data)?;
    let mut body = Vec::with_capacity(data.len());
    let mut commands = Vec::new();

    for packet in packets {
        if packet.compression != 0 {
            // Compressed client packets are rare; do not risk corrupting them.
            body.extend_from_slice(packet.raw);
            continue;
        }
        let command = match packet.id {
            CLIENT_PUBLIC_MESSAGE => parse_public(packet.payload),
            CLIENT_PRIVATE_MESSAGE => parse_private(packet.payload),
            _ => None,
        };
        match command {
            Some(command) => commands.push(command),
            None => body.extend_from_slice(packet.raw),
        }
    }

    if commands.is_empty() {
        None
    } else {
        Some(ParsedRequest { body, commands })
    }
}

/// `send_public_message`: message string, channel string.
fn parse_public(payload: &[u8]) -> Option<Command> {
    let mut reader = Reader::new(payload);
    let message = reader.string()?;
    let channel = reader.string()?;
    let args = command_args(&message)?;
    Some(Command {
        args,
        target: channel,
        private: false,
    })
}

/// `send_private_message`: recipient string, message string.
fn parse_private(payload: &[u8]) -> Option<Command> {
    let mut reader = Reader::new(payload);
    let recipient = reader.string()?;
    let message = reader.string()?;
    let args = command_args(&message)?;
    Some(Command {
        args,
        target: recipient,
        private: true,
    })
}

/// Returns the text after `!pp`, or `None` when the message is not a command.
///
/// `!pp`, `!pp 98%` and `!PP +HD` are commands; `!ppp` and `hello !pp` are not.
fn command_args(message: &str) -> Option<String> {
    let message = message.trim();
    let (head, rest) = message.split_at_checked(3)?;
    if !head.eq_ignore_ascii_case("!pp") {
        return None;
    }
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim().to_string())
    } else {
        None
    }
}

/// Builds the `send_message` (packet 7) reply.
///
/// The sender is a local pseudo-user, so the remote server is never asked to
/// deliver anything and the message cannot be mistaken for a real account.
pub fn reply_packet(text: &str, target: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(text.len() + target.len() + 32);
    write_string(&mut payload, "PP");
    write_string(&mut payload, text);
    write_string(&mut payload, target);
    payload.extend_from_slice(&(-1i32).to_le_bytes());
    packet::build(SERVER_SEND_MESSAGE, &payload)
}

/// Calculates the answer for one command.
///
/// Every failure is turned into a chat line: a missing map, an unconfigured
/// Songs folder or a bad argument must never drop the Bancho poll.
pub async fn respond(state: &AppState, domain: &str, command: &Command) -> String {
    let args = match pp::parse_args(&command.args) {
        Ok(args) => args,
        Err(err) => return err,
    };

    let Some(map) = state.current_map(domain).await else {
        return "Сначала выберите карту в osu! и нажмите на неё ещё раз.".to_string();
    };
    if map.md5.len() != 32 {
        return "Не удалось определить текущую карту.".to_string();
    }

    let Some(index) = state.map_index().await else {
        return "Папка Songs не настроена — укажите её в настройках osu!ST.".to_string();
    };
    let Some(entry) = index.by_md5(&map.md5) else {
        return "Эта карта не найдена в папке Songs.".to_string();
    };
    let entry = entry.clone();

    let calculation = tokio::task::spawn_blocking(move || pp::calculate(&entry, &args));
    match tokio::time::timeout(Duration::from_secs(20), calculation).await {
        Ok(Ok(Ok(text))) => text,
        Ok(Ok(Err(err))) => err,
        Ok(Err(err)) => format!("Не удалось посчитать PP: {err}"),
        Err(_) => "Расчёт PP занял слишком много времени.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{build, Reader};

    fn string_packet(id: u16, parts: &[&str]) -> Vec<u8> {
        let mut payload = Vec::new();
        for part in parts {
            write_string(&mut payload, part);
        }
        build(id, &payload)
    }

    fn read_reply(packet: &[u8]) -> (String, String, String, i32) {
        assert_eq!(
            u16::from_le_bytes([packet[0], packet[1]]),
            SERVER_SEND_MESSAGE
        );
        let length = u32::from_le_bytes(packet[3..7].try_into().unwrap()) as usize;
        let mut reader = Reader::new(&packet[7..7 + length]);
        (
            reader.string().unwrap(),
            reader.string().unwrap(),
            reader.string().unwrap(),
            reader.i32().unwrap(),
        )
    }

    #[test]
    fn extracts_public_command_and_keeps_other_packets() {
        let chat = string_packet(CLIENT_PUBLIC_MESSAGE, &["!pp 98% +HDDT", "#osu"]);
        let other = string_packet(4, &[]);
        let mut body = chat.clone();
        body.extend_from_slice(&other);

        let parsed = extract(&body).unwrap();
        assert_eq!(parsed.commands.len(), 1);
        assert_eq!(parsed.commands[0].args, "98% +HDDT");
        assert_eq!(parsed.commands[0].target, "#osu");
        assert!(!parsed.commands[0].private);
        assert_eq!(parsed.body, other);
    }

    #[test]
    fn extracts_private_command_and_drops_empty_body() {
        let chat = string_packet(CLIENT_PRIVATE_MESSAGE, &["BanchoBot", "!PP 500x"]);
        let parsed = extract(&chat).unwrap();
        assert_eq!(parsed.commands.len(), 1);
        assert!(parsed.commands[0].private);
        assert_eq!(parsed.commands[0].target, "BanchoBot");
        assert_eq!(parsed.commands[0].args, "500x");
        assert!(parsed.body.is_empty());
    }

    #[test]
    fn ignores_other_messages_and_foreign_bodies() {
        let chat = string_packet(CLIENT_PUBLIC_MESSAGE, &["hello !pp", "#osu"]);
        assert!(extract(&chat).is_none());
        assert!(extract(b"username=test&password=test").is_none());
    }

    #[test]
    fn builds_packet_seven_reply() {
        let packet = reply_packet("774: 123pp", "#osu");
        let (sender, text, recipient, sender_id) = read_reply(&packet);
        assert_eq!(sender, "PP");
        assert_eq!(text, "774: 123pp");
        assert_eq!(recipient, "#osu");
        assert_eq!(sender_id, -1);
    }
}
