use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

use super::wire;

static TRACE_LOCK: Mutex<()> = Mutex::new(());

/// Inspect the server's original reply. Only emit fixed labels and HTTP status.
pub(super) fn record(bytes: &[u8], login: bool, status: u16) {
    let Some(path) = std::env::var_os("OSU_ST_UPDATE_TRACE") else {
        return;
    };
    let events = classify(bytes, login);
    if !login && events.is_empty() {
        return;
    }
    let Ok(_guard) = TRACE_LOCK.lock() else {
        return;
    };
    let Ok(mut file) = OpenOptions::new().append(true).create(true).open(path) else {
        return;
    };
    let events = if events.is_empty() {
        "no-readable-update-packet".to_owned()
    } else {
        events.join(",")
    };
    let _ = writeln!(
        file,
        "{} gateway PID {}: HTTP {status}; {events}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        std::process::id()
    );
}

fn classify(bytes: &[u8], login: bool) -> Vec<&'static str> {
    let mut events = Vec::new();
    for packet in wire::packets(bytes) {
        let Ok(packet) = packet else {
            if login {
                events.push("invalid-packet-stream");
            }
            break;
        };
        if packet.flags != 0 {
            continue;
        }
        let event = match (packet.id, packet.payload) {
            (5, [a, b, c, d]) if login => match i32::from_le_bytes([*a, *b, *c, *d]) {
                -2 => "login-old-version(-2)",
                id if id > 0 => "login-accepted",
                _ => "login-other-result",
            },
            (19, _) => "version-update(19)",
            (102, _) => "version-update-forced(102)",
            _ => continue,
        };
        if !events.contains(&event) {
            events.push(event);
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_named_update_events_without_exposing_payloads() {
        let mut bytes = Vec::new();
        wire::append_packet(&mut bytes, 5, 0, &(-2i32).to_le_bytes());
        wire::append_packet(&mut bytes, 19, 0, &[]);
        wire::append_packet(&mut bytes, 102, 0, &[]);
        wire::append_packet(&mut bytes, 71, 0, &4i32.to_le_bytes());
        wire::append_packet(&mut bytes, 102, 1, b"unreadable");
        assert_eq!(
            classify(&bytes, true),
            [
                "login-old-version(-2)",
                "version-update(19)",
                "version-update-forced(102)"
            ]
        );
        assert_eq!(
            classify(&bytes, false),
            ["version-update(19)", "version-update-forced(102)"]
        );
        assert_eq!(classify(&[0], true), ["invalid-packet-stream"]);
    }
}
