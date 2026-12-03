use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;
use st_core::cert;
use st_core::config::AppConfig;
use st_core::hosts;
use st_core::i18n::{tr, Lang};
use st_core::mirrors::MirrorId;
use st_core::paths;
use st_core::process;
use st_core::profile::{normalize_server_domain, LocalServer, RemoteServer};
use st_core::session;

use crate::api_check;
use crate::gateway::{self, GatewayProcess};
use crate::theme::{
    BASE, CRUST, GREEN, LAVENDER, MANTLE, RED, SUBTEXT0, SUBTEXT1, SURFACE0, SURFACE1, TEXT,
};
use crate::update_restart::{self, Relaunch, UpdateEvent, UpdateWatch};

/// Where the user creates the OAuth application used by osu!direct.
const OAUTH_APP_URL: &str = "https://osu.ppy.sh/home/account/edit";
const DISPLAY_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Servers,
    Supporter,
    General,
    LocalServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectAction {
    ApplyHosts,
    RemoveHosts,
    Cert,
    Connect,
    Start,
    Shortcut,
    Stop,
    Logs,
}

struct LogEntry {
    time: String,
    text: String,
    error: bool,
}

/// Message from the background API check: the localized result and, when the
/// check succeeded, the round-trip time in milliseconds.
type ApiCheckMessage = (Result<String, String>, Option<u64>);

struct LocalPlayerResult {
    profile_id: String,
    form: crate::local_server::PlayerForm,
    register: bool,
    outcome: Result<(), String>,
}

pub struct App {
    config: AppConfig,
    lang: Lang,
    tab: Tab,
    log: VecDeque<LogEntry>,
    log_rx: Option<Receiver<String>>,
    gateway: Option<GatewayProcess>,
    game_pid: Option<u32>,
    update_restart_rx: Option<UpdateWatch>,
    launch_on_start: bool,
    ca_ok: bool,
    hosts_ok: bool,
    last_fs_check: Instant,
    dirty: bool,
    save_retry_at: Option<Instant>,
    toast: Option<(String, Instant, bool)>,
    api_rx: Option<Receiver<ApiCheckMessage>>,
    api_result: Option<Result<String, String>>,
    api_latency: Option<u64>,
    pending_delete: Option<String>,
    logo: Option<egui::TextureHandle>,
    display_text: HashMap<(String, &'static str), String>,
    local_server: crate::local_server::View,
    local_add_menu_open: bool,
    local_form_profile: String,
    local_registration: crate::local_server::PlayerForm,
    local_login: crate::local_server::PlayerForm,
    local_player_rx: Option<Receiver<LocalPlayerResult>>,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: AppConfig,
        icon: Option<egui::IconData>,
        startup_error: Option<String>,
        launch_on_start: bool,
    ) -> Self {
        crate::theme::apply(&cc.egui_ctx);
        #[cfg(windows)]
        crate::window_chrome::remove_system_top_border(cc);
        let logo = icon.map(|icon| {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            );
            cc.egui_ctx
                .load_texture("osu-st-logo", image, egui::TextureOptions::LINEAR)
        });
        let lang = config.language;
        let ca_ok = cert::ca_installed();
        let hosts_ok = hosts::is_applied();
        let elevation_ok = st_core::elevate::is_elevated();

        let mut app = Self {
            config,
            lang,
            tab: Tab::Servers,
            log: VecDeque::new(),
            log_rx: None,
            gateway: None,
            game_pid: None,
            update_restart_rx: None,
            launch_on_start: launch_on_start && startup_error.is_none(),
            ca_ok,
            hosts_ok,
            last_fs_check: Instant::now(),
            dirty: false,
            save_retry_at: None,
            toast: None,
            api_rx: None,
            api_result: None,
            api_latency: None,
            pending_delete: None,
            logo,
            display_text: HashMap::new(),
            local_server: Default::default(),
            local_add_menu_open: false,
            local_form_profile: String::new(),
            local_registration: Default::default(),
            local_login: Default::default(),
            local_player_rx: None,
        };

        app.note(
            format!(
                "osu!ST {} · {}",
                DISPLAY_VERSION,
                if elevation_ok {
                    tr(
                        lang,
                        "права администратора есть",
                        "administrator rights available",
                    )
                } else {
                    tr(
                        lang,
                        "без прав администратора",
                        "running without administrator rights",
                    )
                }
            ),
            false,
        );
        if !ca_ok {
            app.note(
                tr(
                    lang,
                    "локальный сертификат ещё не установлен",
                    "the local certificate is not installed yet",
                ),
                false,
            );
        }
        if let Some(message) = startup_error {
            app.note(message.clone(), true);
            app.toast(message, true);
        }
        // With OAuth credentials configured, measure the API latency on
        // startup so the status card can show it right away. This runs in the
        // background and never blocks the UI.
        if app.config.direct.is_configured() {
            app.start_api_check();
        }
        app
    }

    fn note(&mut self, text: impl Into<String>, error: bool) {
        self.log.push_back(LogEntry {
            time: chrono::Local::now().format("%H:%M:%S").to_string(),
            text: text.into(),
            error,
        });
        while self.log.len() > 2000 {
            self.log.pop_front();
        }
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some((text.into(), Instant::now(), error));
    }

    fn save(&mut self) {
        self.config.language = self.lang;
        if let Err(err) = self.config.save() {
            if self.save_retry_at.is_none() {
                let message = format!(
                    "{}: {err:#}",
                    tr(
                        self.lang,
                        "не удалось сохранить настройки",
                        "cannot save settings"
                    )
                );
                self.note(&message, true);
                self.toast(message, true);
            }
            self.save_retry_at = Some(Instant::now() + Duration::from_secs(2));
        } else {
            self.dirty = false;
            self.save_retry_at = None;
        }
    }

    fn selected_index(&self) -> Option<usize> {
        let id = self.config.active_profile.as_deref()?;
        self.config
            .profiles
            .iter()
            .position(|profile| profile.id == id)
    }

    fn poll_logs(&mut self) {
        let mut lines = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = self.log_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(line) => lines.push(line),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for line in lines {
            if (line.contains("osu_st_leaderboard_timing") && line.contains("leaderboard timing"))
                || line.contains("osu_st_mirror")
            {
                crate::log_line(&line);
            }
            self.note(line, false);
        }
        if disconnected {
            self.log_rx = None;
        }
    }

    fn poll_api(&mut self) {
        let mut result = None;
        if let Some(rx) = self.api_rx.as_ref() {
            match rx.try_recv() {
                Ok(value) => result = Some(value),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    result = Some((
                        Err(tr(
                            self.lang,
                            "проверка прервалась",
                            "the check was interrupted",
                        )
                        .to_string()),
                        None,
                    ));
                }
            }
        }
        if let Some((result, latency)) = result {
            self.api_rx = None;
            self.api_result = Some(result);
            self.api_latency = latency;
        }
    }

    fn check_gateway(&mut self) {
        let mut message = None;
        if let Some(gateway) = self.gateway.as_mut() {
            match gateway.child.try_wait() {
                Ok(Some(status)) => {
                    message = Some((
                        format!(
                            "{}: {status}",
                            tr(self.lang, "osu-gate завершился", "osu-gate exited")
                        ),
                        !status.success(),
                    ));
                }
                Ok(None) => {}
                Err(err) => {
                    message = Some((format!("osu-gate: {err}"), true));
                }
            }
        }
        if let Some((message, error)) = message {
            self.gateway = None;
            self.log_rx = None;
            self.note(message, error);
        }
    }

    fn refresh(&mut self) {
        if self.last_fs_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_fs_check = Instant::now();
        self.hosts_ok = hosts::is_applied();
        if let Some(pid) = self.game_pid {
            if !process::is_alive(pid) {
                self.game_pid = None;
                self.note(tr(self.lang, "osu! закрыта", "osu! has exited"), false);
            }
        }
    }

    fn poll_update_restart(&mut self) {
        let Some(receiver) = &self.update_restart_rx else {
            return;
        };
        let result = match receiver.receiver.try_recv() {
            Ok(UpdateEvent::ClosedUnprofiledGame) => {
                crate::log_line("osu!updater: terminated an unprofiled game after confirming a fresh runtime log");
                self.note(tr(self.lang,
                    "Завершён экземпляр osu!, который updater открыл без профиля. Жду завершения updater.",
                    "Closed the osu! instance the updater opened without the profile. Waiting for the updater."
                ), false);
                return;
            }
            Ok(UpdateEvent::UnconfirmedClient) => {
                crate::log_line("osu!updater: no confirmed unprofiled game after the update; left all game processes alone");
                self.note(tr(self.lang,
                    "После обновления не удалось подтвердить запуск игры без профиля. Проверь состояние osu!.",
                    "Could not confirm an unprofiled game after the update. Check the osu! window."
                ), false);
                return;
            }
            Ok(UpdateEvent::Finished(result)) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Ok(None),
        };
        self.update_restart_rx = None;
        match result {
            Ok(Some(launch)) => {
                if self
                    .config
                    .active()
                    .is_some_and(|profile| profile.id == launch.profile_id)
                    && self.config.game_dir().as_ref() == Some(&launch.game_dir)
                {
                    if launch.game_dir.join(".require_update").is_file() {
                        crate::log_line("osu!updater: another update is pending; skipped automatic profile relaunch");
                        self.note(tr(self.lang,
                            "osu! снова запрашивает обновление. Запусти профиль после завершения обновления.",
                            "osu! requested another update. Launch the profile after the update finishes."
                        ), true);
                        return;
                    }
                    self.note(
                        tr(
                            self.lang,
                            "Обновление завершено. Возвращаю запуск с -devserver.",
                            "Update finished. Restoring the launch with -devserver.",
                        ),
                        false,
                    );
                    if let Some(mut gateway) = self.gateway.take() {
                        gateway.stop();
                        self.log_rx = None;
                    }
                    crate::log_line("osu!updater: starting the launcher with the selected profile");
                    self.connect_inner(true, false);
                    if self.game_pid.is_none_or(|pid| !process::is_alive(pid)) {
                        crate::log_line("osu!updater: the launcher did not produce a running game; see its journal");
                    }
                } else {
                    self.note(
                        tr(
                            self.lang,
                            "Обновление завершено. Запусти выбранный профиль.",
                            "Update finished. Launch the selected profile.",
                        ),
                        false,
                    );
                }
            }
            Ok(None) => {}
            Err(err) => {
                let message = format!("osu!updater: {err:#}");
                crate::log_line(&message);
                self.note(message, true);
            }
        }
    }

    fn install_cert_inner(&self) -> anyhow::Result<()> {
        let domains = hosts::gateway_hosts();
        cert::ensure_leaf(&domains)?;
        // Always (re)install: the CA may have been regenerated while an old
        // certificate with the same name is still present in the store.
        cert::install_ca()?;
        Ok(())
    }

    fn install_cert(&mut self) {
        if self.config.normalize_addresses() {
            self.dirty = true;
        }
        match self.install_cert_inner() {
            Ok(()) => {
                self.ca_ok = cert::ca_installed();
                self.note(
                    tr(self.lang, "сертификат установлен", "certificate installed"),
                    false,
                );
                self.toast(
                    tr(self.lang, "сертификат установлен", "certificate installed"),
                    false,
                );
            }
            Err(err) => {
                self.note(format!("certificate: {err:#}"), true);
                self.toast(format!("certificate: {err:#}"), true);
            }
        }
    }

    fn add_profile(&mut self, local: bool) {
        let base = if local {
            "Local"
        } else {
            tr(self.lang, "Новый профиль", "New profile")
        };
        let mut name = base.to_string();
        let mut n = 2;
        while self
            .config
            .profiles
            .iter()
            .any(|profile| profile.name == name)
        {
            name = format!("{base} {n}");
            n += 1;
        }
        let id = self.config.add_profile(&name, RemoteServer::bancho());
        if local {
            if let Some(profile) = self.config.profile_mut(&id) {
                profile.local = Some(LocalServer {
                    nickname: String::new(),
                    password: None,
                    avatar: None,
                    status_source: None,
                });
            }
        }
        self.update_restart_rx = None;
        self.config.activate_profile(&id);
        self.tab = Tab::Servers;
        self.dirty = true;
        self.note(
            format!(
                "{} «{name}»",
                tr(self.lang, "профиль добавлен:", "profile added:")
            ),
            false,
        );
    }

    fn start_api_check(&mut self) {
        let id = self.config.direct.client_id.clone();
        let secret = self.config.direct.client_secret.clone();
        if id.trim().is_empty() || secret.trim().is_empty() {
            self.api_result = Some(Err(tr(
                self.lang,
                "укажите OAuth Client ID и Secret",
                "set the OAuth Client ID and Secret",
            )
            .to_string()));
            self.api_latency = None;
            return;
        }
        self.api_result = None;
        self.api_latency = None;
        let lang = self.lang;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (result, latency) = match api_check::check(&id, &secret) {
                Ok(report) => (
                    Ok(format!(
                        "{}: {} · {} {}",
                        tr(
                            lang,
                            "OAuth и поиск работают, наборов в ответе",
                            "OAuth and search work, beatmapsets in the response"
                        ),
                        report.beatmapsets,
                        report.elapsed_ms,
                        tr(lang, "мс", "ms")
                    )),
                    Some(report.elapsed_ms),
                ),
                Err(err) => (Err(format!("{err:#}")), None),
            };
            let _ = tx.send((result, latency));
        });
        self.api_rx = Some(rx);
    }

    fn connect(&mut self, launch_game: bool) {
        self.connect_inner(launch_game, true);
    }

    fn connect_inner(&mut self, launch_game: bool, watch_update: bool) {
        if self.config.normalize_addresses() {
            self.dirty = true;
        }
        let Some(profile) = self.config.active().cloned() else {
            self.note(tr(self.lang, "выберите профиль", "select a profile"), true);
            return;
        };
        if !profile.enabled {
            self.note(
                tr(self.lang, "профиль выключен", "the profile is disabled"),
                true,
            );
            return;
        }
        let local_domain = st_core::config::GATEWAY_DOMAIN;
        if profile.local.is_some() && self.local_player_rx.is_some() {
            self.note(
                tr(
                    self.lang,
                    "Подожди сохранения входа.",
                    "Wait for the login to be saved.",
                ),
                false,
            );
            return;
        }
        if profile
            .local
            .as_ref()
            .is_some_and(|local| local.credentials().is_none())
        {
            self.note(
                tr(
                    self.lang,
                    "Создай игрока или сохрани его вход в настройках Local.",
                    "Create a player or save their login in Local settings.",
                ),
                true,
            );
            return;
        }
        if profile.local.is_none() && normalize_server_domain(&profile.server.base_domain).is_none()
        {
            self.note(
                tr(
                    self.lang,
                    "укажите адрес сервера, например ppy.sh",
                    "set a server address, for example ppy.sh",
                ),
                true,
            );
            return;
        }
        let game_dir = self.config.game_dir();
        if launch_game
            && !game_dir
                .as_ref()
                .is_some_and(|dir| dir.join("osu!.exe").is_file())
        {
            self.note(
                tr(
                    self.lang,
                    "Укажи папку с osu!.exe в настройках.",
                    "Set the folder containing osu!.exe in settings.",
                ),
                true,
            );
            return;
        }
        if self
            .gateway
            .as_ref()
            .is_some_and(|gateway| gateway.auto_exit || !launch_game)
        {
            self.note(
                tr(
                    self.lang,
                    "Шлюз уже запущен.",
                    "The gateway is already running.",
                ),
                true,
            );
            return;
        }

        match process::game_or_updater_running() {
            Ok(false) => {}
            Ok(true) => {
                self.note(
                    tr(
                        self.lang,
                        "Закрой osu! и osu!updater перед переключением.",
                        "Close osu! and osu!updater before switching profiles.",
                    ),
                    true,
                );
                return;
            }
            Err(err) => {
                self.note(format!("osu!: {err}"), true);
                return;
            }
        }

        let domains = hosts::gateway_hosts();
        if let Err(err) = cert::ensure_leaf(&domains) {
            self.note(format!("certificate: {err:#}"), true);
            return;
        }
        self.ca_ok = cert::ca_installed();
        if !self.ca_ok {
            if let Err(err) = self.install_cert_inner() {
                self.note(format!("certificate: {err:#}"), true);
                return;
            }
            self.ca_ok = true;
        }

        if launch_game && !hosts::is_applied() {
            self.note(
                tr(
                    self.lang,
                    "Перед запуском osu! примени записи через «Настроить hosts».",
                    "Apply the entries from Configure hosts before launching osu!.",
                ),
                true,
            );
            return;
        }

        if let Some(mut gateway) = self.gateway.take() {
            gateway.stop();
            self.log_rx = None;
        }
        if !launch_game {
            let (gateway, rx) = match gateway::spawn(&self.config, false) {
                Ok(process) => process,
                Err(err) => {
                    self.note(format!("osu-gate: {err:#}"), true);
                    return;
                }
            };
            self.note(
                tr(
                    self.lang,
                    "Шлюз включён вручную.",
                    "Gateway started manually.",
                ),
                false,
            );
            self.gateway = Some(gateway);
            self.log_rx = Some(rx);
            return;
        }
        let Some(game_dir) = game_dir else { return };

        let mut prepared = self.config.clone();
        let backups = paths::game_config_backups_dir();
        let change = match session::prepare(&mut prepared, &game_dir, &profile, &backups) {
            Ok(change) => change,
            Err(err) => {
                self.note(format!("osu!.cfg: {err:#}"), true);
                return;
            }
        };
        let (mut gateway, rx) = match gateway::spawn(&prepared, true) {
            Ok(process) => process,
            Err(err) => {
                self.note(format!("osu-gate: {err:#}"), true);
                return;
            }
        };
        if let Err(err) = prepared.save() {
            gateway.stop();
            self.note(format!("osu!ST: {err:#}"), true);
            return;
        }
        if let Some(change) = &change {
            if change.retained_unmatched_login {
                self.note(
                    tr(self.lang,
                        "Вход со старого адреса сохранён отдельно. Запускаю выбранный профиль.",
                        "Saved the login from the old address separately. Launching the selected profile.",
                    ),
                    false,
                );
            }
            if let Err(err) = change.apply(&backups) {
                gateway.stop();
                prepared.restore_gateway_login_owners(&self.config);
                if let Err(err) = prepared.save() {
                    self.note(format!("osu!ST: {err:#}"), true);
                }
                self.config = prepared;
                self.note(format!("osu!.cfg: {err:#}"), true);
                return;
            }
        }
        let previous_config = std::mem::replace(&mut self.config, prepared);

        let update_log = update_restart::log_timestamp(&game_dir);
        let started_at = std::time::SystemTime::now();
        let game_exe = game_dir.join("osu!.exe");
        update_restart::trace(&format!(
            "launch: gateway PID {}; .require_update={}; help.txt={}",
            gateway.pid,
            game_dir.join(".require_update").is_file(),
            game_dir.join("help.txt").is_file(),
        ));
        let spawned = std::process::Command::new(&game_exe)
            .current_dir(&game_dir)
            .arg("-devserver")
            .arg(local_domain)
            .spawn();
        match spawned {
            Ok(child) => {
                self.game_pid = Some(child.id());
                update_restart::trace(&format!(
                    "game PID {} started for gateway PID {}",
                    child.id(),
                    gateway.pid
                ));
                crate::log_line(&format!("osu! started: PID {}, profile domain {local_domain}, updater watch {watch_update}", child.id()));
                self.update_restart_rx = watch_update.then(|| {
                    update_restart::watch(
                        child,
                        Relaunch {
                            profile_id: profile.id.clone(),
                            game_dir: game_dir.clone(),
                            started_at,
                        },
                        update_log,
                    )
                });
                self.note(
                    format!(
                        "{} (PID {}, -devserver {})",
                        tr(self.lang, "osu! запущена", "osu! launched"),
                        self.game_pid.unwrap_or_default(),
                        local_domain
                    ),
                    false,
                );
                self.gateway = Some(gateway);
                self.log_rx = Some(rx);
            }
            Err(err) => {
                gateway.stop();
                match change.map(session::SessionChange::restore).transpose() {
                    Ok(_) => {
                        self.config.restore_gateway_login_owners(&previous_config);
                        if let Err(error) = self.config.save() {
                            self.note(format!("osu!ST: {error:#}"), true);
                        }
                    }
                    Err(restore) => self.note(format!("osu!.cfg: {restore:#}"), true),
                }
                self.note(
                    format!(
                        "{}: {err}",
                        tr(self.lang, "не удалось запустить osu!", "cannot launch osu!")
                    ),
                    true,
                );
            }
        }
    }

    fn change_hosts(&mut self, apply: bool) {
        let operation = if apply {
            "--apply-hosts"
        } else {
            "--remove-hosts"
        };
        let result = hosts::backup().and_then(|_| st_core::elevate::run_hosts_helper(operation));
        match result {
            Ok(()) => {
                self.hosts_ok = hosts::is_applied();
                self.note(
                    if apply {
                        tr(self.lang, "записи hosts применены", "hosts entries applied")
                    } else {
                        tr(self.lang, "записи hosts удалены", "hosts entries removed")
                    },
                    false,
                );
            }
            Err(error) => self.note(format!("hosts: {error:#}"), true),
        }
    }

    fn create_shortcut(&mut self) {
        match st_core::shell::create_game_shortcut() {
            Ok(()) => self.note(
                tr(
                    self.lang,
                    "Ярлык osu!ST создан на рабочем столе.",
                    "Created the osu!ST desktop shortcut.",
                ),
                false,
            ),
            Err(err) => self.note(format!("{err:#}"), true),
        }
    }

    fn stop_gateway(&mut self) {
        self.update_restart_rx = None;
        if let Some(mut gateway) = self.gateway.take() {
            gateway.stop();
            self.log_rx = None;
            self.note(
                tr(self.lang, "osu-gate остановлен", "osu-gate stopped"),
                false,
            );
            self.toast(
                tr(self.lang, "osu-gate остановлен", "osu-gate stopped"),
                false,
            );
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::new()
            .fill(MANTLE)
            .inner_margin(egui::Margin::symmetric(16, 20));
        egui::Panel::left("sidebar")
            .exact_size(230.0)
            .resizable(false)
            .frame(frame)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(logo) = &self.logo {
                        ui.add(egui::Image::new((logo.id(), egui::vec2(46.0, 46.0))));
                    } else {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(46.0, 46.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 22.0, SURFACE0);
                        ui.painter().circle_stroke(
                            rect.center(),
                            21.0,
                            egui::Stroke::new(2.0, LAVENDER),
                        );
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "osu!",
                            egui::FontId::proportional(15.0),
                            LAVENDER,
                        );
                    }
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("osu!ST")
                                .size(21.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.label(
                            egui::RichText::new(tr(
                                self.lang,
                                "серверы и Direct",
                                "servers and Direct",
                            ))
                            .size(11.5)
                            .color(SUBTEXT0),
                        );
                    });
                });

                ui.add_space(24.0);
                ui.label(
                    egui::RichText::new(tr(self.lang, "УПРАВЛЕНИЕ", "MANAGEMENT"))
                        .size(10.5)
                        .color(SUBTEXT0),
                );
                ui.add_space(6.0);

                self.nav_item(
                    ui,
                    Tab::Servers,
                    NavIcon::Servers,
                    tr(self.lang, "Серверы", "Servers"),
                );
                if self
                    .config
                    .active()
                    .is_some_and(|profile| profile.local.is_some())
                {
                    self.nav_item(ui, Tab::LocalServer, NavIcon::LocalServer, "Local Server");
                }
                self.nav_item(ui, Tab::Supporter, NavIcon::Note, "osu!supporter");
                self.nav_item(
                    ui,
                    Tab::General,
                    NavIcon::Gear,
                    tr(self.lang, "Общие", "General"),
                );

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {}",
                            tr(self.lang, "Версия", "Version"),
                            DISPLAY_VERSION
                        ))
                        .size(11.0)
                        .color(SUBTEXT0),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(profile_count(self.lang, self.config.profiles.len()))
                            .size(11.0)
                            .color(SUBTEXT0),
                    );
                    ui.add_space(10.0);
                });
            });
    }

    fn nav_item(&mut self, ui: &mut egui::Ui, tab: Tab, icon: NavIcon, label: &str) {
        let selected = self.tab == tab;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::click());
        let fill = if selected {
            LAVENDER
        } else if response.hovered() {
            SURFACE1
        } else {
            egui::Color32::TRANSPARENT
        };
        if fill != egui::Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 8.0, fill);
        }
        let fg = if selected { BASE } else { SUBTEXT1 };
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 20.0, rect.center().y),
            egui::vec2(18.0, 18.0),
        );
        match icon {
            NavIcon::Servers => paint_servers(ui, icon_rect, fg),
            NavIcon::LocalServer => paint_local_server(ui, icon_rect, fg),
            NavIcon::Note => paint_note(ui, icon_rect, fg),
            NavIcon::Gear => paint_gear(ui, icon_rect, fg),
        }
        ui.painter().text(
            egui::pos2(rect.left() + 38.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(14.0),
            fg,
        );
        if response.clicked() {
            self.tab = tab;
        }
        ui.add_space(4.0);
    }

    fn central(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::new().fill(BASE).inner_margin(egui::Margin {
            left: 20,
            right: 20,
            top: 10,
            bottom: 22,
        });
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let max_width = ui.available_width().min(860.0);
                    ui.set_max_width(max_width);
                    match self.tab {
                        Tab::Servers => self.ui_servers(ui),
                        Tab::Supporter => self.ui_supporter(ui),
                        Tab::General => self.ui_general(ui),
                        Tab::LocalServer => {
                            if let Some(profile) = self
                                .config
                                .active()
                                .filter(|profile| profile.local.is_some())
                            {
                                self.local_server.show(ui, self.lang, profile);
                            } else {
                                self.tab = Tab::Servers;
                            }
                        }
                    }
                });
        });
    }

    fn ui_servers(&mut self, ui: &mut egui::Ui) {
        struct ProfileDrag(String);

        let lang = self.lang;
        page_header(
            ui,
            tr(lang, "Серверы", "Servers"),
            tr(
                lang,
                "Выбери профиль и запускай osu! с отдельным сохранённым входом",
                "Pick a profile and launch osu! with a separate saved login",
            ),
        );

        self.proxy_status_card(ui);
        ui.add_space(16.0);

        let index = self.selected_index();
        let mut profile = index.map(|index| self.config.profiles[index].clone());

        let mut changed = false;
        let mut select = None;
        let mut reorder = None;
        let mut add = false;
        let mut add_local = false;
        let mut delete = false;

        card(ui, |ui| {
            let selected_name = profile
                .as_ref()
                .map(|profile| profile.name.clone())
                .unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(tr(lang, "Профиль сервера", "Server profile")).size(14.0),
                );
                let picker = egui::ComboBox::from_id_salt("profile_picker")
                    .selected_text(selected_name)
                    .width(250.0)
                    .show_ui(ui, |ui| {
                        let pointer = ui.input(|input| input.pointer.interact_pos());
                        for (row, other) in self.config.profiles.iter().enumerate() {
                            let is_selected =
                                self.config.active_profile.as_deref() == Some(other.id.as_str());
                            let response = ui
                                .push_id(&other.id, |ui| {
                                    ui.add(
                                        egui::Button::selectable(
                                            is_selected,
                                            other.name.as_str(),
                                        )
                                        .min_size(egui::vec2(
                                            ui.available_width(),
                                            ui.spacing().interact_size.y,
                                        ))
                                        .sense(egui::Sense::click_and_drag()),
                                    )
                                })
                                .inner;
                            if response.drag_started() {
                                response.dnd_set_drag_payload(ProfileDrag(other.id.clone()));
                            }
                            if response.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                            }
                            if response.clicked() {
                                select = Some(other.id.clone());
                            }
                            if let Some(from) = response.dnd_hover_payload::<ProfileDrag>() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                                let Some(source) = self.config.profiles.iter().position(|profile| profile.id == from.0) else {
                                    continue;
                                };
                                let after =
                                    pointer.is_some_and(|pos| pos.y >= response.rect.center().y);
                                let insertion = row + usize::from(after);
                                let to = insertion - usize::from(source < insertion);
                                if to == source {
                                    continue;
                                }
                                let y = if after {
                                    response.rect.bottom()
                                } else {
                                    response.rect.top()
                                };
                                ui.painter().hline(
                                    response.rect.x_range(),
                                    y,
                                    egui::Stroke::new(2.0, LAVENDER),
                                );
                                if let Some(from) = response.dnd_release_payload::<ProfileDrag>() {
                                    reorder = Some((from.0.clone(), other.id.clone(), after));
                                }
                            }
                        }
                    });
                let (add_button, local_clicked) = add_profile_buttons(
                    ui,
                    tr(lang, "+ Добавить", "+ Add"),
                    picker.response.rect.height(),
                    &mut self.local_add_menu_open,
                );
                add = add_button.clicked();
                add_local = local_clicked;
                if ui.button(tr(lang, "Удалить", "Delete")).clicked() {
                    delete = true;
                }
            });

            ui.add_space(9.0);
            ui.separator();
            ui.add_space(9.0);

            let Some(profile) = profile.as_mut() else {
                ui.label(
                    egui::RichText::new(tr(
                        lang,
                        "Выберите профиль или добавьте новый.",
                        "Select a profile or add a new one.",
                    ))
                    .color(SUBTEXT0),
                );
                return;
            };

            egui::Grid::new("profile_main")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    form_label(ui, tr(lang, "Название", "Name"));
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut profile.name).desired_width(300.0))
                        .changed();
                    ui.end_row();

                    if let Some(local) = profile.local.as_mut() {
                        form_label(ui, tr(lang, "Аватар", "Avatar"));
                        ui.horizontal(|ui| {
                            if ui.button(tr(lang, "Выбрать файл", "Choose file")).clicked()
                            {
                                if let Some(path) = rfd::FileDialog::new()
                                    .add_filter("PNG / JPEG", &["png", "jpg", "jpeg"])
                                    .pick_file()
                                {
                                    local.avatar = Some(path.to_string_lossy().into_owned());
                                    changed = true;
                                }
                            }
                            if let Some(path) = &local.avatar {
                                ui.label(
                                    std::path::Path::new(path)
                                        .file_name()
                                        .and_then(|name| name.to_str())
                                        .unwrap_or(path),
                                );
                                if ui.button(tr(lang, "Убрать", "Clear")).clicked() {
                                    local.avatar = None;
                                    changed = true;
                                }
                            }
                        });
                        ui.end_row();

                        form_label(ui, tr(lang, "Статус карт", "Map status"));
                        let default = tr(lang, "Все карты Ranked", "All maps Ranked");
                        let current = match local.status_source.as_deref() {
                            Some(id) => self
                                .config
                                .profile(id)
                                .map(|source| source.name.as_str())
                                .unwrap_or(tr(lang, "Профиль удалён", "Profile removed")),
                            None => default,
                        };
                        egui::ComboBox::from_id_salt("local_status_source")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                changed |= ui
                                    .selectable_value(&mut local.status_source, None, default)
                                    .changed();
                                for source in
                                    self.config.profiles.iter().filter(|p| p.local.is_none())
                                {
                                    let supported = source.server.supports_map_status();
                                    ui.add_enabled_ui(supported, |ui| {
                                        changed |= ui
                                            .selectable_value(
                                                &mut local.status_source,
                                                Some(source.id.clone()),
                                                &source.name,
                                            )
                                            .changed();
                                    })
                                    .response
                                    .on_disabled_hover_text(tr(
                                        lang,
                                        "API статусов пока не поддерживается",
                                        "No supported status API",
                                    ));
                                }
                            });
                        ui.end_row();
                        return;
                    }

                    form_label(ui, tr(lang, "Адрес сервера", "Server address"));
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut profile.server.base_domain)
                            .hint_text("ppy.sh")
                            .desired_width(300.0),
                    );
                    changed |= response.changed();
                    if response.lost_focus() {
                        if let Some(domain) = normalize_server_domain(&profile.server.base_domain) {
                            if domain != profile.server.base_domain {
                                profile.server.base_domain = domain;
                                profile.server.sync_identity();
                                changed = true;
                            }
                        }
                    }
                    ui.end_row();
                });

            if profile.local.is_some() {
                if profile
                    .local
                    .as_ref()
                    .and_then(|local| local.status_source.as_deref())
                    .and_then(|id| self.config.profile(id))
                    .is_some_and(|source| source.server.is_bancho())
                {
                    ui.small(tr(
                        lang,
                        "Для статусов Bancho нужны OAuth-данные в разделе osu!supporter.",
                        "Bancho status lookups need the OAuth credentials in osu!supporter.",
                    ));
                }
                return;
            }

            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Можно вставить полный адрес https://, путь и лишний префикс osu. будут убраны автоматически.",
                    "You can paste a full https:// address; the path and a redundant osu. prefix are removed automatically.",
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
            match normalize_server_domain(&profile.server.base_domain) {
                Some(domain) => {
                    ui.label(
                        egui::RichText::new(format!("c.{domain} · osu.{domain} · a.{domain}"))
                            .size(11.0)
                            .color(SUBTEXT0),
                    );
                }
                None => {
                    ui.colored_label(
                        RED,
                        tr(
                            lang,
                            "укажите домен сервера, например ppy.sh",
                            "enter a server domain, for example ppy.sh",
                        ),
                    );
                }
            }

            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Вход сохраняется отдельно для каждого профиля.",
                    "Each profile has a separate saved login.",
                ))
                .size(11.0)
                .color(SUBTEXT0),
            );

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Локальный вид профиля",
                    "Local profile appearance",
                ))
                .size(16.0)
                .strong(),
            );
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Изменения появятся при следующем запуске osu! через osu!ST.",
                    "Changes appear the next time you launch osu! through osu!ST.",
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
            ui.add_space(10.0);
            ui.strong(tr(lang, "Ник и аватар", "Nickname and avatar"));
            ui.add_space(4.0);

            egui::Grid::new("profile_display_main")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    form_label(ui, tr(lang, "Никнейм", "Nickname"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut profile.display.nickname)
                                .desired_width(300.0),
                        )
                        .changed();
                    ui.end_row();

                    form_label(ui, tr(lang, "Аватар", "Avatar"));
                    ui.horizontal(|ui| {
                        let mut path = profile.display.avatar.clone().unwrap_or_default();
                        if ui
                            .add(egui::TextEdit::singleline(&mut path).desired_width(260.0))
                            .changed()
                        {
                            profile.display.avatar = if path.trim().is_empty() {
                                None
                            } else {
                                Some(path)
                            };
                            changed = true;
                        }
                        if ui
                            .button(tr(lang, "Выбрать файл…", "Choose file…"))
                            .clicked()
                        {
                            if let Some(file) = rfd::FileDialog::new()
                                .add_filter("image", &["png", "jpg", "jpeg", "gif", "webp"])
                                .pick_file()
                            {
                                profile.display.avatar = Some(file.display().to_string());
                                changed = true;
                            }
                        }
                        if profile.display.avatar.is_some()
                            && ui.button(tr(lang, "Очистить", "Clear")).clicked()
                        {
                            profile.display.avatar = None;
                            changed = true;
                        }
                    });
                    ui.end_row();
                });

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(7.0);
            ui.strong(tr(lang, "Статистика", "Statistics"));
            ui.add_space(4.0);
            ui.columns(3, |cols| {
                changed |= stat_u32(
                    &mut cols[0],
                    &mut self.display_text,
                    &profile.id,
                    "pp",
                    "PP",
                    &mut profile.display.pp,
                );
                changed |= stat_f32(
                    &mut cols[1],
                    &mut self.display_text,
                    &profile.id,
                    "accuracy",
                    tr(lang, "Точность", "Accuracy"),
                    &mut profile.display.accuracy,
                    0.0..=100.0,
                );
                changed |= stat_u32(
                    &mut cols[2],
                    &mut self.display_text,
                    &profile.id,
                    "rank",
                    tr(lang, "Ранг", "Rank"),
                    &mut profile.display.rank,
                );
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Пустые поля используют значения сервера. Точность указывается в процентах.",
                    "Empty fields use server values. Enter accuracy as a percentage.",
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
        });

        if let (Some(index), Some(profile)) = (index, profile) {
            if changed {
                self.config.profiles[index] = profile;
                self.dirty = true;
            }
        }

        if let Some((from, to, after)) = reorder {
            self.dirty |= self.config.move_profile(&from, &to, after);
        }
        if let Some(id) = select {
            if self.config.active_profile.as_deref() != Some(id.as_str()) {
                self.update_restart_rx = None;
            }
            self.config.activate_profile(&id);
            self.dirty = true;
        }
        if add || add_local {
            self.add_profile(add_local);
        }
        if delete {
            if let Some(id) = self.config.active_profile.clone() {
                self.pending_delete = Some(id);
            }
        }
        let local_id = self
            .config
            .active()
            .filter(|profile| profile.local.is_some())
            .map(|profile| profile.id.clone());
        if let Some(id) = &local_id {
            if self.local_form_profile != *id {
                self.local_form_profile.clone_from(id);
                self.local_registration = Default::default();
                self.local_login = Default::default();
            }
            ui.add_space(12.0);
            self.local_registration_card(ui, id);
        }
        ui.add_space(12.0);
        self.launch_card(ui);
        ui.add_space(12.0);
        if let Some(id) = &local_id {
            self.local_login_card(ui, id);
        } else {
            self.login_card(ui);
        }
    }

    fn local_registration_card(&mut self, ui: &mut egui::Ui, id: &str) {
        let lang = self.lang;
        let mut register = false;
        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Регистрация игрока", "Player registration"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(8.0);
            self.local_registration
                .fields(ui, lang, "local_registration");
            ui.add_space(8.0);
            register = ui
                .add_enabled(
                    self.local_player_rx.is_none()
                        && self.gateway.is_none()
                        && self.local_registration.is_complete(),
                    egui::Button::new(tr(lang, "Создать", "Create")),
                )
                .clicked();
        });
        if register {
            let form = std::mem::take(&mut self.local_registration);
            self.save_local_player(id, form, true);
        }
    }

    fn local_login_card(&mut self, ui: &mut egui::Ui, id: &str) {
        let lang = self.lang;
        let saved_name = self
            .config
            .profile(id)
            .and_then(|profile| profile.local.as_ref())
            .and_then(|local| local.credentials())
            .map(|(name, _)| name.to_owned());
        let enabled = self.local_player_rx.is_none() && self.gateway.is_none();
        let mut save = false;
        let mut forget = false;
        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Вход osu!", "osu! login"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(6.0);
            if let Some(name) = &saved_name {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{} · {name}",
                        tr(lang, "Сохранён вход", "Saved login")
                    ));
                    forget = ui
                        .add_enabled(
                            enabled,
                            egui::Button::new(tr(lang, "Забыть вход", "Forget login")),
                        )
                        .clicked();
                });
            } else {
                ui.label(tr(lang, "Вход ещё не сохранён.", "No saved login yet."));
            }
            egui::CollapsingHeader::new(tr(lang, "Сохранить вход игрока", "Save player login"))
                .id_salt(id)
                .default_open(saved_name.is_none())
                .show(ui, |ui| {
                    self.local_login.fields(ui, lang, "local_saved_login");
                    ui.add_space(8.0);
                    save = ui
                        .add_enabled(
                            enabled && self.local_login.is_complete(),
                            egui::Button::new(tr(lang, "Сохранить вход", "Save login")),
                        )
                        .clicked();
                });
        });
        if forget {
            if let Some(local) = self
                .config
                .profile_mut(id)
                .and_then(|profile| profile.local.as_mut())
            {
                local.nickname.clear();
                local.password = None;
                self.dirty = true;
            }
        }
        if save {
            let form = std::mem::take(&mut self.local_login);
            self.save_local_player(id, form, false);
        }
    }

    fn save_local_player(
        &mut self,
        id: &str,
        mut form: crate::local_server::PlayerForm,
        register: bool,
    ) {
        form.name = form.name.trim().to_owned();
        let profile_id = id.to_owned();
        let (tx, rx) = mpsc::channel();
        self.local_player_rx = Some(rx);
        std::thread::spawn(move || {
            let outcome =
                crate::local_server::save_player(&profile_id, &form.name, &form.password, register)
                    .map_err(|error| error.to_string());
            let _ = tx.send(LocalPlayerResult {
                profile_id,
                form,
                register,
                outcome,
            });
        });
    }

    fn poll_local_player(&mut self) {
        let Some(rx) = &self.local_player_rx else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.local_player_rx = None;
                return;
            }
        };
        self.local_player_rx = None;
        match result.outcome {
            Ok(()) => {
                if let Some(local) = self
                    .config
                    .profile_mut(&result.profile_id)
                    .and_then(|profile| profile.local.as_mut())
                {
                    local.nickname = result.form.name;
                    local.password = Some(result.form.password);
                    self.dirty = true;
                }
                self.note(
                    if result.register {
                        tr(
                            self.lang,
                            "Игрок создан, вход сохранён.",
                            "Player created and login saved.",
                        )
                    } else {
                        tr(self.lang, "Вход сохранён.", "Login saved.")
                    },
                    false,
                );
            }
            Err(error) => {
                if self.local_form_profile == result.profile_id {
                    if result.register {
                        self.local_registration = result.form;
                    } else {
                        self.local_login = result.form;
                    }
                }
                self.note(error, true);
            }
        }
    }

    fn proxy_status_card(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let running = self.gateway.is_some();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                let color = if running { GREEN } else { RED };
                ui.painter()
                    .circle_filled(rect.center(), 7.5, color.gamma_multiply(0.22));
                ui.painter().circle_filled(rect.center(), 4.5, color);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(if running {
                            tr(lang, "Сервер-прослойка работает", "Server proxy is running")
                        } else {
                            tr(
                                lang,
                                "Сервер-прослойка не отвечает",
                                "Server proxy is not responding",
                            )
                        })
                        .size(15.0)
                        .strong()
                        .color(if running { GREEN } else { RED }),
                    );
                    let detail = if let Some(gateway) = &self.gateway {
                        format!(
                            "https://127.0.0.1:{} · {} «{}»",
                            gateway.port,
                            tr(lang, "профиль запуска", "launch profile"),
                            gateway.profile_name
                        )
                    } else {
                        format!(
                            "hosts: {} · {}: {} · {}",
                            yes_no(lang, self.hosts_ok),
                            tr(lang, "сертификат", "certificate"),
                            yes_no(lang, self.ca_ok),
                            tr(
                                lang,
                                "нажмите «Подключить и запустить»",
                                "press “Connect and launch”",
                            ),
                        )
                    };
                    ui.label(egui::RichText::new(detail).size(12.0).color(SUBTEXT0));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    let right = match (self.api_latency, &self.gateway) {
                        (Some(ms), _) => {
                            format!("API: {ms} {}", tr(lang, "мс", "ms"))
                        }
                        (None, Some(gateway)) => format!("PID {}", gateway.pid),
                        (None, None) => {
                            format!(
                                "{} {}",
                                tr(lang, "порт", "port"),
                                st_core::config::DEFAULT_PORT
                            )
                        }
                    };
                    ui.label(egui::RichText::new(right).size(11.0).color(SUBTEXT0));
                });
            });
        });
    }

    fn launch_card(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let mut action = None;
        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Запуск", "Launch"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(8.0);
            status_row(
                ui,
                self.ca_ok,
                tr(lang, "Сертификат", "Certificate"),
                tr(
                    lang,
                    "корневой CA в хранилище Windows",
                    "root CA is in the Windows store",
                ),
            );
            status_row(
                ui,
                self.hosts_ok,
                tr(lang, "hosts", "hosts"),
                if self.hosts_ok {
                    tr(lang, "записи шлюза активны", "gateway entries are active")
                } else {
                    tr(
                        lang,
                        "записи шлюза не настроены",
                        "gateway entries are not configured",
                    )
                },
            );
            status_row(
                ui,
                self.gateway.is_some(),
                tr(lang, "Шлюз", "Gateway"),
                match &self.gateway {
                    Some(gateway) => {
                        format!("PID {} · https://127.0.0.1:{}", gateway.pid, gateway.port)
                    }
                    None => tr(lang, "не запущен", "not running").to_string(),
                }
                .as_str(),
            );
            status_row(
                ui,
                self.game_pid.is_some(),
                tr(lang, "osu!stable", "osu!stable"),
                match self.game_pid {
                    Some(pid) => format!("PID {pid}"),
                    None => tr(lang, "не запущена", "not running").to_string(),
                }
                .as_str(),
            );

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.menu_button(
                    tr(lang, "Настроить hosts", "Configure hosts"),
                    |ui| {
                        if ui
                            .button(tr(lang, "Применить записи", "Apply entries"))
                            .clicked()
                        {
                            action = Some(ConnectAction::ApplyHosts);
                            ui.close();
                        }
                        if ui
                            .button(tr(lang, "Удалить записи", "Remove entries"))
                            .clicked()
                        {
                            action = Some(ConnectAction::RemoveHosts);
                            ui.close();
                        }
                    },
                );
                if ui
                    .button(tr(lang, "Установить сертификат", "Install certificate"))
                    .clicked()
                {
                    action = Some(ConnectAction::Cert);
                }
                if ui.button(tr(lang, "Журнал", "Journal")).clicked() {
                    action = Some(ConnectAction::Logs);
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let can_launch = !self
                    .gateway
                    .as_ref()
                    .is_some_and(|gateway| gateway.auto_exit);
                if ui
                    .add_enabled(
                        can_launch,
                        egui::Button::new(
                            egui::RichText::new(tr(
                                lang,
                                "Подключить и запустить",
                                "Connect and launch",
                            ))
                            .color(BASE)
                            .strong(),
                        )
                        .fill(LAVENDER)
                        .corner_radius(8),
                    )
                    .clicked()
                {
                    action = Some(ConnectAction::Connect);
                }
                if self.gateway.is_some() {
                    if ui
                        .button(tr(lang, "Остановить шлюз", "Stop gateway"))
                        .clicked()
                    {
                        action = Some(ConnectAction::Stop);
                    }
                } else if ui
                    .button(tr(lang, "Включить шлюз", "Start gateway"))
                    .clicked()
                {
                    action = Some(ConnectAction::Start);
                }
                if ui
                    .button(tr(lang, "Создать ярлык", "Create shortcut"))
                    .clicked()
                {
                    action = Some(ConnectAction::Shortcut);
                }
            });

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Шлюз osu-direct-gateway запускается до игры и завершает работу после её закрытия.",
                    "osu-direct-gateway starts before the game and exits after the game closes.",
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
        });

        match action {
            Some(ConnectAction::ApplyHosts) => self.change_hosts(true),
            Some(ConnectAction::RemoveHosts) => self.change_hosts(false),
            Some(ConnectAction::Cert) => self.install_cert(),
            Some(ConnectAction::Connect) => self.connect(true),
            Some(ConnectAction::Start) => self.connect(false),
            Some(ConnectAction::Shortcut) => self.create_shortcut(),
            Some(ConnectAction::Stop) => self.stop_gateway(),
            Some(ConnectAction::Logs) => self.tab = Tab::General,
            None => {}
        }
    }

    fn login_card(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let Some(index) = self.selected_index() else {
            return;
        };
        let mut forget = false;
        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Вход osu!", "osu! login"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(6.0);
            if let Some(saved) = &self.config.profiles[index].session {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{}: {}",
                        tr(lang, "Сохранён вход", "Saved login"),
                        saved.username.clone().unwrap_or_default()
                    ));
                    ui.add_space(6.0);
                    if ui.button(tr(lang, "Забыть вход", "Forget login")).clicked() {
                        forget = true;
                    }
                });
                if let Some(at) = &saved.saved_at {
                    ui.label(egui::RichText::new(at).size(11.0).color(SUBTEXT0));
                }
            } else {
                ui.label(
                    egui::RichText::new(tr(
                        lang,
                        "Вход ещё не сохранён. Войди в osu! для этого профиля.",
                        "No saved login yet. Sign in to osu! for this profile.",
                    ))
                    .size(12.0)
                    .color(SUBTEXT0),
                );
            }
        });
        if forget {
            self.config.profiles[index].session = None;
            self.dirty = true;
        }
    }

    fn ui_supporter(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        page_header(
            ui,
            "osu!supporter",
            tr(
                lang,
                "osu!direct и дополнительные таблицы рекордов по профилям",
                "osu!direct and extra leaderboard views by profile",
            ),
        );

        let mut changed = false;
        let mut check = false;
        let mut open_oauth = false;

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Профили", "Profiles"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(6.0);
            let selected_names = self
                .config
                .profiles
                .iter()
                .filter(|profile| profile.osu_supporter)
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let selected_text = if selected_names.is_empty() {
                tr(lang, "Выбрать профили", "Select profiles")
            } else {
                &selected_names
            };
            let combo = egui::ComboBox::from_id_salt("supporter_profiles")
                .selected_text(selected_text)
                .width(320.0)
                .truncate()
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    for profile in &mut self.config.profiles {
                        ui.push_id(&profile.id, |ui| {
                            let row = egui::Button::selectable(
                                profile.osu_supporter,
                                profile.name.as_str(),
                            )
                            .min_size(egui::vec2(ui.available_width(), ui.spacing().interact_size.y))
                            .truncate();
                            if ui.add(row).clicked() {
                                profile.osu_supporter = !profile.osu_supporter;
                                changed = true;
                            }
                        });
                    }
                });
            if !selected_names.is_empty() {
                combo.response.on_hover_text(selected_names);
            }
            ui.add_space(6.0);
            ui.small(tr(
                lang,
                "Настройки применятся при следующем запуске шлюза.",
                "Settings take effect the next time the gateway starts.",
            ));
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Доступ к API", "API access"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Нужны OAuth Client ID и Secret приложения — это не пароль от аккаунта.",
                    "An application OAuth Client ID and Secret are required — this is not your account password.",
                ))
                .size(12.0)
                .color(SUBTEXT0),
            );
            ui.add_space(10.0);

            egui::Grid::new("direct_grid")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    form_label(ui, "Client ID");
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.config.direct.client_id)
                                .desired_width(320.0),
                        )
                        .changed();
                    ui.end_row();

                    form_label(ui, "Client Secret");
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.config.direct.client_secret)
                                .password(true)
                                .desired_width(320.0),
                        )
                        .changed();
                    ui.end_row();
                });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .button(tr(lang, "Проверить доступ", "Check access"))
                    .clicked()
                {
                    check = true;
                }
                if ui
                    .button(tr(lang, "Открыть настройки OAuth", "Open OAuth settings"))
                    .clicked()
                {
                    open_oauth = true;
                }
                if self.api_rx.is_some() {
                    ui.spinner();
                    ui.label(tr(lang, "Проверка...", "Checking..."));
                }
            });
            if let Some(result) = &self.api_result {
                ui.add_space(4.0);
                match result {
                    Ok(text) => {
                        ui.colored_label(GREEN, text);
                    }
                    Err(text) => {
                        ui.colored_label(RED, text);
                    }
                }
            }
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Зеркало загрузок", "Download mirror"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(10.0);

            egui::Grid::new("mirror_grid")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    form_label(ui, tr(lang, "Зеркало", "Mirror"));
                    let label = |mirror: MirrorId| match mirror {
                        MirrorId::Auto => tr(lang, "Авто", "Auto"),
                        _ => mirror.label(),
                    };
                    egui::ComboBox::from_id_salt("mirror")
                        .selected_text(label(self.config.mirror.selected))
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            for mirror in MirrorId::ALL {
                                if ui
                                    .selectable_value(
                                        &mut self.config.mirror.selected,
                                        mirror,
                                        label(mirror),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                            }
                        });
                    ui.end_row();
                });

            if self.config.mirror.selected == MirrorId::Custom {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "Шаблон", "Template"));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.config.mirror.custom_template)
                                .hint_text("https://example.test/d/{id}")
                                .desired_width(420.0),
                        )
                        .changed();
                });
                ui.label(
                    egui::RichText::new(tr(
                        lang,
                        "Обязателен {id}; также поддерживаются {variant} и {novideo}.",
                        "{id} is required; {variant} and {novideo} are also supported.",
                    ))
                    .size(11.5)
                    .color(SUBTEXT0),
                );
                if !self.config.mirror.custom_is_valid() {
                    ui.colored_label(
                        RED,
                        tr(
                            lang,
                            "Шаблон должен начинаться с http и содержать {id}.",
                            "The template must start with http and contain {id}.",
                        ),
                    );
                }
            }

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(tr(
                    lang,
                    "Выбранное зеркало пробуется первым, затем остальные. Скачивание .osz выполняется через /d/{id} на локальном домене.",
                    "The selected mirror is tried first, then the others. .osz downloads go through /d/{id} on the local domain.",
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
        });

        if changed {
            self.dirty = true;
        }
        if check {
            self.start_api_check();
        }
        if open_oauth {
            if let Err(err) = st_core::shell::open_url(OAUTH_APP_URL) {
                self.toast(
                    format!(
                        "{}: {err:#}",
                        tr(
                            lang,
                            "не удалось открыть браузер",
                            "cannot open the browser"
                        )
                    ),
                    true,
                );
            }
        }
    }

    fn ui_general(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        page_header(
            ui,
            tr(lang, "Общие", "General"),
            tr(
                lang,
                "Язык, пути, шлюз и журнал приложения",
                "Language, paths, gateway and application journal",
            ),
        );

        let mut changed = false;
        let mut detect = false;
        let mut open_data = false;
        let mut remove_cert = false;

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Интерфейс", "Interface"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(8.0);
            egui::Grid::new("settings_interface")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    form_label(ui, tr(lang, "Язык", "Language"));
                    egui::ComboBox::from_id_salt("language")
                        .selected_text(self.lang.label())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for language in Lang::ALL {
                                if ui
                                    .selectable_value(&mut self.lang, language, language.label())
                                    .changed()
                                {
                                    self.config.language = language;
                                    changed = true;
                                }
                            }
                        });
                    ui.end_row();
                });
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "osu! и пути", "osu! and paths"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(8.0);
            egui::Grid::new("settings_paths")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    form_label(ui, tr(lang, "Папка osu!", "osu! folder"));
                    ui.horizontal(|ui| {
                        let mut path = self.config.game_path.clone().unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut path)
                                    .hint_text("C:\\osu!")
                                    .desired_width(340.0),
                            )
                            .changed()
                        {
                            self.config.game_path = if path.trim().is_empty() {
                                None
                            } else {
                                Some(path)
                            };
                            changed = true;
                        }
                        if ui.button("...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.config.game_path = Some(dir.display().to_string());
                                changed = true;
                            }
                        }
                        if ui.button(tr(lang, "Найти", "Detect")).clicked() {
                            detect = true;
                        }
                    });
                    ui.end_row();

                    form_label(ui, tr(lang, "Папка Songs", "Songs folder"));
                    ui.horizontal(|ui| {
                        let mut path = self.config.songs_path.clone().unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut path)
                                    .hint_text("C:\\osu!\\Songs")
                                    .desired_width(340.0),
                            )
                            .changed()
                        {
                            self.config.songs_path = if path.trim().is_empty() {
                                None
                            } else {
                                Some(path)
                            };
                            changed = true;
                        }
                        if ui.button("...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.config.songs_path = Some(dir.display().to_string());
                                changed = true;
                            }
                        }
                    });
                    ui.end_row();
                });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(tr(lang, "Лидерборды карт Local", "Local map leaderboards"))
                    .on_hover_text(tr(
                        lang,
                        "Для Vanilla, Relax и Autopilot. Изменение вступит в силу при следующем запуске шлюза.",
                        "Applies to Vanilla, Relax, and Autopilot the next time the gateway starts.",
                    ));
                changed |= ui
                    .selectable_value(
                        &mut self.config.local_leaderboard_by_pp,
                        false,
                        tr(lang, "По очкам", "By score"),
                    )
                    .changed();
                changed |= ui
                    .selectable_value(
                        &mut self.config.local_leaderboard_by_pp,
                        true,
                        tr(lang, "По PP за скор", "By PP per score"),
                    )
                    .changed();
            });
            ui.add_space(6.0);
            changed |= ui.checkbox(
                &mut self.config.fc_leaderboard,
                tr(lang, "Показывать FC в топе по выбранным модам", "Show FC in the selected-mods leaderboard"),
            ).on_hover_text(tr(
                lang,
                "Строка #0 с PP за 100% FC в топе по выбранным модам. Для Vanilla, Relax и Autopilot в любом профиле. Применяется при следующем запуске шлюза.",
                "Adds a #0 row with PP for a 100% FC in the selected-mods leaderboard. Applies to Vanilla, Relax, and Autopilot on any profile the next time the gateway starts.",
            )).changed();
            changed |= ui.checkbox(
                &mut self.config.import_local_replays,
                tr(lang, "Сохранять Relax и Autopilot в локальные рекорды osu!", "Save Relax and Autopilot to local osu! scores"),
            ).on_hover_text(tr(
                lang,
                "Для профиля Local. После выхода из игры шлюз добавляет завершённые прохождения с реплеем в локальные рекорды. Они появятся при следующем запуске.",
                "For Local profiles. Completed plays with a replay are added after the game closes and appear the next time it starts.",
            )).changed();
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Шлюз", "Gateway"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(8.0);
            status_row(
                ui,
                self.hosts_ok,
                tr(lang, "hosts", "hosts"),
                tr(
                    lang,
                    "локальные домены указывают на 127.0.0.1",
                    "local domains point to 127.0.0.1",
                ),
            );
            status_row(
                ui,
                self.ca_ok,
                tr(lang, "Сертификат", "Certificate"),
                tr(
                    lang,
                    "корневой CA в хранилище Windows",
                    "root CA is in the Windows store",
                ),
            );

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button(tr(lang, "Папка данных", "Data folder")).clicked() {
                    open_data = true;
                }
                if ui
                    .button(tr(lang, "Удалить сертификат", "Remove certificate"))
                    .clicked()
                {
                    remove_cert = true;
                }
            });
        });

        ui.add_space(12.0);

        card(ui, |ui| {
            ui.label(
                egui::RichText::new(tr(lang, "Данные", "Data"))
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!(
                    "{}: {}",
                    tr(lang, "Приложение", "Application"),
                    paths::app_dir().display()
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
            ui.label(
                egui::RichText::new(format!(
                    "{}: {}",
                    tr(lang, "Сертификаты", "Certificates"),
                    cert::paths().leaf_cert.display()
                ))
                .size(11.5)
                .color(SUBTEXT0),
            );
        });

        ui.add_space(12.0);
        self.journal_card(ui);

        if detect {
            if let Some(dir) = paths::detect_game_dir() {
                self.config.game_path = Some(dir.display().to_string());
                let songs = dir.join("Songs");
                if songs.is_dir() {
                    self.config.songs_path = Some(songs.display().to_string());
                }
                self.note(
                    format!(
                        "{}: {}",
                        tr(lang, "osu! найдена", "osu! found"),
                        dir.display()
                    ),
                    false,
                );
                changed = true;
            } else {
                self.note(tr(lang, "osu! не найдена", "osu! was not found"), true);
            }
        }
        if open_data {
            paths::open_in_explorer(&paths::app_dir());
        }
        if remove_cert {
            match cert::uninstall_ca() {
                Ok(()) => {
                    self.ca_ok = cert::ca_installed();
                    self.note(tr(lang, "сертификат удалён", "certificate removed"), false);
                }
                Err(err) => self.note(format!("certificate: {err:#}"), true),
            }
        }
        if changed {
            self.dirty = true;
        }
    }

    fn journal_card(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let mut clear = false;
        let mut open = false;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(tr(lang, "Журнал", "Journal"))
                        .size(16.0)
                        .strong(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(tr(lang, "Открыть папку", "Open folder"))
                        .clicked()
                    {
                        open = true;
                    }
                    if ui.button(tr(lang, "Очистить", "Clear")).clicked() {
                        clear = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{}: {}",
                            tr(lang, "строк", "lines"),
                            self.log.len()
                        ))
                        .size(11.0)
                        .color(SUBTEXT0),
                    );
                });
            });
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(CRUST)
                .corner_radius(8)
                .inner_margin(10.0)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if self.log.is_empty() {
                                ui.label(
                                    egui::RichText::new(tr(
                                        lang,
                                        "Пока пусто.",
                                        "Nothing here yet.",
                                    ))
                                    .size(11.5)
                                    .color(SUBTEXT0),
                                );
                            }
                            for entry in &self.log {
                                ui.horizontal_wrapped(|ui| {
                                    ui.monospace(egui::RichText::new(&entry.time).color(SUBTEXT0));
                                    let color = if entry.error {
                                        RED
                                    } else {
                                        ui.visuals().text_color()
                                    };
                                    ui.colored_label(color, &entry.text);
                                });
                            }
                        });
                });
        });
        if clear {
            self.log.clear();
        }
        if open {
            paths::open_in_explorer(&paths::app_dir());
        }
    }

    fn delete_window(&mut self, ctx: &egui::Context) {
        let Some(id) = self.pending_delete.clone() else {
            return;
        };
        let lang = self.lang;
        let name = self
            .config
            .profile(&id)
            .map(|profile| profile.name.clone())
            .unwrap_or_default();

        egui::Window::new(tr(lang, "Удаление профиля", "Delete profile"))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} «{name}»?",
                    tr(lang, "Удалить профиль", "Delete profile")
                ));
                ui.horizontal(|ui| {
                    if ui.button(tr(lang, "Удалить", "Delete")).clicked() {
                        if self.config.active_profile.as_deref() == Some(id.as_str()) {
                            self.update_restart_rx = None;
                        }
                        self.config.remove_profile(&id);
                        self.pending_delete = None;
                        self.dirty = true;
                        self.note(tr(lang, "профиль удалён", "profile deleted"), false);
                    }
                    if ui.button(tr(lang, "Отмена", "Cancel")).clicked() {
                        self.pending_delete = None;
                    }
                });
            });
    }

    fn toast_panel(&mut self, ui: &mut egui::Ui) {
        let Some((text, at, error)) = self.toast.clone() else {
            return;
        };
        if at.elapsed() > Duration::from_secs(6) {
            self.toast = None;
            return;
        }
        egui::Panel::bottom("toast").show(ui, |ui| {
            ui.colored_label(if error { RED } else { GREEN }, text);
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if std::mem::take(&mut self.launch_on_start) {
            self.connect(true);
        }
        self.poll_logs();
        self.poll_local_player();
        self.poll_api();
        self.check_gateway();
        self.poll_update_restart();
        self.refresh();

        let ctx = ui.ctx().clone();
        #[cfg(windows)]
        crate::window_chrome::title_bar(ui, self.logo.as_ref(), self.lang);
        self.sidebar(ui);
        self.toast_panel(ui);
        self.central(ui);
        self.delete_window(&ctx);
        #[cfg(windows)]
        crate::window_chrome::resize_edges(ui);

        if self.dirty && self.save_retry_at.is_none_or(|retry| Instant::now() >= retry) {
            self.save();
        }
        ctx.request_repaint_after(Duration::from_millis(300));
    }
}

fn form_label(ui: &mut egui::Ui, text: &str) {
    // Fixed width, right-aligned labels keep every field on the same column,
    // matching the reference layout. Painting avoids a nested layout inside
    // the surrounding `Grid`, which would shrink the cell to the text width.
    let (rect, _) = ui.allocate_exact_size(egui::vec2(120.0, 18.0), egui::Sense::hover());
    ui.painter().text(
        egui::pos2(rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        text,
        egui::TextStyle::Body.resolve(ui.style()),
        ui.visuals().text_color(),
    );
}

fn yes_no(lang: Lang, value: bool) -> &'static str {
    match (value, lang) {
        (true, Lang::Ru) => "да",
        (true, Lang::En) => "yes",
        (false, Lang::Ru) => "нет",
        (false, Lang::En) => "no",
    }
}

fn status_row(ui: &mut egui::Ui, ok: bool, label: &str, detail: &str) {
    ui.horizontal(|ui| {
        // A painted dot is independent of font glyph coverage.
        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        let color = if ok { GREEN } else { RED };
        if ok {
            ui.painter().circle_filled(rect.center(), 4.0, color);
        } else {
            ui.painter()
                .circle_stroke(rect.center(), 3.5, egui::Stroke::new(1.5, color));
        }
        ui.label(label);
        if !detail.is_empty() {
            ui.label(egui::RichText::new(detail).weak().small());
        }
    });
}

/// Large page title with a muted subtitle, as in the manager design.
fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(egui::RichText::new(title).size(26.0).strong().color(TEXT));
    ui.add_space(2.0);
    ui.label(egui::RichText::new(subtitle).size(13.0).color(SUBTEXT0));
    ui.add_space(18.0);
}

fn add_profile_buttons(
    ui: &mut egui::Ui,
    label: &str,
    height: f32,
    open: &mut bool,
) -> (egui::Response, bool) {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, TEXT)
        .size()
        .x;
    let size = egui::vec2(
        (text_width + 2.0 * ui.spacing().button_padding.x).ceil(),
        height,
    );
    let (rect, add) = ui.allocate_exact_size(size, egui::Sense::click());
    let local_rect = egui::Rect::from_min_size(rect.left_bottom(), size);
    let local_id = add.id.with("local");
    let over_local = *open
        && ui
            .ctx()
            .pointer_hover_pos()
            .is_some_and(|pos| local_rect.contains(pos) && ui.clip_rect().contains(pos));
    *open = !add.clicked()
        && (add.hovered()
            || add.has_focus()
            || over_local
            || ui.ctx().memory(|memory| memory.has_focus(local_id)));

    let outline = if *open { rect.union(local_rect) } else { rect };
    paint_add_profile_row(ui, rect, outline, &add, label, *open);
    let mut add_local = false;
    if *open {
        egui::Area::new(local_id.with("area"))
            .fixed_pos(local_rect.min)
            .default_size(local_rect.size())
            .order(egui::Order::Foreground)
            .constrain(false)
            .fade_in(false)
            .show(ui.ctx(), |ui| {
                ui.allocate_space(local_rect.size());
                let local = ui.interact(local_rect, local_id, egui::Sense::click());
                paint_add_profile_row(ui, local_rect, outline, &local, "Local", false);
                ui.painter().hline(
                    (local_rect.left() + 1.0)..=(local_rect.right() - 1.0),
                    local_rect.top(),
                    egui::Stroke::new(1.0, SURFACE1),
                );
                add_local = local.clicked();
            });
        if add_local {
            *open = false;
        }
    }
    (add, add_local)
}

fn paint_add_profile_row(
    ui: &egui::Ui,
    rect: egui::Rect,
    outline: egui::Rect,
    response: &egui::Response,
    label: &str,
    expanded_anchor: bool,
) {
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    let visuals = ui.style().interact(response);
    let fill = if expanded_anchor && !response.is_pointer_button_down_on() {
        SURFACE1
    } else {
        visuals.weak_bg_fill
    };
    ui.painter().with_clip_rect(rect).rect(
        outline,
        visuals.corner_radius,
        fill,
        egui::Stroke::new(1.0, SURFACE1),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::TextStyle::Button.resolve(ui.style()),
        visuals.text_color(),
    );
}

#[cfg(test)]
#[test]
fn local_add_row_stays_open_across_the_seam_and_creates_a_local_profile() {
    let ctx = egui::Context::default();
    crate::theme::apply(&ctx);
    let mut open = false;
    let mut frame = |events| {
        let mut start = egui::Pos2::ZERO;
        let mut button_height = 0.0;
        let mut action = (false, false);
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let picker = egui::ComboBox::from_id_salt("profile_picker")
                            .selected_text("Local")
                            .show_ui(ui, |_| {});
                        button_height = picker.response.rect.height();
                        let (add, local) = add_profile_buttons(ui, "+ Add", button_height, &mut open);
                        let delete = ui.button("Delete");
                        assert_eq!(add.rect.height(), button_height);
                        assert_eq!(add.rect.y_range(), delete.rect.y_range());
                        start = add.rect.left_top();
                        action = (add.clicked(), local);
                    });
                });
            },
        );
        let outlines: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|entry| match &entry.shape {
                egui::Shape::Rect(shape) if shape.rect.height() == 2.0 * button_height => {
                    Some((shape.rect, entry.clip_rect))
                }
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        (start, open, action, outlines, button_height)
    };
    let (start, _, _, _, button_height) = frame(vec![]);
    let upper = start + egui::vec2(20.0, button_height / 2.0);
    let lower = upper + egui::vec2(0.0, button_height);
    let outside = lower + egui::vec2(110.0, 0.0);
    assert!(!frame(vec![egui::Event::PointerMoved(lower)]).1);
    assert!(frame(vec![egui::Event::PointerMoved(upper)]).1);
    let (_, open, _, outlines, _) = frame(vec![egui::Event::PointerMoved(lower)]);
    assert!(open);
    let [(upper_outline, upper_clip), (lower_outline, lower_clip)] = outlines.as_slice() else {
        panic!("expected both halves of the shared outline");
    };
    assert_eq!(upper_outline, lower_outline);
    assert_eq!(upper_clip.bottom(), lower_clip.top());
    assert_eq!(upper_clip.x_range(), lower_clip.x_range());
    let click = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(vec![click(lower, true)]);
    assert_eq!(frame(vec![click(lower, false)]).2, (false, true));
    assert!(!frame(vec![egui::Event::PointerMoved(outside)]).1);
    frame(vec![egui::Event::PointerMoved(upper)]);
    frame(vec![click(upper, true)]);
    assert_eq!(frame(vec![click(upper, false)]).2, (true, false));
}

/// Rounded surface card used for every block of content.
fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(SURFACE0)
        .stroke(egui::Stroke::new(1.0, SURFACE1))
        .corner_radius(12)
        .inner_margin(egui::Margin::symmetric(18, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

#[derive(Clone, Copy)]
enum NavIcon {
    Servers,
    LocalServer,
    Note,
    Gear,
}

fn paint_servers(ui: &egui::Ui, rect: egui::Rect, color: egui::Color32) {
    let center = rect.center();
    let stroke = egui::Stroke::new(1.35, color);
    for y in [-4.25, 4.25] {
        let row = egui::Rect::from_center_size(center + egui::vec2(0.0, y), egui::vec2(14.0, 6.0));
        ui.painter().rect_stroke(row, 2.0, stroke, egui::StrokeKind::Inside);
        ui.painter().circle_filled(row.left_center() + egui::vec2(3.2, 0.0), 0.85, color);
    }
}

fn paint_local_server(ui: &egui::Ui, rect: egui::Rect, color: egui::Color32) {
    let center = rect.center();
    let stroke = egui::Stroke::new(1.35, color);
    let screen = egui::Rect::from_center_size(center - egui::vec2(0.0, 2.0), egui::vec2(14.0, 10.0));
    ui.painter().rect_stroke(screen, 2.0, stroke, egui::StrokeKind::Inside);
    ui.painter().vline(center.x, screen.bottom() - 0.5..=center.y + 6.0, stroke);
    ui.painter().hline(center.x - 4.0..=center.x + 4.0, center.y + 6.0, stroke);
}

fn paint_note(ui: &egui::Ui, rect: egui::Rect, color: egui::Color32) {
    let head = egui::pos2(rect.left() + 5.5, rect.bottom() - 5.0);
    let stem_top = rect.top() + 3.5;
    ui.painter().circle_filled(head, 3.2, color);
    ui.painter().line_segment(
        [
            egui::pos2(head.x + 3.2, head.y),
            egui::pos2(head.x + 3.2, stem_top),
        ],
        egui::Stroke::new(1.6, color),
    );
    ui.painter().line_segment(
        [
            egui::pos2(head.x + 3.2, stem_top),
            egui::pos2(rect.right() - 3.0, stem_top + 3.5),
        ],
        egui::Stroke::new(1.6, color),
    );
}

fn paint_gear(ui: &egui::Ui, rect: egui::Rect, color: egui::Color32) {
    let center = rect.center();
    let outer = 7.5;
    let inner = 3.0;
    let stroke = egui::Stroke::new(1.6, color);
    ui.painter().circle_stroke(center, inner + 1.6, stroke);
    for step in 0..8 {
        let angle = std::f32::consts::TAU * step as f32 / 8.0;
        let (sin, cos) = angle.sin_cos();
        ui.painter().line_segment(
            [
                center + egui::vec2(cos * (inner + 1.0), sin * (inner + 1.0)),
                center + egui::vec2(cos * outer, sin * outer),
            ],
            egui::Stroke::new(2.2, color),
        );
    }
}

fn profile_count(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Ru => match count {
            1 => "1 профиль".to_owned(),
            2..=4 => format!("{count} профиля"),
            _ => format!("{count} профилей"),
        },
        Lang::En => match count {
            1 => "1 profile".to_owned(),
            _ => format!("{count} profiles"),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn stat_input<T: Copy + PartialEq + std::fmt::Display>(
    ui: &mut egui::Ui,
    buffer: &mut HashMap<(String, &'static str), String>,
    profile_id: &str,
    key: &'static str,
    value: &mut Option<T>,
    width: f32,
    parse: impl Fn(&str) -> Option<Option<T>>,
) -> bool {
    let mut changed = false;
    let entry = buffer
        .entry((profile_id.to_owned(), key))
        .or_insert_with(|| value.map(|value| value.to_string()).unwrap_or_default());
    let response = ui.add(egui::TextEdit::singleline(entry).desired_width(width));
    if response.changed() {
        let parsed = if entry.trim().is_empty() {
            Some(None)
        } else {
            parse(entry)
        };
        if let Some(parsed) = parsed {
            if *value != parsed {
                *value = parsed;
                changed = true;
            }
        }
    }
    changed
}

fn stat_field<T: Copy + PartialEq + std::fmt::Display>(
    ui: &mut egui::Ui,
    buffer: &mut HashMap<(String, &'static str), String>,
    profile_id: &str,
    key: &'static str,
    label: &str,
    value: &mut Option<T>,
    parse: impl Fn(&str) -> Option<Option<T>>,
) -> bool {
    let mut changed = false;
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(label).size(11.5).color(SUBTEXT0));
        let width = ui.available_width().min(260.0);
        changed = stat_input(ui, buffer, profile_id, key, value, width, parse);
    });
    changed
}

#[allow(clippy::too_many_arguments)]
fn stat_u32(
    ui: &mut egui::Ui,
    buffer: &mut HashMap<(String, &'static str), String>,
    profile_id: &str,
    key: &'static str,
    label: &str,
    value: &mut Option<u32>,
) -> bool {
    stat_field(ui, buffer, profile_id, key, label, value, |text| {
        text.trim().parse::<u32>().ok().map(Some)
    })
}

fn stat_f32(
    ui: &mut egui::Ui,
    buffer: &mut HashMap<(String, &'static str), String>,
    profile_id: &str,
    key: &'static str,
    label: &str,
    value: &mut Option<f32>,
    range: std::ops::RangeInclusive<f32>,
) -> bool {
    stat_field(ui, buffer, profile_id, key, label, value, |text| {
        text.trim()
            .replace(',', ".")
            .parse::<f32>()
            .ok()
            .filter(|value| range.contains(value))
            .map(Some)
    })
}
