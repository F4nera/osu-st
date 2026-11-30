//! The local client and upstream profiles have independent login lifetimes.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::http::{header, HeaderMap, HeaderValue};
use bancho_protocol::messages::server::Restart;
use bancho_protocol::messages::{Message, MessageType};

use super::{agent, chat, profiles, wire};

mod credentials;
use credentials::LoginRequest;

type Credentials = (String, String);
static PROFILE_USERS: OnceLock<Vec<Option<String>>> = OnceLock::new();
static SESSION: Mutex<Session> = Mutex::new(Session::new());
static TRACE_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn trace(event: std::fmt::Arguments<'_>) {
    let Some(update_trace) = std::env::var_os("OSU_ST_UPDATE_TRACE") else {
        return;
    };
    let Ok(_guard) = TRACE_LOCK.lock() else {
        return;
    };
    let path = PathBuf::from(update_trace).with_file_name("profile-switch.log");
    let Ok(mut file) = OpenOptions::new().append(true).create(true).open(path) else {
        return;
    };
    let _ = writeln!(
        file,
        "{} gateway PID {}: {event}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        std::process::id()
    );
}

pub(super) fn contains_restart(bytes: &[u8]) -> bool {
    wire::packets(bytes)
        .flatten()
        .any(|packet| packet.id == MessageType::Restart as u16 && packet.flags == 0)
}

struct Session {
    index: usize,
    generation: u64,
    token: Option<HeaderValue>,
    client_login: Option<Credentials>,
    initial_client_login: Option<Credentials>,
    active_web_login: Option<Credentials>,
    native_request: Option<LoginRequest>,
    pending: Option<PreparedLogin>,
}

impl Session {
    const fn new() -> Self {
        Self {
            index: 0,
            generation: 0,
            token: None,
            client_login: None,
            initial_client_login: None,
            active_web_login: None,
            native_request: None,
            pending: None,
        }
    }

    fn accepts_login(
        &self,
        username: &str,
        password: &str,
        target: Option<&Credentials>,
        aliases: &[&str],
    ) -> bool {
        let accounts = [
            self.initial_client_login.as_ref(),
            self.client_login.as_ref(),
            self.active_web_login.as_ref(),
            target,
        ];
        // Stable may retain the original password while taking the username
        // from the latest server login. Both must still be known to this session.
        let known_secret = !password.is_empty()
            && accounts
                .iter()
                .flatten()
                .any(|account| password == account.1);
        let known_name = accounts
            .iter()
            .flatten()
            .any(|account| username.eq_ignore_ascii_case(&account.0))
            || aliases.iter().any(|alias| {
                !alias.trim().is_empty() && username.eq_ignore_ascii_case(alias.trim())
            });
        known_secret && known_name
    }

    fn acknowledge(&mut self, original: &[u8], aliases: &[&str]) -> Option<PreparedLogin> {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Instant::now() > pending.expires)
        {
            self.pending = None;
            trace(format_args!(
                "prepared login expired before client reconnect"
            ));
        }
        let target = &self.pending.as_ref()?.web_login;
        let client_login = credentials(original)?;
        if !self.accepts_login(&client_login.0, &client_login.1, Some(target), aliases) {
            trace(format_args!(
                "client reconnect did not match any verified login for this switch"
            ));
            return None;
        }
        let pending = self.pending.take()?;
        self.index = pending.index;
        self.token = Some(pending.token.clone());
        self.client_login = Some(client_login);
        self.active_web_login = Some(pending.web_login.clone());
        self.generation += 1;
        trace(format_args!(
            "client reconnected; routed to profile index {}",
            self.index
        ));
        Some(pending)
    }
}

pub(super) struct PreparedLogin {
    pub index: usize,
    pub username: String,
    pub token: HeaderValue,
    pub bytes: Vec<u8>,
    web_login: Credentials,
    expires: Instant,
}

pub(super) fn initialize(count: usize) -> anyhow::Result<()> {
    // The second item is the game's encrypted config value. Network logins
    // must come from a previously accepted request, never from that value.
    let accounts: Vec<Option<(String, serde::de::IgnoredAny)>> =
        serde_json::from_reader(std::io::stdin().lock().take(1024 * 1024))?;
    anyhow::ensure!(
        accounts.len() == count && count != 0,
        "gateway profile input mismatch"
    );
    PROFILE_USERS
        .set(
            accounts
                .into_iter()
                .map(|entry| entry.map(|(name, _)| name))
                .collect(),
        )
        .map_err(|_| anyhow::anyhow!("gateway sessions already initialized"))
}

pub(super) fn route() -> Option<(usize, bool)> {
    PROFILE_USERS.get()?;
    let session = SESSION.lock().unwrap();
    Some((session.index, session.active_web_login.is_some()))
}

pub(super) fn leaderboard_login(
    index: usize,
    username: &str,
    password: &str,
) -> Option<Credentials> {
    let session = SESSION.lock().unwrap();
    if session.index != index {
        return None;
    }
    let target_login = session.active_web_login.as_ref()?;
    session
        .accepts_login(
            username,
            password,
            None,
            &[profile_alias(0), profile_alias(index)],
        )
        .then(|| target_login.clone())
}

fn profile_alias(index: usize) -> &'static str {
    profiles()
        .get(index)
        .map(|profile| profile.local_nickname.as_str())
        .unwrap_or_default()
}

pub(super) fn accepted_login(bytes: &[u8]) -> bool {
    wire::is_valid_stream(bytes)
        && wire::packets(bytes).flatten().any(|packet| {
            packet.id == 5
                && packet.flags == 0
                && packet.payload.len() == 4
                && i32::from_le_bytes(packet.payload.try_into().unwrap()) > 0
        })
}

pub(super) fn poll_authorized(headers: &HeaderMap) -> bool {
    let session = SESSION.lock().unwrap();
    session
        .token
        .as_ref()
        .is_some_and(|token| headers.get("osu-token") == Some(token))
}

fn credentials(body: &[u8]) -> Option<Credentials> {
    let mut lines = std::str::from_utf8(body).ok()?.splitn(3, '\n');
    let username = lines.next()?.trim_end_matches('\r');
    let secret = lines.next()?.trim_end_matches('\r');
    let _ = lines.next()?;
    Some((username.to_owned(), secret.to_owned()))
}

impl LoginRequest {
    fn capture(host: &str, body: &[u8], headers: &HeaderMap) -> Option<Self> {
        let headers = headers
            .iter()
            .filter_map(|(name, value)| {
                let allowed = name == header::USER_AGENT
                    || name == header::CONTENT_TYPE
                    || (name.as_str().starts_with("osu-") && name != "osu-token");
                if allowed {
                    Some((name.to_string(), value.to_str().ok()?.to_owned()))
                } else {
                    None
                }
            })
            .collect();
        Some(Self {
            host: host.to_owned(),
            body: std::str::from_utf8(body).ok()?.to_owned(),
            headers,
        })
    }
}

pub(super) fn login_body(index: usize, original: &[u8]) -> Option<Vec<u8>> {
    let users = PROFILE_USERS.get()?;
    let session = SESSION.lock().unwrap();
    if session.index != index {
        return None;
    }
    if index == 0 && session.active_web_login.is_none() {
        return Some(original.to_vec());
    }
    let (username, password) = credentials(original)?;
    if !session.accepts_login(
        &username,
        &password,
        None,
        &[profile_alias(0), profile_alias(index)],
    ) {
        return None;
    }
    if index == 0 {
        return Some(session.native_request.as_ref()?.body.as_bytes().to_vec());
    }
    let expected_name = users.get(index)?.as_deref()?;
    let login = credentials::for_profile(profiles().get(index)?, expected_name)?;
    Some(login.body.into_bytes())
}

pub(super) fn take_prepared(original: &[u8]) -> Option<PreparedLogin> {
    let mut session = SESSION.lock().unwrap();
    let target = session.pending.as_ref()?.index;
    let aliases = [
        profile_alias(0),
        profile_alias(session.index),
        profile_alias(target),
    ];
    session.acknowledge(original, &aliases)
}

pub(super) fn save_login(
    index: usize,
    token: HeaderValue,
    original: &[u8],
    source: &HeaderMap,
    upstream_host: &str,
) {
    let mut session = SESSION.lock().unwrap();
    if session.index != index {
        return;
    }
    session.generation += 1;
    session.pending = None;
    session.token = Some(token);
    session.client_login = credentials(original);
    if index == 0 && session.active_web_login.is_none() {
        session.initial_client_login = session.client_login.clone();
        session.native_request = LoginRequest::capture(upstream_host, original, source);
        if let (Some(profile), Some(login), Some(request)) = (
            profiles().first(),
            session.client_login.as_ref(),
            session.native_request.as_ref(),
        ) {
            credentials::remember(profile, login, request);
        }
    }
}

pub(super) async fn switch(name: &str, headers: &HeaderMap) -> Vec<u8> {
    trace(format_args!("received !profile command"));
    match prepare_switch(name, headers).await {
        Ok(name) => {
            let mut reply =
                chat::chat_packet(&format!("Вход на {name} подтверждён. Переподключаю."));
            reply.extend(Message::serialize(Restart { milliseconds: 100 }));
            reply
        }
        Err(message) => {
            trace(format_args!("switch stopped: {message}"));
            chat::chat_packet(message)
        }
    }
}

async fn prepare_switch(name: &str, headers: &HeaderMap) -> Result<String, &'static str> {
    let users = PROFILE_USERS
        .get()
        .ok_or("Переключение доступно при запуске через osu!ST.")?;
    if name.is_empty() {
        return Err("Пример: !profile Akatsuki");
    }
    let mut matching = profiles()
        .iter()
        .enumerate()
        .filter(|(_, p)| p.name.eq_ignore_ascii_case(name));
    let (index, target) = matching
        .next()
        .ok_or("Включённый профиль с таким именем не найден.")?;
    if matching.next().is_some() {
        return Err("Несколько профилей имеют это имя. Используй уникальные имена.");
    }
    let (generation, request) = {
        let session = SESSION.lock().unwrap();
        if session.token.as_ref() != headers.get("osu-token") || session.token.is_none() {
            return Err("Дождись завершения входа в игру.");
        }
        if session.index == index {
            return Err("Этот профиль уже активен.");
        }
        if session
            .pending
            .as_ref()
            .is_some_and(|pending| Instant::now() <= pending.expires)
        {
            return Err("Переключение уже выполняется.");
        }
        let request = if index == 0 {
            session.native_request.clone()
        } else {
            users[index]
                .as_deref()
                .and_then(|username| credentials::for_profile(target, username))
        }
        .ok_or("Открой этот профиль через менеджер и один раз войди в osu!.")?;
        (session.generation, request)
    };
    let web_login = credentials(request.body.as_bytes())
        .ok_or("Сохранённый запрос входа этого профиля недоступен.")?;
    let username = web_login.0.clone();
    let url = format!("https://{}/", request.host);
    trace(format_args!(
        "checking upstream login for profile index {index} at {}",
        request.host
    ));
    let login = tokio::task::spawn_blocking(move || {
        let mut outgoing = agent()
            .post(&url)
            .timeout(Duration::from_secs(12))
            .set("Accept-Encoding", "identity");
        for (name, value) in &request.headers {
            outgoing = outgoing.set(name, value);
        }
        let response = outgoing
            .send_bytes(request.body.as_bytes())
            .map_err(|error| {
                match error {
                    ureq::Error::Status(status, _) => {
                        trace(format_args!("upstream returned HTTP {status}"))
                    }
                    ureq::Error::Transport(transport) => trace(format_args!(
                        "upstream transport failed: {:?}",
                        transport.kind()
                    )),
                }
                "Сервер не подтвердил вход. Текущий профиль сохранён."
            })?;
        let token = response
            .header("cho-token")
            .filter(|value| !value.is_empty())
            .and_then(|value| HeaderValue::from_str(value).ok());
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(8 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|_| "Не удалось прочитать ответ сервера.")?;
        if !accepted_login(&bytes) {
            let rejection = wire::packets(&bytes)
                .flatten()
                .find(|packet| packet.id == 5 && packet.flags == 0)
                .and_then(|packet| <[u8; 4]>::try_from(packet.payload).ok())
                .map(i32::from_le_bytes);
            trace(format_args!(
                "upstream login not accepted; result code {rejection:?}"
            ));
            if rejection == Some(-2) {
                return Err(
                    "Сервер отклонил версию клиента. Проверь вход в этот профиль через менеджер.",
                );
            }
            return Err("Сервер не подтвердил вход. Текущий профиль сохранён.");
        }
        let token = token.ok_or_else(|| {
            trace(format_args!(
                "upstream response had no usable session token"
            ));
            "Сервер не подтвердил вход. Текущий профиль сохранён."
        })?;
        Ok(PreparedLogin {
            index,
            username,
            token,
            bytes,
            web_login,
            expires: Instant::now() + Duration::from_secs(30),
        })
    })
    .await
    .map_err(|_| "Не удалось завершить вход.")??;
    let mut session = SESSION.lock().unwrap();
    if session.generation != generation
        || session
            .pending
            .as_ref()
            .is_some_and(|pending| Instant::now() <= pending.expires)
    {
        return Err("Состояние входа изменилось. Повтори команду.");
    }
    session.pending = Some(login);
    trace(format_args!(
        "upstream login accepted; awaiting client reconnect"
    ));
    Ok(target.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaderboard_accepts_the_configured_alias_only_with_matching_credentials() {
        let mut session = Session::new();
        session.client_login = Some(("Player".into(), "hash".into()));
        let aliases = ["Local Name"];
        assert!(session.accepts_login("player", "hash", None, &aliases));
        assert!(session.accepts_login("local name", "hash", None, &aliases));
        assert!(!session.accepts_login("Local Name", "unrelated", None, &aliases));
        assert!(!session.accepts_login("Other Player", "hash", None, &aliases));
    }

    #[test]
    fn reuses_the_selected_profiles_confirmed_request() {
        let body = b"target\r\ntarget-hash\r\nb20260101|0|0|client-data\r\n";
        let mut headers = HeaderMap::new();
        headers.insert("osu-version", HeaderValue::from_static("b20260101"));
        headers.insert("osu-token", HeaderValue::from_static("do not forward"));
        headers.insert(header::COOKIE, HeaderValue::from_static("do not forward"));
        let request = LoginRequest::capture("ce.ppy.sh", body, &headers).unwrap();
        assert_eq!(request.host, "ce.ppy.sh");
        assert_eq!(request.body.as_bytes(), body);
        assert_eq!(
            request.headers,
            [("osu-version".to_owned(), "b20260101".to_owned())]
        );
    }

    #[test]
    fn a_login_rejection_cannot_complete_a_profile_switch() {
        let mut response = Vec::new();
        wire::append_packet(&mut response, 5, 0, &(-1i32).to_le_bytes());
        assert!(!accepted_login(&response));
        response.clear();
        wire::append_packet(&mut response, 5, 0, &123i32.to_le_bytes());
        assert!(accepted_login(&response));
        response.push(0);
        assert!(!accepted_login(&response));
    }

    #[test]
    fn client_can_return_to_the_initial_profile_with_its_updated_login() {
        let mut session = Session::new();
        session.client_login = Some(("realistic-user".into(), "realistic-hash".into()));
        session.initial_client_login = session.client_login.clone();
        session.token = Some(HeaderValue::from_static("realistic"));
        session.pending = Some(PreparedLogin {
            index: 1,
            username: "akatsuki-user".into(),
            token: HeaderValue::from_static("akatsuki"),
            bytes: vec![],
            web_login: ("akatsuki-user".into(), "akatsuki-hash".into()),
            expires: Instant::now() + Duration::from_secs(30),
        });
        assert!(session
            .acknowledge(b"someone else\nrealistic-hash\nmetadata", &[])
            .is_none());
        assert_eq!(session.index, 0);
        assert_eq!(session.token.as_ref().unwrap(), "realistic");
        assert!(session
            .acknowledge(b"realistic-user\nrealistic-hash\nmetadata", &[])
            .is_some());
        assert_eq!(session.index, 1);
        assert_eq!(session.token.as_ref().unwrap(), "akatsuki");

        session.pending = Some(PreparedLogin {
            index: 0,
            username: "realistic-user".into(),
            token: HeaderValue::from_static("realistic-second"),
            bytes: vec![],
            web_login: ("realistic-user".into(), "realistic-hash".into()),
            expires: Instant::now() + Duration::from_secs(30),
        });
        assert!(session
            .acknowledge(b"akatsuki-user\nunknown-hash\nmetadata", &[])
            .is_none());
        assert_eq!(session.index, 1);
        assert!(session
            .acknowledge(b"akatsuki-user\nrealistic-hash\nmetadata", &[])
            .is_some());
        assert_eq!(session.index, 0);
        assert_eq!(session.token.as_ref().unwrap(), "realistic-second");
        assert_eq!(
            session.active_web_login.as_ref().unwrap().0,
            "realistic-user"
        );
        assert_eq!(session.client_login.as_ref().unwrap().0, "akatsuki-user");
    }
}
