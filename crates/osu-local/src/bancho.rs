//! Rewrites the Bancho packet stream so local display overrides never touch
//! the server account.
//!
//! osu!stable talks to `c.<domain>` and `c4.<domain>` using a simple packet
//! protocol: `u16 id`, `u8 compression`, `u32 length`, payload. Compressed
//! payloads are zlib. The gateway only inspects packets that can contain the
//! logged-in user's nickname, rank, accuracy or PP and leaves everything else
//! byte-for-byte untouched.

use std::io::Read;

use flate2::read::ZlibDecoder;
use st_core::profile::DisplayOverride;

use crate::packet::{write_string, Reader};

const SERVER_USER_ID: u16 = 5;
const SERVER_SEND_MESSAGE: u16 = 7;
const SERVER_USER_STATS: u16 = 11;
const SERVER_USER_PRIVILEGES: u16 = 71;
const SERVER_USER_PRESENCE: u16 = 83;
const SUPPORTER_PRIVILEGE: i32 = 4;

/// Packets are small; this only guards against a malicious compressed body.
const MAX_PACKET_BYTES: u64 = 8 * 1024 * 1024;

/// Reads the logged-in user id from a Bancho login response.
///
/// Packet 5 (`user_id`) carries a single `i32`: positive on success and
/// negative for a login failure. Returns `None` when the response has no such
/// packet, so the caller can keep the id it already knows.
pub fn login_user_id(body: &[u8]) -> Option<u32> {
    let mut offset = 0;
    while offset < body.len() {
        let header = body.get(offset..offset + 7)?;
        let packet_id = u16::from_le_bytes([header[0], header[1]]);
        let compressed = header[2] == 1;
        let length = u32::from_le_bytes([header[3], header[4], header[5], header[6]]) as usize;
        let payload_start = offset + 7;
        let payload_end = payload_start.checked_add(length)?;
        let payload = body.get(payload_start..payload_end)?;

        if packet_id == SERVER_USER_ID {
            let raw = if compressed {
                decompress(payload)?
            } else {
                payload.to_vec()
            };
            let mut reader = Reader::new(&raw);
            let id = reader.i32()?;
            return (id > 0).then_some(id as u32);
        }
        offset = payload_end;
    }
    None
}

/// Rewrites `body` for `user_id`.
///
/// Returns `None` when the packet stream is not understood or contains
/// nothing to change, so the caller can forward the original bytes.
pub fn rewrite(body: &[u8], display: &DisplayOverride, user_id: Option<u32>) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len());
    let mut offset = 0;
    let mut changed = false;

    while offset < body.len() {
        let header = body.get(offset..offset + 7)?;
        let packet_id = u16::from_le_bytes([header[0], header[1]]);
        let compressed = header[2] == 1;
        let length = u32::from_le_bytes([header[3], header[4], header[5], header[6]]) as usize;
        let payload_start = offset + 7;
        let payload_end = payload_start.checked_add(length)?;
        let payload = body.get(payload_start..payload_end)?;

        let decompressed = if compressed {
            Some(decompress(payload)?)
        } else {
            None
        };
        let raw = decompressed.as_deref().unwrap_or(payload);

        if let Some(rewritten) = rewrite_packet(packet_id, raw, display, user_id) {
            out.extend_from_slice(&packet_id.to_le_bytes());
            out.push(0); // send the rewritten packet uncompressed
            out.extend_from_slice(&(rewritten.len() as u32).to_le_bytes());
            out.extend_from_slice(&rewritten);
            changed = true;
        } else {
            out.extend_from_slice(&body[offset..payload_end]);
        }
        offset = payload_end;
    }

    if changed {
        Some(out)
    } else {
        None
    }
}

fn rewrite_packet(
    packet_id: u16,
    payload: &[u8],
    display: &DisplayOverride,
    user_id: Option<u32>,
) -> Option<Vec<u8>> {
    match packet_id {
        SERVER_USER_PRIVILEGES => rewrite_privileges(payload),
        SERVER_USER_STATS => rewrite_stats(payload, display, user_id?),
        SERVER_USER_PRESENCE => rewrite_presence(payload, display, user_id?),
        SERVER_SEND_MESSAGE => rewrite_message(payload, display, user_id?),
        _ => None,
    }
}

/// `user_privileges` (id 71) carries the current account's privilege bitmask.
/// Bit 2 (value 4) enables osu!direct in osu!stable.
fn rewrite_privileges(payload: &[u8]) -> Option<Vec<u8>> {
    let privileges = i32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
    let with_supporter = privileges | SUPPORTER_PRIVILEGE;
    (with_supporter != privileges).then(|| {
        let mut out = payload.to_vec();
        out[..4].copy_from_slice(&with_supporter.to_le_bytes());
        out
    })
}

/// `user_stats` (id 11):
/// user_id i32, action u8, info_text string, map_md5 string, mods i32,
/// mode u8, map_id i32, ranked_score i64, accuracy f32, plays i32,
/// total_score i64, rank i32, pp u16.
fn rewrite_stats(payload: &[u8], display: &DisplayOverride, user_id: u32) -> Option<Vec<u8>> {
    if display.pp.is_none()
        && display.accuracy.is_none()
        && display.rank.is_none()
        && display.level.is_none()
    {
        return None;
    }

    let mut reader = Reader::new(payload);
    let id = reader.i32()?;
    if id as u32 != user_id {
        return None;
    }
    let action = reader.u8()?;
    let info_text = reader.string()?;
    let map_md5 = reader.string()?;
    let mods = reader.i32()?;
    let mode = reader.u8()?;
    let map_id = reader.i32()?;
    let ranked_score = reader.i64()?;
    let accuracy = reader.f32()?;
    let plays = reader.i32()?;
    let total_score = reader.i64()?;
    let rank = reader.i32()?;
    let pp = reader.u16()?;

    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&id.to_le_bytes());
    out.push(action);
    write_string(&mut out, &info_text);
    write_string(&mut out, &map_md5);
    out.extend_from_slice(&mods.to_le_bytes());
    out.push(mode);
    out.extend_from_slice(&map_id.to_le_bytes());
    out.extend_from_slice(&ranked_score.to_le_bytes());

    let accuracy = display
        .accuracy
        .map(|value| (value / 100.0).clamp(0.0, 1.0))
        .unwrap_or(accuracy);
    out.extend_from_slice(&accuracy.to_le_bytes());
    out.extend_from_slice(&plays.to_le_bytes());

    // The stats packet has no level field; stable derives the level from the
    // total score. `(level - 1)^2 * 1000` matches the vanilla thresholds.
    let total_score = display
        .level
        .map(|level| {
            let level = level.max(1.0) as f64;
            ((level - 1.0).powi(2) * 1000.0) as i64
        })
        .unwrap_or(total_score);
    out.extend_from_slice(&total_score.to_le_bytes());

    let rank = display
        .rank
        .map(|value| value.min(i32::MAX as u32) as i32)
        .unwrap_or(rank);
    out.extend_from_slice(&rank.to_le_bytes());

    let pp = display
        .pp
        .map(|value| value.min(u16::MAX as u32) as u16)
        .unwrap_or(pp);
    out.extend_from_slice(&pp.to_le_bytes());

    // Preserve any fields a newer server added after `pp`.
    out.extend_from_slice(&payload[reader.pos..]);
    Some(out)
}

/// `user_presence` (id 83):
/// user_id i32, name string, utc_offset u8, country u8, privileges u8,
/// longitude f32, latitude f32, global_rank i32.
fn rewrite_presence(payload: &[u8], display: &DisplayOverride, user_id: u32) -> Option<Vec<u8>> {
    if display.nickname.trim().is_empty() && display.rank.is_none() {
        return None;
    }

    let mut reader = Reader::new(payload);
    let id = reader.i32()?;
    if id as u32 != user_id {
        return None;
    }
    let name = reader.string()?;
    let utc_offset = reader.u8()?;
    let country = reader.u8()?;
    let privileges = reader.u8()?;
    let longitude = reader.f32()?;
    let latitude = reader.f32()?;
    let rank = reader.i32()?;

    let mut out = Vec::with_capacity(payload.len() + display.nickname.len());
    out.extend_from_slice(&id.to_le_bytes());
    if display.nickname.trim().is_empty() {
        write_string(&mut out, &name);
    } else {
        write_string(&mut out, display.nickname.trim());
    }
    out.push(utc_offset);
    out.push(country);
    out.push(privileges);
    out.extend_from_slice(&longitude.to_le_bytes());
    out.extend_from_slice(&latitude.to_le_bytes());

    let rank = display
        .rank
        .map(|value| value.min(i32::MAX as u32) as i32)
        .unwrap_or(rank);
    out.extend_from_slice(&rank.to_le_bytes());
    out.extend_from_slice(&payload[reader.pos..]);
    Some(out)
}

/// `send_message` (id 7): sender string, message string, recipient string,
/// sender_id i32.
fn rewrite_message(payload: &[u8], display: &DisplayOverride, user_id: u32) -> Option<Vec<u8>> {
    if display.nickname.trim().is_empty() {
        return None;
    }

    let mut reader = Reader::new(payload);
    let _sender = reader.string()?;
    let message = reader.string()?;
    let recipient = reader.string()?;
    let sender_id = reader.i32()?;
    if sender_id as u32 != user_id {
        return None;
    }

    let mut out = Vec::with_capacity(payload.len() + display.nickname.len());
    write_string(&mut out, display.nickname.trim());
    write_string(&mut out, &message);
    write_string(&mut out, &recipient);
    out.extend_from_slice(&sender_id.to_le_bytes());
    out.extend_from_slice(&payload[reader.pos..]);
    Some(out)
}

fn decompress(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut decoder = ZlibDecoder::new(data).take(MAX_PACKET_BYTES + 1);
    decoder.read_to_end(&mut out).ok()?;
    if out.len() as u64 > MAX_PACKET_BYTES {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn packet(id: u16, payload: &[u8], compressed: bool) -> Vec<u8> {
        let payload = if compressed {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(payload).unwrap();
            encoder.finish().unwrap()
        } else {
            payload.to_vec()
        };
        let mut out = Vec::new();
        out.extend_from_slice(&id.to_le_bytes());
        out.push(if compressed { 1 } else { 0 });
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    fn stats_payload(user_id: i32, accuracy: f32, rank: i32, pp: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&user_id.to_le_bytes());
        out.push(0); // action
        write_string(&mut out, "playing");
        write_string(&mut out, "");
        out.extend_from_slice(&0i32.to_le_bytes()); // mods
        out.push(0); // mode
        out.extend_from_slice(&0i32.to_le_bytes()); // map id
        out.extend_from_slice(&123_456i64.to_le_bytes()); // ranked score
        out.extend_from_slice(&accuracy.to_le_bytes());
        out.extend_from_slice(&10i32.to_le_bytes()); // plays
        out.extend_from_slice(&1_000_000i64.to_le_bytes()); // total score
        out.extend_from_slice(&rank.to_le_bytes());
        out.extend_from_slice(&pp.to_le_bytes());
        out
    }

    fn presence_payload(user_id: i32, name: &str, rank: i32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&user_id.to_le_bytes());
        write_string(&mut out, name);
        out.push(24);
        out.push(1);
        out.push(1);
        out.extend_from_slice(&0.0f32.to_le_bytes());
        out.extend_from_slice(&0.0f32.to_le_bytes());
        out.extend_from_slice(&rank.to_le_bytes());
        out
    }

    fn read_packets(body: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut packets = Vec::new();
        let mut offset = 0;
        while offset < body.len() {
            let id = u16::from_le_bytes([body[offset], body[offset + 1]]);
            assert_eq!(body[offset + 2], 0);
            let length =
                u32::from_le_bytes(body[offset + 3..offset + 7].try_into().unwrap()) as usize;
            let payload = body[offset + 7..offset + 7 + length].to_vec();
            packets.push((id, payload));
            offset += 7 + length;
        }
        packets
    }

    #[test]
    fn rewrites_own_stats_only() {
        let display = DisplayOverride {
            accuracy: Some(99.5),
            rank: Some(42),
            pp: Some(12_345),
            ..DisplayOverride::default()
        };
        let body = packet(SERVER_USER_STATS, &stats_payload(7, 0.5, 999, 1), true);
        let rewritten = rewrite(&body, &display, Some(7)).unwrap();
        let packets = read_packets(&rewritten);
        assert_eq!(packets.len(), 1);
        let mut reader = Reader::new(&packets[0].1);
        assert_eq!(reader.i32(), Some(7));
        assert_eq!(reader.u8(), Some(0));
        assert_eq!(reader.string().as_deref(), Some("playing"));
        assert_eq!(reader.string().as_deref(), Some(""));
        assert_eq!(reader.i32(), Some(0));
        assert_eq!(reader.u8(), Some(0));
        assert_eq!(reader.i32(), Some(0));
        assert_eq!(reader.i64(), Some(123_456));
        assert!((reader.f32().unwrap() - 0.995).abs() < 0.0001);
        assert_eq!(reader.i32(), Some(10));
        assert_eq!(reader.i64(), Some(1_000_000));
        assert_eq!(reader.i32(), Some(42));
        assert_eq!(reader.u16(), Some(12_345));

        let other = packet(SERVER_USER_STATS, &stats_payload(8, 0.5, 999, 1), false);
        assert!(rewrite(&other, &display, Some(7)).is_none());
    }

    #[test]
    fn rewrites_presence_name_and_rank() {
        let display = DisplayOverride {
            nickname: "Local Hero".to_string(),
            rank: Some(1),
            ..DisplayOverride::default()
        };
        let body = packet(
            SERVER_USER_PRESENCE,
            &presence_payload(7, "real_user", 500),
            false,
        );
        let rewritten = rewrite(&body, &display, Some(7)).unwrap();
        let packets = read_packets(&rewritten);
        let mut reader = Reader::new(&packets[0].1);
        assert_eq!(reader.i32(), Some(7));
        assert_eq!(reader.string().as_deref(), Some("Local Hero"));
        reader.u8().unwrap();
        reader.u8().unwrap();
        reader.u8().unwrap();
        reader.f32().unwrap();
        reader.f32().unwrap();
        assert_eq!(reader.i32(), Some(1));
    }

    #[test]
    fn reads_login_user_id() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&1234i32.to_le_bytes());
        let body = packet(SERVER_USER_ID, &payload, true);
        assert_eq!(login_user_id(&body), Some(1234));

        let mut failed = Vec::new();
        failed.extend_from_slice(&(-1i32).to_le_bytes());
        assert_eq!(login_user_id(&packet(SERVER_USER_ID, &failed, false)), None);
        assert_eq!(login_user_id(&[]), None);
    }

    #[test]
    fn enables_supporter_without_changing_other_privileges() {
        let body = packet(SERVER_USER_PRIVILEGES, &1i32.to_le_bytes(), false);
        let rewritten = rewrite(&body, &DisplayOverride::default(), None).unwrap();
        let packets = read_packets(&rewritten);
        assert_eq!(packets[0].0, SERVER_USER_PRIVILEGES);
        assert_eq!(i32::from_le_bytes(packets[0].1[..4].try_into().unwrap()), 5);

        let already_supporter = packet(SERVER_USER_PRIVILEGES, &5i32.to_le_bytes(), false);
        assert!(rewrite(&already_supporter, &DisplayOverride::default(), None).is_none());
    }

    #[test]
    fn level_changes_total_score() {
        let display = DisplayOverride {
            level: Some(10.0),
            ..DisplayOverride::default()
        };
        let body = packet(SERVER_USER_STATS, &stats_payload(7, 0.5, 999, 1), false);
        let rewritten = rewrite(&body, &display, Some(7)).unwrap();
        let packets = read_packets(&rewritten);
        let mut reader = Reader::new(&packets[0].1);
        assert_eq!(reader.i32(), Some(7));
        reader.u8().unwrap();
        reader.string().unwrap();
        reader.string().unwrap();
        reader.i32().unwrap();
        reader.u8().unwrap();
        reader.i32().unwrap();
        reader.i64().unwrap();
        reader.f32().unwrap();
        reader.i32().unwrap();
        assert_eq!(reader.i64(), Some(81_000));
    }
}
