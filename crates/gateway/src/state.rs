use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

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
