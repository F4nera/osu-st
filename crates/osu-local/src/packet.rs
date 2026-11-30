//! Helpers for the osu!stable binary format.
//!
//! Bancho packets and replay files share the same string encoding: `0x0B`,
//! a ULEB128 byte length and UTF-8 bytes. The reader and writer live here so
//! both the packet rewriter and the score/replay rewriter use one parser.

use std::io::Read;

use flate2::read::ZlibDecoder;

/// A packet still pointing into the original buffer.
#[derive(Clone, Copy, Debug)]
pub struct RawPacket<'a> {
    pub id: u16,
    pub compression: u8,
    pub payload: &'a [u8],
    pub raw: &'a [u8],
}

/// Splits a Bancho request/response body into packets.
///
/// Returns `None` when the buffer is not a complete sequence of packets. This
/// is used as a guard: form-encoded login bodies and truncated data must never
/// be mistaken for chat traffic.
pub fn packets(data: &[u8]) -> Option<Vec<RawPacket<'_>>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        if data.len() - pos < 7 {
            return None;
        }
        let id = u16::from_le_bytes(data[pos..pos + 2].try_into().ok()?);
        let compression = data[pos + 2];
        let len = u32::from_le_bytes(data[pos + 3..pos + 7].try_into().ok()?) as usize;
        let end = pos.checked_add(7)?.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        out.push(RawPacket {
            id,
            compression,
            payload: &data[pos + 7..end],
            raw: &data[pos..end],
        });
        pos = end;
    }
    Some(out)
}

/// Decompresses a packet payload when necessary.
pub fn decode(packet: &RawPacket<'_>) -> Option<Vec<u8>> {
    const MAX_PACKET_BYTES: u64 = 8 * 1024 * 1024;
    match packet.compression {
        0 => Some(packet.payload.to_vec()),
        1 => {
            let mut out = Vec::new();
            ZlibDecoder::new(packet.payload)
                .take(MAX_PACKET_BYTES)
                .read_to_end(&mut out)
                .ok()?;
            Some(out)
        }
        _ => None,
    }
}

/// Builds an uncompressed packet.
pub fn build(id: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + payload.len());
    out.extend_from_slice(&id.to_le_bytes());
    out.push(0);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub struct Reader<'a> {
    data: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(count)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub fn i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    pub fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    pub fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    /// osu! strings are `0x0B`, a ULEB128 byte length and UTF-8 bytes.
    ///
    /// A missing marker is treated as an empty string, which is how the game
    /// encodes empty values.
    pub fn string(&mut self) -> Option<String> {
        if self.u8()? != 0x0B {
            return Some(String::new());
        }
        let length = self.uleb128()?;
        let bytes = self.take(length)?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    pub fn uleb128(&mut self) -> Option<usize> {
        let mut value = 0usize;
        let mut shift = 0;
        loop {
            let byte = self.u8()?;
            value |= ((byte & 0x7F) as usize) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
            if shift > 28 {
                return None;
            }
        }
    }
}

pub fn write_string(out: &mut Vec<u8>, value: &str) {
    if value.is_empty() {
        out.push(0);
        return;
    }
    out.push(0x0B);
    write_uleb128(out, value.len());
    out.extend_from_slice(value.as_bytes());
}

fn write_uleb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_rebuilds_packets() {
        let first = build(1, b"hello");
        let second = build(7, b"world");
        let mut body = first.clone();
        body.extend_from_slice(&second);

        let packets = packets(&body).unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].id, 1);
        assert_eq!(packets[0].payload, b"hello");
        assert_eq!(packets[1].id, 7);
        assert_eq!(packets[1].payload, b"world");
        assert_eq!(packets[0].raw, &first[..]);
        assert_eq!(packets[1].raw, &second[..]);
    }

    #[test]
    fn rejects_truncated_or_foreign_bodies() {
        assert!(packets(b"username=test&password=test").is_none());
        let mut packet = build(1, b"hello");
        packet.pop();
        assert!(packets(&packet).is_none());
    }
}
