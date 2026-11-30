use sqlx::FromRow;

#[derive(Debug, Clone, FromRow)]
#[allow(dead_code)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub safe_username: String,
    pub email: String,
    pub password_hash: String,
    #[sqlx(rename = "priv")]
    pub privileges: i64,
    pub country: String,
    pub silence_end: i64,
    pub donor_end: i64,
    pub latest_activity: i64,
    pub preferred_mode: i64,
    pub userpage: String,
    pub signature: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, FromRow, Default)]
#[allow(dead_code)]
pub struct UserStats {
    pub userid: i64,
    pub mode: i64,
    pub tscore: i64,
    pub rscore: i64,
    pub pp: f64,
    pub plays: i64,
    pub playtime: i64,
    pub acc: f64,
    pub max_combo: i64,
    pub total_hits: i64,
    pub xh_count: i64,
    pub x_count: i64,
    pub sh_count: i64,
    pub s_count: i64,
    pub a_count: i64,
    pub rank: i64,
    pub country_rank: i64,
}

#[derive(Debug, Clone, FromRow)]
#[allow(dead_code)]
pub struct Beatmap {
    pub md5: String,
    pub id: i64,
    pub set_id: i64,
    pub status: i64,
    pub artist: String,
    pub title: String,
    pub version: String,
    pub creator: String,
    pub filename: String,
    pub last_update: String,
    pub total_length: i64,
    pub max_combo: i64,
    pub frozen: i64,
    pub plays: i64,
    pub passes: i64,
    pub mode: i64,
    pub bpm: f64,
    pub cs: f64,
    pub ar: f64,
    pub od: f64,
    pub hp: f64,
    pub diff: f64,
    pub submit_date: String,
}

#[derive(Debug, Clone, FromRow)]
#[allow(dead_code)]
pub struct Score {
    pub id: i64,
    pub map_md5: String,
    pub userid: i64,
    pub score: i64,
    pub pp: f64,
    pub acc: f64,
    pub max_combo: i64,
    pub mods: i64,
    pub n300: i64,
    pub n100: i64,
    pub n50: i64,
    pub nmiss: i64,
    pub ngeki: i64,
    pub nkatu: i64,
    pub grade: String,
    pub status: i64,
    pub submitted_at: i64,
    pub mode: i64,
    pub play_time: i64,
    pub client_flags: i64,
    pub replay_md5: String,
    pub online_checksum: String,
    pub perfect: i64,
}
