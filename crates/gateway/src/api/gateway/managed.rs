//! The local client and upstream profiles have independent login lifetimes.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::{config::Config, state::AppState};
use axum::body::to_bytes;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::Router;
use bancho_protocol::messages::server::Restart;
use bancho_protocol::messages::{Message, MessageType};

use super::{agent, chat, profiles, wire};

mod credentials;
use credentials::LoginRequest;

type Credentials = (String, String);
static ACCOUNTS: OnceLock<Vec<Account>> = OnceLock::new();

#[derive(Default, serde::Deserialize)]
struct Account {
    remote_user: Option<String>,
    local: Option<LocalAccount>,
}

#[derive(serde::Deserialize)]
struct LocalAccount {
    name: String,
    password_hash: String,
    avatar: Option<String>,
    status_source: String,
    #[serde(skip)]
    runtime: tokio::sync::OnceCell<LocalRuntime>,
}

pub(super) struct LocalRuntime {
    pub state: Arc<AppState>,
    pub router: Router,
}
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
        [initial_alias, active_alias, target_alias]: [&str; 3],
    ) -> bool {
        if password.is_empty() {
            return false;
        }
        let matches_name = |account: &Credentials, alias: &str| {
            let alias = alias.trim();
            username.eq_ignore_ascii_case(&account.0)
                || (!alias.is_empty() && username.eq_ignore_ascii_case(alias))
        };
        let initial = self
            .initial_client_login
            .as_ref()
            .or(self.client_login.as_ref());
        let active = self
            .active_web_login
            .as_ref()
            .or(self.client_login.as_ref());
        let accepted_pair = [
            (initial, initial_alias),
            (active, active_alias),
            (self.client_login.as_ref(), ""),
            (target, target_alias),
        ]
        .into_iter()
        .any(|(account, alias)| {
            account.is_some_and(|account| password == account.1 && matches_name(account, alias))
        });

        // After a successful switch, stable may use the active account's name
        // with the password still configured at the original desktop launch.
        accepted_pair
            || self
                .active_web_login
                .as_ref()
                .zip(initial)
                .is_some_and(|(active, initial)| {
                    password == initial.1 && matches_name(active, active_alias)
                })
    }

    fn acknowledge(&mut self, original: &[u8], aliases: [&str; 3]) -> Option<PreparedLogin> {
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
    let accounts: Vec<Account> =
        serde_json::from_reader(std::io::stdin().lock().take(1024 * 1024))?;
    anyhow::ensure!(
        accounts.len() == count && count != 0,
        "gateway profile input mismatch"
    );
    ACCOUNTS
        .set(accounts)
        .map_err(|_| anyhow::anyhow!("gateway sessions already initialized"))
}

pub(super) async fn local_runtime(index: usize) -> anyhow::Result<&'static LocalRuntime> {
    let account =
        local_account(index).ok_or_else(|| anyhow::anyhow!("missing local player settings"))?;
    account
        .runtime
        .get_or_try_init(|| async move {
            let profile = &profiles()[index];
            let mut config = Config::from_env();
            config.gateway_mode = false;
            config.managed_local = true;
            config.local_supporter = profile.osu_supporter;
            config.local_status_source = account.status_source.clone();
            config.data_dir = st_core::paths::local_server_dir(&profile.id);
            config.beatmaps_dir = config.data_dir.join("beatmaps");
            config.database_url = format!(
                "sqlite://{}/osu.db",
                config.data_dir.display().to_string().replace('\\', "/")
            );
            let pool = crate::db::connect(&config).await?;
            crate::local_server::prepare_player(
                &config,
                &pool,
                &account.name,
                &account.password_hash,
                account.avatar.as_deref(),
            )
            .await?;
            crate::local_server::index_songs(config.clone(), pool.clone());
            let state = AppState::new(config, pool);
            let router = crate::api::router(state.clone());
            Ok(LocalRuntime { state, router })
        })
        .await
}

fn local_account(index: usize) -> Option<&'static LocalAccount> {
    ACCOUNTS.get()?.get(index)?.local.as_ref()
}

fn local_login_body(index: usize, original: &[u8]) -> Option<Vec<u8>> {
    let local = local_account(index)?;
    let client = std::str::from_utf8(original).ok()?.splitn(3, '\n').nth(2)?;
    Some(format!("{}\n{}\n{client}", local.name, local.password_hash).into_bytes())
}

pub(super) fn route() -> Option<(usize, bool)> {
    ACCOUNTS.get()?;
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
            [&profile_alias(0), &profile_alias(index), ""],
        )
        .then(|| target_login.clone())
}

pub(super) fn local_score_token(index: usize, password: &str) -> Option<HeaderValue> {
    let session = SESSION.lock().unwrap();
    if session.index != index || password.is_empty() {
        return None;
    }
    let (_, known_password) = session
        .active_web_login
        .as_ref()
        .or(session.client_login.as_ref())?;
    if password != known_password {
        return None;
    }
    session.token.clone()
}

pub(super) fn local_web_login(
    index: usize,
    username: &str,
    password: &str,
    alias: &str,
) -> Option<Credentials> {
    let session = SESSION.lock().unwrap();
    if session.index != index {
        return None;
    }
    let target = session
        .active_web_login
        .as_ref()
        .or(session.client_login.as_ref())?;
    session
        .accepts_login(
            username,
            password,
            None,
            [&profile_alias(0), alias, alias],
        )
        .then(|| target.clone())
}

fn profile_alias(index: usize) -> String {
    profiles()
        .get(index)
        .map(|profile| {
            super::profile::effective(profile, super::current_user_id(profile)).local_nickname
        })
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
    let accounts = ACCOUNTS.get()?;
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
        [&profile_alias(0), &profile_alias(index), ""],
    ) {
        return None;
    }
    if profiles().get(index)?.is_local {
        return local_login_body(index, original);
    }
    if index == 0 {
        return Some(session.native_request.as_ref()?.body.as_bytes().to_vec());
    }
    let expected_name = accounts.get(index)?.remote_user.as_deref()?;
    let login = credentials::for_profile(profiles().get(index)?, expected_name)?;
    Some(login.body.into_bytes())
}

pub(super) fn take_prepared(original: &[u8]) -> Option<PreparedLogin> {
    let mut session = SESSION.lock().unwrap();
    let target = session.pending.as_ref()?.index;
    let aliases = [
        &*profile_alias(0),
        &*profile_alias(session.index),
        &*profile_alias(target),
    ];
    session.acknowledge(original, aliases)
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
            if !profile.is_local {
                credentials::remember(profile, login, request);
            }
        }
    }
}

pub(super) async fn switch(name: &str, headers: &HeaderMap) -> Vec<u8> {
    trace(format_args!("received !profile command"));
    match prepare_switch(name, headers).await {
        Ok((name, can_submit)) => {
            let mut reply = chat::chat_packet(&format!("Вход на {name} подтверждён. Переподключаю."));
            if !can_submit {
                reply.extend(chat::chat_packet(
                    "Для отправки скоров выбери этот профиль в osu!ST и запусти игру через менеджер.",
                ));
            }
            reply.extend(Message::serialize(Restart { milliseconds: 100 }));
            reply
        }
        Err(message) => {
            trace(format_args!("switch stopped: {message}"));
            chat::chat_packet(message)
        }
    }
}

async fn prepare_switch(name: &str, headers: &HeaderMap) -> Result<(String, bool), &'static str> {
    let accounts = ACCOUNTS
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
        let request = if target.is_local || index == 0 {
            session.native_request.clone()
        } else {
            accounts[index]
                .remote_user
                .as_deref()
                .and_then(|username| credentials::for_profile(target, username))
        }
        .ok_or("Открой этот профиль через менеджер и один раз войди в osu!.")?;
        (session.generation, request)
    };
    let login = if target.is_local {
        prepare_local_login(index, request.body.as_bytes()).await?
    } else {
        prepare_remote_login(index, request).await?
    };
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
        "target login accepted; awaiting client reconnect"
    ));
    Ok((target.name.clone(), index == 0 && target.is_local))
}

async fn prepare_local_login(index: usize, original: &[u8]) -> Result<PreparedLogin, &'static str> {
    let body = local_login_body(index, original)
        .ok_or("Заполни ник и пароль локального профиля в osu!ST.")?;
    let web_login = credentials(&body).ok_or("Не удалось подготовить локальный вход.")?;
    let runtime = local_runtime(index).await.map_err(|error| {
        tracing::warn!(%error, "could not start target local profile");
        "Не удалось открыть базу локального профиля."
    })?;
    let response = crate::api::bancho::login(runtime.state.clone(), body.into()).await;
    let token = response
        .headers()
        .get("cho-token")
        .cloned()
        .ok_or("Локальный сервер не подтвердил вход.")?;
    let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .map_err(|_| "Не удалось прочитать ответ локального сервера.")?;
    if !accepted_login(&bytes) {
        return Err("Локальный сервер не подтвердил вход.");
    }
    Ok(PreparedLogin {
        index,
        username: web_login.0.clone(),
        token,
        bytes: bytes.to_vec(),
        web_login,
        expires: Instant::now() + Duration::from_secs(30),
    })
}

async fn prepare_remote_login(
    index: usize,
    request: LoginRequest,
) -> Result<PreparedLogin, &'static str> {
    let web_login = credentials(request.body.as_bytes())
        .ok_or("Сохранённый запрос входа этого профиля недоступен.")?;
    let username = web_login.0.clone();
    let url = format!("https://{}/", request.host);
    trace(format_args!(
        "checking upstream login for profile index {index} at {}",
        request.host
    ));
    tokio::task::spawn_blocking(move || {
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
    .map_err(|_| "Не удалось завершить вход.")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaderboard_accepts_the_configured_alias_only_with_matching_credentials() {
        let mut session = Session::new();
        session.client_login = Some(("Player".into(), "hash".into()));
        let aliases = ["Local Name", "", ""];
        assert!(session.accepts_login("player", "hash", None, aliases));
        assert!(session.accepts_login("local name", "hash", None, aliases));
        assert!(!session.accepts_login("Local Name", "unrelated", None, aliases));
        assert!(!session.accepts_login("Other Player", "hash", None, aliases));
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
            .acknowledge(b"someone else\nrealistic-hash\nmetadata", [""; 3])
            .is_none());
        assert_eq!(session.index, 0);
        assert_eq!(session.token.as_ref().unwrap(), "realistic");
        assert!(session
            .acknowledge(b"realistic-user\nrealistic-hash\nmetadata", [""; 3])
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
            .acknowledge(b"akatsuki-user\nunknown-hash\nmetadata", [""; 3])
            .is_none());
        assert_eq!(session.index, 1);
        assert!(session
            .acknowledge(b"akatsuki-user\nrealistic-hash\nmetadata", [""; 3])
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
