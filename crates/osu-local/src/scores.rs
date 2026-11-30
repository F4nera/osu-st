//! Restores the local display nickname in scoreboards and replays.
//!
//! `osu-osz2-getscores.php` returns text: the first line describes the
//! beatmap, every following line is one score. Replay files start with the
//! game mode, the version, the beatmap MD5 and the player name. Both expose
//! the server-side account name, so the gateway replaces it with the local
//! display nickname for the logged-in player only.

use crate::packet::{write_string, Reader};

/// A score line has at least this many `|`-separated fields:
/// `player|score|combo|50|100|300|miss|katu|geki|perfect|mods|passed|rank`.
const SCORE_FIELDS: usize = 13;

/// Replaces the player's own name in an `osu-osz2-getscores.php` response.
///
/// A line is only changed when its first field equals `player`; the status
/// line and every other player's score stay byte-for-byte untouched.
pub fn rewrite_getscores(body: &[u8], player: &str, display: &str) -> Option<Vec<u8>> {
    let player = player.trim();
    let display = display.trim();
    if !is_replaceable(player, display) {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut changed = false;

    for (index, line) in text.split_inclusive('\n').enumerate() {
        let (line, newline) = match line.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (line, ""),
        };
        let (content, carriage) = match line.strip_suffix('\r') {
            Some(line) => (line, "\r"),
            None => (line, ""),
        };

        if index > 0 {
            if let Some(rewritten) = rewrite_score_line(content, player, display) {
                out.push_str(&rewritten);
                changed = true;
            } else {
                out.push_str(content);
            }
        } else {
            out.push_str(content);
        }
        out.push_str(carriage);
        out.push_str(newline);
    }

    changed.then_some(out.into_bytes())
}

fn rewrite_score_line(line: &str, player: &str, display: &str) -> Option<String> {
    let mut fields: Vec<&str> = line.split('|').collect();
    if fields.len() < SCORE_FIELDS || !fields[0].trim().eq_ignore_ascii_case(player) {
        return None;
    }
    fields[0] = display;
    Some(fields.join("|"))
}

/// Replaces the player name inside an `osu-getreplay.php` file.
///
/// Layout: mode `u8`, version `u32`, beatmap MD5 string, player name string,
/// replay MD5 string, then the score counts and the compressed replay data.
pub fn rewrite_replay(body: &[u8], player: &str, display: &str) -> Option<Vec<u8>> {
    let player = player.trim();
    let display = display.trim();
    if !is_replaceable(player, display) {
        return None;
    }

    let mut reader = Reader::new(body);
    let mode = reader.u8()?;
    let version = reader.i32()?;
    let beatmap = reader.string()?;
    let name = reader.string()?;
    if !name.trim().eq_ignore_ascii_case(player) {
        return None;
    }

    let mut out = Vec::with_capacity(body.len() + display.len());
    out.push(mode);
    out.extend_from_slice(&version.to_le_bytes());
    write_string(&mut out, &beatmap);
    write_string(&mut out, display);
    out.extend_from_slice(&body[reader.pos..]);
    Some(out)
}

/// The replacement must be usable inside both formats: a `|` would split a
/// score line and a line break would corrupt the response.
fn is_replaceable(player: &str, display: &str) -> bool {
    !player.is_empty()
        && !display.is_empty()
        && !player.eq_ignore_ascii_case(display)
        && !display.contains(['|', '\r', '\n'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score_line(name: &str) -> String {
        format!("{name}|123456|789|1|2|3|4|5|6|1|64|1|1|42")
    }

    #[test]
    fn rewrites_only_the_players_score() {
        let body = format!(
            "0|1|774|0|0|0|0|0|0|0\n{}\n{}\r\n",
            score_line("real_user"),
            score_line("someone_else")
        );
        let rewritten = rewrite_getscores(body.as_bytes(), "Real_User", "Local Hero").unwrap();
        let text = String::from_utf8(rewritten).unwrap();
        assert!(text.starts_with("0|1|774"));
        assert!(text.contains("Local Hero|123456|789|1|2|3|4|5|6|1|64|1|1|42\n"));
        assert!(text.contains("someone_else|123456"));
        assert!(text.ends_with("someone_else|123456|789|1|2|3|4|5|6|1|64|1|1|42\r\n"));
    }

    #[test]
    fn leaves_other_players_alone() {
        let body = format!("0|0\n{}\n", score_line("someone_else"));
        assert!(rewrite_getscores(body.as_bytes(), "real_user", "Local Hero").is_none());
        assert!(rewrite_getscores(body.as_bytes(), "someone_else", "someone_else").is_none());
        assert!(rewrite_getscores(body.as_bytes(), "", "Local Hero").is_none());
    }

    #[test]
    fn rewrites_replay_player_name() {
        let mut body = Vec::new();
        body.push(0); // mode
        body.extend_from_slice(&20240102i32.to_le_bytes()); // version
        write_string(&mut body, "beatmap_md5");
        write_string(&mut body, "real_user");
        write_string(&mut body, "replay_md5");
        body.extend_from_slice(&[1, 2, 3, 4]);

        let rewritten = rewrite_replay(&body, "real_user", "Local Hero").unwrap();
        let mut reader = Reader::new(&rewritten);
        assert_eq!(reader.u8(), Some(0));
        assert_eq!(reader.i32(), Some(20240102));
        assert_eq!(reader.string().as_deref(), Some("beatmap_md5"));
        assert_eq!(reader.string().as_deref(), Some("Local Hero"));
        assert_eq!(reader.string().as_deref(), Some("replay_md5"));
        assert_eq!(&rewritten[reader.pos..], &[1, 2, 3, 4]);

        assert!(rewrite_replay(&body, "someone_else", "Local Hero").is_none());
    }

    #[test]
    fn rejects_names_that_break_the_format() {
        assert!(!is_replaceable("real", "a|b"));
        assert!(!is_replaceable("real", "a\nb"));
        assert!(!is_replaceable("", "name"));
    }
}
