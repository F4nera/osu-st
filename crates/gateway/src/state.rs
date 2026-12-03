use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bancho_protocol::structures::{Action, Country, Mode, Privileges};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Notify, RwLock};

use crate::config::Config;

#[derive(Debug, Clone)]
pub struct PlayerStatus {
    pub action: Action,
    pub info_text: String,
    pub map_md5: String,
    pub selected_map: Option<String>,
    pub leaderboard_mods_view: Option<i64>,
    pub mods: u32,
    pub mode: Mode,
    pub map_id: i32,
    completed_submission: Option<CompletedSubmission>,
}

#[derive(Debug, Clone)]
struct CompletedSubmission {
    map_md5: String,
    mode: i64,
    next_action: Action,
    received_at: Instant,
}

impl Default for PlayerStatus {
    fn default() -> Self {
        Self {
            action: Action::Idle,
            info_text: String::new(),
            map_md5: String::new(),
            selected_map: None,
            leaderboard_mods_view: None,
            mods: 0,
            mode: Mode::Standard,
            map_id: 0,
            completed_submission: None,
        }
    }
}

impl PlayerStatus {
    pub fn local_score_mode(&self) -> i64 {
        crate::local_server::score_mode(self.mode as i64, self.mods as i64)
    }

    pub fn has_active_play(&self) -> bool {
        matches!(
            self.action,
            Action::Playing
                | Action::Multiplaying
                | Action::Testing
                | Action::Paused
                | Action::Submitting
        )
    }

    pub fn record_local_submission(&mut self, map_md5: &str, mode: i64, passed: bool) {
        self.completed_submission = Some(CompletedSubmission {
            map_md5: map_md5.to_owned(),
            mode,
            next_action: if passed {
                Action::Ranking
            } else {
                Action::Idle
            },
            received_at: Instant::now(),
        });
        self.finish_local_submission();
    }

    pub fn local_action_changed(&mut self) {
        if matches!(
            self.action,
            Action::Playing | Action::Multiplaying | Action::Testing
        ) {
            self.completed_submission = None;
        } else {
            self.finish_local_submission();
        }
    }

    fn finish_local_submission(&mut self) {
        let Some(completed) = &self.completed_submission else {
            return;
        };
        if completed.received_at.elapsed() > Duration::from_secs(30) {
            self.completed_submission = None;
            return;
        }
        if self.action == Action::Submitting
            && self.local_score_mode() == completed.mode
            && (self.map_md5.is_empty() || self.map_md5.eq_ignore_ascii_case(&completed.map_md5))
        {
            self.action = completed.next_action;
            self.info_text.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_submitting_action_resolves_only_for_the_completed_play() {
        let mut status = PlayerStatus {
            action: Action::Playing,
            map_md5: "finished".to_owned(),
            mods: 1 << 7,
            ..Default::default()
        };
        status.record_local_submission("finished", 4, true);
        assert_eq!(status.action, Action::Playing);
        status.action = Action::Submitting;
        status.info_text = "Submission complete!".to_owned();
        status.local_action_changed();
        assert_eq!(status.action, Action::Ranking);
        assert!(status.info_text.is_empty());

        status.action = Action::Playing;
        status.local_action_changed();
        status.action = Action::Submitting;
        status.local_action_changed();
        assert_eq!(status.action, Action::Submitting);
        status.record_local_submission("another-map", 4, false);
        assert_eq!(status.action, Action::Submitting);
        status.record_local_submission("finished", 4, false);
        assert_eq!(status.action, Action::Idle);
    }
}

pub struct Session {
    pub token: String,
    pub user_id: i32,
    pub username: String,
    pub privileges: u32,
    pub country: Country,
    pub utc_offset: i8,
    pub status: Mutex<PlayerStatus>,
    queue: Mutex<VecDeque<u8>>,
    queue_ready: Notify,
    pub friends: Mutex<Vec<i32>>,
    pub channels: Mutex<Vec<String>>,
    #[allow(dead_code)]
    pub silence_end: i64,
    #[allow(dead_code)]
    pub pm_private: bool,
    #[allow(dead_code)]
    pub login_time: i64,
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        token: String,
        user_id: i32,
        username: String,
        privileges: u32,
        country: Country,
        utc_offset: i8,
        mode: Mode,
        silence_end: i64,
        pm_private: bool,
    ) -> Self {
        Self {
            token,
            user_id,
            username,
            privileges,
            country,
            utc_offset,
            status: Mutex::new(PlayerStatus {
                mode,
                ..Default::default()
            }),
            queue: Mutex::new(VecDeque::new()),
            queue_ready: Notify::new(),
            friends: Mutex::new(Vec::new()),
            channels: Mutex::new(Vec::new()),
            silence_end,
            pm_private,
            login_time: chrono::Utc::now().timestamp(),
        }
    }

    pub async fn enqueue(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut queue = self.queue.lock().await;
        queue.extend(data.iter().copied());
        self.queue_ready.notify_one();
    }

    pub async fn wait_and_drain(&self, timeout: Duration) -> Vec<u8> {
        tokio::time::timeout(timeout, async {
            loop {
                let ready = self.queue_ready.notified();
                let data = self.drain().await;
                if !data.is_empty() {
                    return data;
                }
                ready.await;
            }
        })
        .await
        .unwrap_or_default()
    }

    pub async fn drain(&self) -> Vec<u8> {
        let mut queue = self.queue.lock().await;
        queue.drain(..).collect()
    }

    pub fn bancho_privileges(&self) -> Privileges {
        // keep the same bits the client understands (player & supporter)
        let mut privs = Privileges::empty();
        if self.privileges & 1 != 0 {
            privs |= Privileges::Player;
        }
        if self.privileges & 2 != 0 {
            privs |= Privileges::Moderator;
        }
        if self.privileges & 4 != 0 || self.privileges & 1 != 0 {
            privs |= Privileges::Supporter;
        }
        privs
    }
}

pub struct AppState {
    pub config: Arc<Config>,
    pub pool: SqlitePool,
    pub sessions: RwLock<HashMap<String, Arc<Session>>>,
    pub user_sessions: RwLock<HashMap<i32, String>>,
    /// Cache of successful web authentications: key -> (user_id, expires_at).
    pub auth_cache: RwLock<HashMap<String, (i64, i64)>>,
    /// Unix timestamp of process start, used by the admin API.
    pub started_at: i64,
}

impl AppState {
    pub fn new(config: Config, pool: SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            config: Arc::new(config),
            pool,
            sessions: RwLock::new(HashMap::new()),
            user_sessions: RwLock::new(HashMap::new()),
            auth_cache: RwLock::new(HashMap::new()),
            started_at: chrono::Utc::now().timestamp(),
        })
    }

    pub async fn session_by_token(&self, token: &str) -> Option<Arc<Session>> {
        self.sessions.read().await.get(token).cloned()
    }

    pub async fn session_by_user(&self, user_id: i32) -> Option<Arc<Session>> {
        let sessions = self.sessions.read().await;
        sessions.values().find(|s| s.user_id == user_id).cloned()
    }

    pub async fn online_sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.read().await.values().cloned().collect()
    }

    pub async fn add_session(&self, session: Arc<Session>) {
        self.user_sessions
            .write()
            .await
            .insert(session.user_id, session.token.clone());
        self.sessions
            .write()
            .await
            .insert(session.token.clone(), session);
    }

    pub async fn remove_session(&self, token: &str) -> Option<Arc<Session>> {
        let removed = self.sessions.write().await.remove(token);
        if let Some(session) = &removed {
            let mut user_sessions = self.user_sessions.write().await;
            if user_sessions.get(&session.user_id) == Some(&token.to_string()) {
                user_sessions.remove(&session.user_id);
            }
        }
        removed
    }

    pub async fn broadcast(&self, data: &[u8], except_user: Option<i32>) {
        let sessions = self.online_sessions().await;
        for session in sessions {
            if Some(session.user_id) == except_user {
                continue;
            }
            session.enqueue(data).await;
        }
    }
}
