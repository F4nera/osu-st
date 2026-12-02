use bancho_protocol::messages::server::{Pong, UserPresence, UserStats as UserStatsPacket};
use bancho_protocol::messages::Message;
use bancho_protocol::structures::{Mode, UserAction};

use crate::models::UserStats;
use crate::state::{PlayerStatus, Session};

pub fn presence(session: &Session, mode: Mode, silence_end: i64) -> Vec<u8> {
    let _ = silence_end;
    Message::serialize(UserPresence::new(
        session.user_id,
        &session.username,
        session.utc_offset,
        session.country,
        mode,
        session.bancho_privileges(),
        0.0,
        0.0,
    ))
}

pub async fn presence_for(session: &Session) -> Vec<u8> {
    let status = session.status.lock().await;
    presence(session, status.mode, session.silence_end)
}

pub async fn stats(session: &Session, user_stats: &UserStats) -> Vec<u8> {
    let status = session.status.lock().await;
    stats_for_status(session, &status, user_stats)
}

pub fn stats_for_status(session: &Session, status: &PlayerStatus, user_stats: &UserStats) -> Vec<u8> {
    let action = UserAction {
        action: status.action,
        info_text: &status.info_text,
        beatmap_md5: &status.map_md5,
        mods: bancho_protocol::structures::Mods::from_bits_truncate(status.mods),
        mode: status.mode,
        beatmap_id: status.map_id,
    };
    Message::serialize(UserStatsPacket {
        user_id: session.user_id,
        action,
        ranked_score: user_stats.rscore,
        // The client expects a 0.0-1.0 fraction here (it renders n * 100%),
        // while `stats.acc` is stored as a percentage (bancho.py packets.py).
        accuracy: (user_stats.acc / 100.0) as f32,
        plays: user_stats.plays as i32,
        total_score: user_stats.tscore,
        global_rank: user_stats.rank as i32,
        performance: user_stats.pp as u16,
    })
}

pub async fn user_panel(session: &Session, user_stats: &UserStats) -> Vec<u8> {
    let mut data = presence_for(session).await;
    data.extend(stats(session, user_stats).await);
    data
}

pub fn pong() -> Vec<u8> {
    Message::serialize(Pong)
}
