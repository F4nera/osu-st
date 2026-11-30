//! Bounds-checked helpers for the length-framed Bancho packet stream.

#[derive(Clone, Copy)]
pub(super) struct Packet<'a> {
    pub id: u16,
    pub flags: u8,
    pub payload: &'a [u8],
    pub raw: &'a [u8],
    pub payload_offset: usize,
}

pub(super) struct PacketIter<'a> {
    bytes: &'a [u8],
    offset: usize,
    failed: bool,
}

pub(super) fn packets(bytes: &[u8]) -> PacketIter<'_> {
    PacketIter {
        bytes,
        offset: 0,
        failed: false,
    }
}

pub(super) fn is_valid_stream(bytes: &[u8]) -> bool {
    packets(bytes).all(|packet| packet.is_ok())
}

impl<'a> Iterator for PacketIter<'a> {
    type Item = Result<Packet<'a>, &'static str>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.offset == self.bytes.len() {
            return None;
        }

        let header_end = match self.offset.checked_add(7) {
            Some(end) if end <= self.bytes.len() => end,
            _ => {
                self.failed = true;
                return Some(Err("truncated Bancho packet header"));
            }
        };

        let id = u16::from_le_bytes([self.bytes[self.offset], self.bytes[self.offset + 1]]);
        let flags = self.bytes[self.offset + 2];
        let payload_len = u32::from_le_bytes([
            self.bytes[self.offset + 3],
            self.bytes[self.offset + 4],
            self.bytes[self.offset + 5],
            self.bytes[self.offset + 6],
        ]) as usize;
        let packet_end = match header_end.checked_add(payload_len) {
            Some(end) if end <= self.bytes.len() => end,
            _ => {
                self.failed = true;
                return Some(Err("truncated Bancho packet payload"));
            }
        };

        let packet = Packet {
            id,
            flags,
            payload: &self.bytes[header_end..packet_end],
            raw: &self.bytes[self.offset..packet_end],
            payload_offset: header_end,
        };
        self.offset = packet_end;
        Some(Ok(packet))
    }
}

pub(super) fn append_packet(output: &mut Vec<u8>, id: u16, flags: u8, payload: &[u8]) -> bool {
    let Ok(length) = u32::try_from(payload.len()) else {
        return false;
    };
    output.extend_from_slice(&id.to_le_bytes());
    output.push(flags);
    output.extend_from_slice(&length.to_le_bytes());
    output.extend_from_slice(payload);
    true
}

pub(super) fn read_osu_string<'a>(data: &'a [u8], cursor: &mut usize) -> Option<&'a str> {
    let marker = *data.get(*cursor)?;
    *cursor = cursor.checked_add(1)?;
    if marker == 0 {
        return Some("");
    }
    if marker != 0x0b {
        return None;
    }

    let mut length = 0usize;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*cursor)?;
        *cursor = cursor.checked_add(1)?;
        let part = usize::from(byte & 0x7f).checked_shl(shift)?;
        length = length.checked_add(part)?;
        if byte & 0x80 == 0 {
            break;
        }
        if shift >= 28 {
            return None;
        }
        shift += 7;
    }

    let end = cursor.checked_add(length)?;
    let value = std::str::from_utf8(data.get(*cursor..end)?).ok()?;
    *cursor = end;
    Some(value)
}

pub(super) fn write_osu_string(value: &str, output: &mut Vec<u8>) {
    if value.is_empty() {
        output.push(0);
        return;
    }

    output.push(0x0b);
    let mut length = value.len();
    while length >= 0x80 {
        output.push(((length & 0x7f) as u8) | 0x80);
        length >>= 7;
    }
    output.push(length as u8);
    output.extend_from_slice(value.as_bytes());
}
