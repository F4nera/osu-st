use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use serde::Deserialize;
use st_core::i18n::{tr, Lang};
use st_core::profile::Profile;
use st_core::{paths, process};

use crate::theme::{BASE, BLUE, GREEN, LAVENDER, PEACH, RED, SUBTEXT0, SURFACE0, SURFACE1, TEXT};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Leaderboard,
    Players,
    Player(i64),
}

#[derive(Deserialize, Default)]
struct Summary {
    players: Vec<Player>,
    top: Vec<TopScore>,
}

#[derive(Deserialize)]
struct Player {
    id: i64,
    username: String,
    pp: f64,
    acc: f64,
    plays: i64,
    playtime: i64,
    ranked_score: i64,
    total_score: i64,
    max_combo: i64,
    total_hits: i64,
    created_at: i64,
    latest_activity: i64,
}

#[derive(Deserialize)]
struct TopScore {
    userid: i64,
    artist: String,
    title: String,
    version: String,
    grade: String,
    pp: f64,
    acc: f64,
    score: i64,
    max_combo: Option<i64>,
    map_max_combo: Option<i64>,
    n300: Option<i64>,
    #[serde(default)]
    n100: i64,
    #[serde(default)]
    n50: i64,
    #[serde(default)]
    nmiss: i64,
    #[serde(default)]
    ngeki: i64,
    #[serde(default)]
    nkatu: i64,
    mods: i64,
    submitted_at: i64,
    weight: Option<f64>,
}

#[derive(Default)]
pub struct PlayerForm {
    pub name: String,
    pub password: String,
}

impl PlayerForm {
    pub fn fields(&mut self, ui: &mut egui::Ui, lang: Lang, id: &str) {
        egui::Grid::new(id)
            .num_columns(2)
            .spacing([16.0, 8.0])
            .show(ui, |ui| {
                ui.label(tr(lang, "Никнейм", "Nickname"));
                ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(300.0));
                ui.end_row();
                ui.label(tr(lang, "Пароль", "Password"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.password)
                        .password(true)
                        .desired_width(300.0),
                );
                ui.end_row();
            });
    }

    pub fn is_complete(&self) -> bool {
        !self.name.trim().is_empty()
            && !self.name.contains(['\n', '\r'])
            && !self.password.is_empty()
    }
}

pub fn save_player(
    profile: &str,
    name: &str,
    password: &str,
    register: bool,
) -> anyhow::Result<()> {
    use std::io::Write as _;
    let dir = paths::local_server_dir(profile);
    let mut cmd = Command::new(crate::gateway::gateway_exe()?);
    cmd.arg(if register {
        "local-register"
    } else {
        "local-login"
    })
    .env("DATA_DIR", &dir)
    .env("OSU_ST_MANAGED", "0")
    .env("GATEWAY_MODE", "0")
    .env_remove("DATABASE_URL")
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    process::hide_console(&mut cmd);
    let secret = format!("{:x}", md5::compute(password));
    let input = serde_json::to_vec(&(name, secret))?;
    let mut child = cmd.spawn()?;
    let send = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Missing player input"))
        .and_then(|mut pipe| Ok(pipe.write_all(&input)?));
    if let Err(error) = send {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SummaryRevision {
    mode: usize,
    files: [Option<(SystemTime, u64)>; 2],
}

#[derive(Default)]
pub struct View {
    page: Page,
    mode: usize,
    standard: usize,
    profile_id: String,
    pending: Option<(SummaryRevision, Receiver<Result<Summary, String>>)>,
    revision: Option<SummaryRevision>,
    last_probe: Option<Instant>,
    data: Option<Result<Summary, String>>,
    avatar_path: Option<String>,
    avatar_player: Option<i64>,
    avatar: Option<egui::TextureHandle>,
}

impl View {
    pub fn show(&mut self, ui: &mut egui::Ui, lang: Lang, profile: &Profile) {
        let Some(local) = &profile.local else { return };
        if self.profile_id != profile.id {
            *self = Self {
                profile_id: profile.id.clone(),
                ..Self::default()
            };
        }
        let player_id = self
            .data
            .as_ref()
            .and_then(|data| data.as_ref().ok())
            .and_then(|data| {
                data.players.iter().find(|player| {
                    player.username.to_lowercase().replace(' ', "_")
                        == local.nickname.to_lowercase().replace(' ', "_")
                })
            })
            .map(|player| player.id);
        if self.avatar_path != local.avatar || self.avatar_player != player_id {
            self.avatar_path = local.avatar.clone();
            self.avatar_player = player_id;
            let source = local.avatar.as_deref().map(std::path::PathBuf::from);
            let dir = paths::local_server_dir(&profile.id).join("avatars");
            let cached = player_id
                .filter(|_| source.is_some())
                .into_iter()
                .flat_map(|id| [dir.join(format!("{id}.png")), dir.join(format!("{id}.jpg"))]);
            self.avatar = source
                .into_iter()
                .chain(cached)
                .filter(|path| {
                    std::fs::metadata(path).is_ok_and(|meta| meta.len() <= 10 * 1024 * 1024)
                })
                .find_map(|path| image::open(path).ok())
                .map(|image| {
                    let image = image.thumbnail(128, 128).into_rgba8();
                    let pixels = egui::ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        &image,
                    );
                    ui.ctx().load_texture(
                        "local-player-avatar",
                        pixels,
                        egui::TextureOptions::LINEAR,
                    )
                });
        }
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.heading("Local Server");
                ui.label(egui::RichText::new(&profile.name).color(SUBTEXT0));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button = if let Some(avatar) = &self.avatar {
                    egui::Button::image(
                        egui::Image::new((avatar.id(), egui::vec2(36.0, 36.0))).corner_radius(8),
                    )
                } else {
                    let initial = local
                        .nickname
                        .chars()
                        .next()
                        .unwrap_or('?')
                        .to_uppercase()
                        .to_string();
                    egui::Button::new(egui::RichText::new(initial).size(17.0).strong())
                        .min_size(egui::vec2(40.0, 40.0))
                };
                if ui
                    .add_enabled(player_id.is_some(), button)
                    .on_hover_text(tr(lang, "Профиль игрока", "Player profile"))
                    .clicked()
                {
                    if let Some(id) = player_id {
                        self.page = Page::Player(id);
                    }
                }
            });
        });
        ui.add_space(14.0);
        let before = (self.mode, self.standard);
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.page,
                Page::Leaderboard,
                tr(lang, "Лидерборд", "Leaderboard"),
            );
            ui.selectable_value(&mut self.page, Page::Players, tr(lang, "Игроки", "Players"));
            if matches!(self.page, Page::Player(_)) {
                ui.colored_label(LAVENDER, tr(lang, "Профиль игрока", "Player profile"));
            }
            egui::ComboBox::from_id_salt("local_ruleset")
                .selected_text(RULESETS[self.mode])
                .show_ui(ui, |ui| {
                    for (index, name) in RULESETS.iter().enumerate() {
                        ui.selectable_value(&mut self.mode, index, *name);
                    }
                });
        });
        if self.mode == 0 && self.page != Page::Players {
            ui.horizontal(|ui| {
                for (index, label) in ["Vanilla", "Relax", "Autopilot"].into_iter().enumerate() {
                    ui.selectable_value(&mut self.standard, index, label);
                }
            });
        }
        if before != (self.mode, self.standard) {
            self.data = None;
            self.revision = None;
            self.last_probe = None;
        }
        ui.separator();
        self.poll(ui.ctx());
        match &self.data {
            Some(Ok(data)) if !data.players.is_empty() => match self.page {
                Page::Leaderboard | Page::Players => {
                    if let Some(id) = players(ui, lang, data, self.page == Page::Leaderboard) {
                        self.page = Page::Player(id);
                    }
                }
                Page::Player(id) => player(ui, lang, data, id, self.mode),
            },
            Some(Ok(_)) => {
                ui.label(tr(
                    lang,
                    "Создай игрока в настройках Local-профиля.",
                    "Create a player in the Local profile settings.",
                ));
            }
            Some(Err(error)) => {
                ui.colored_label(RED, error);
            }
            None => {
                ui.spinner();
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mode = if self.mode == 0 {
            [0, 4, 8][self.standard]
        } else {
            self.mode
        };
        if let Some((requested, pending)) = &self.pending {
            match pending.try_recv() {
                Ok(data) => {
                    if requested.mode == mode {
                        if data.is_err() {
                            self.revision = None;
                        }
                        self.data = Some(data);
                    }
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.revision = None;
                }
                Err(TryRecvError::Empty) => return,
            }
        }

        let interval = Duration::from_secs(2);
        ctx.request_repaint_after(interval);
        if self
            .last_probe
            .is_some_and(|time| time.elapsed() < interval)
        {
            return;
        }
        self.last_probe = Some(Instant::now());
        let dir = paths::local_server_dir(&self.profile_id);
        let files = ["osu.db", "osu.db-wal"].map(|file| {
            let metadata = std::fs::metadata(dir.join(file)).ok()?;
            Some((metadata.modified().ok()?, metadata.len()))
        });
        let revision = SummaryRevision { mode, files };
        if self.revision == Some(revision) {
            return;
        }
        self.revision = Some(revision);
        let (tx, rx) = mpsc::channel();
        self.pending = Some((revision, rx));
        let ctx = ctx.clone();
        let profile = self.profile_id.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_summary(&profile, mode).map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }
}

const RULESETS: [&str; 4] = ["osu!", "taiko", "catch", "mania"];

fn read_summary(profile: &str, mode: usize) -> anyhow::Result<Summary> {
    let dir = paths::local_server_dir(profile);
    if !dir.join("osu.db").is_file() {
        return Ok(Summary::default());
    }
    let mut cmd = Command::new(crate::gateway::gateway_exe()?);
    cmd.args(["local-summary", &mode.to_string()])
        .current_dir(&dir)
        .env("DATA_DIR", &dir)
        .env_remove("DATABASE_URL")
        .env("OSU_ST_MANAGED", "0")
        .env("GATEWAY_MODE", "0")
        .stdin(Stdio::null());
    process::hide_console(&mut cmd);
    let output = cmd.output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn players(ui: &mut egui::Ui, lang: Lang, data: &Summary, leaderboard: bool) -> Option<i64> {
    let mut selected = None;
    egui::Grid::new("local_player_list")
        .striped(true)
        .spacing([18.0, 10.0])
        .show(ui, |ui| {
            if leaderboard {
                ui.strong("#");
            }
            ui.strong(tr(lang, "Игрок", "Player"));
            if leaderboard {
                ui.strong("PP");
                ui.strong(tr(lang, "Точность", "Accuracy"));
                ui.strong(tr(lang, "Игры", "Plays"));
            } else {
                ui.strong(tr(lang, "Создан", "Joined"));
                ui.strong(tr(lang, "Последний вход", "Last login"));
            }
            ui.end_row();
            for (index, player) in data.players.iter().enumerate() {
                if leaderboard {
                    ui.label((index + 1).to_string());
                }
                if ui.link(&player.username).clicked() {
                    selected = Some(player.id);
                }
                if leaderboard {
                    ui.colored_label(GREEN, format!("{:.2}", player.pp));
                    ui.label(format!("{:.2}%", player.acc));
                    ui.label(player.plays.to_string());
                } else {
                    ui.label(date(player.created_at));
                    ui.label(date(player.latest_activity));
                }
                ui.end_row();
            }
        });
    selected
}

fn player(ui: &mut egui::Ui, lang: Lang, data: &Summary, id: i64, ruleset: usize) {
    let Some((index, player)) = data
        .players
        .iter()
        .enumerate()
        .find(|(_, player)| player.id == id)
    else {
        return;
    };
    egui::Frame::new()
        .fill(SURFACE0)
        .corner_radius(10)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(&player.username);
                ui.colored_label(LAVENDER, format!("#{}", index + 1));
            });
            ui.add_space(8.0);
            egui::Grid::new("local_player_stats")
                .num_columns(4)
                .spacing([18.0, 7.0])
                .show(ui, |ui| {
                    ui.label("PP");
                    ui.colored_label(GREEN, format!("{:.2}", player.pp));
                    ui.label(tr(lang, "Точность", "Accuracy"));
                    ui.label(format!("{:.2}%", player.acc));
                    ui.end_row();
                    ui.label(tr(lang, "Игры", "Plays"));
                    ui.label(player.plays.to_string());
                    ui.label(tr(lang, "Время игры", "Play time"));
                    ui.label(format!(
                        "{}:{:02}",
                        player.playtime / 3600,
                        (player.playtime / 60) % 60
                    ));
                    ui.end_row();
                    ui.label(tr(lang, "Ранговый счёт", "Ranked score"));
                    ui.label(player.ranked_score.to_string());
                    ui.label(tr(lang, "Общий счёт", "Total score"));
                    ui.label(player.total_score.to_string());
                    ui.end_row();
                    ui.label(tr(lang, "Макс. комбо", "Max combo"));
                    ui.label(format!("{}x", player.max_combo));
                    ui.label(tr(lang, "Всего попаданий", "Total hits"));
                    ui.label(player.total_hits.to_string());
                    ui.end_row();
                });
        });
    ui.add_space(14.0);
    ui.heading(tr(lang, "Лучшие скоры", "Top scores"));
    if !data.top.iter().any(|score| score.userid == id) {
        ui.label(tr(
            lang,
            "Здесь появятся скоры с Ranked и Approved карт.",
            "Ranked and Approved scores will appear here.",
        ));
    }
    for score in data.top.iter().filter(|score| score.userid == id) {
        score_row(ui, lang, score, ruleset);
    }
}

fn score_row(ui: &mut egui::Ui, lang: Lang, score: &TopScore, ruleset: usize) {
    let (grade, grade_color) = match score.grade.as_str() {
        "X" => ("SS", PEACH),
        "XH" => ("SS", TEXT),
        "SH" => ("S", TEXT),
        "S" => ("S", BLUE),
        "A" => ("A", GREEN),
        "B" => ("B", LAVENDER),
        other => (other, RED),
    };
    let mods = mod_labels(score.mods);
    let details = score_details(score, ruleset);

    egui::Frame::new()
        .fill(SURFACE0)
        .stroke(egui::Stroke::new(1.0, SURFACE1))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            let width = ui.available_width();
            let stack_mods = !mods.is_empty() && width < 550.0;
            let height = if stack_mods { 85.0 } else { 61.0 };
            let (row, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
            let top = row.top();
            let left = row.left();
            let pill =
                egui::Rect::from_min_size(egui::pos2(left, top + 18.0), egui::vec2(36.0, 25.0));
            ui.painter().rect_filled(pill, 12, grade_color);
            ui.painter().text(
                pill.center(),
                egui::Align2::CENTER_CENTER,
                grade,
                egui::FontId::proportional(14.0),
                BASE,
            );

            let pp_rect = egui::Rect::from_min_size(
                egui::pos2(row.right() - 132.0, top),
                egui::vec2(132.0, 61.0),
            );
            ui.painter().rect_filled(pp_rect, 7, BASE);
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(pp_rect.shrink2(egui::vec2(8.0, 5.0)))
                    .layout(egui::Layout::top_down(egui::Align::Max)),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        egui::RichText::new(format!("{:.2} pp", score.pp))
                            .strong()
                            .size(16.0)
                            .color(RED),
                    );
                    ui.label(
                        egui::RichText::new(format!("{:.2}%", score.acc))
                            .strong()
                            .size(12.0)
                            .color(PEACH),
                    );
                    if let Some(weight) = score.weight {
                        let weighted_pp =
                            format!("{:.2} pp · {:.0}%", score.pp * weight, weight * 100.0);
                        ui.small(weighted_pp).on_hover_text(tr(
                            lang,
                            "PP с учётом веса скора",
                            "Weighted PP",
                        ));
                    }
                },
            );

            let details_left = left + 46.0;
            let details_end = pp_rect.left() - 8.0;
            let mod_width = if mods.is_empty() || stack_mods {
                0.0
            } else {
                136.0
            };
            let text_rect = egui::Rect::from_min_max(
                egui::pos2(details_left, top + 3.0),
                egui::pos2(details_end - mod_width, top + 61.0),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(text_rect), |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let map = format!("{} · {}", score.title, score.artist);
                ui.add(egui::Label::new(egui::RichText::new(map).strong()).truncate());
                ui.add(egui::Label::new(egui::RichText::new(details).small()).truncate());
                let mut meta = egui::text::LayoutJob::default();
                for (text, color) in [
                    (score.version.as_str(), LAVENDER),
                    ("  ·  ", SUBTEXT0),
                    (&date(score.submitted_at), SUBTEXT0),
                ] {
                    meta.append(
                        text,
                        0.0,
                        egui::TextFormat::simple(egui::FontId::proportional(11.5), color),
                    );
                }
                ui.add(egui::Label::new(meta).truncate());
            });

            if !mods.is_empty() {
                let mod_rect = if stack_mods {
                    egui::Rect::from_min_max(
                        egui::pos2(details_left, top + 63.0),
                        row.right_bottom(),
                    )
                } else {
                    let y = if mods.len() > 4 { 8.0 } else { 21.0 };
                    egui::Rect::from_min_max(
                        egui::pos2(text_rect.right() + 8.0, top + y),
                        egui::pos2(details_end, top + 61.0),
                    )
                };
                ui.scope_builder(egui::UiBuilder::new().max_rect(mod_rect), |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                    ui.horizontal_wrapped(|ui| {
                        for label in &mods {
                            let color = match label.as_str() {
                                "DT" | "NC" | "HR" | "FL" => RED,
                                "RX" | "AP" | "HT" => LAVENDER,
                                "EZ" | "NF" => GREEN,
                                _ => BLUE,
                            };
                            egui::Frame::new()
                                .fill(color)
                                .corner_radius(5)
                                .inner_margin(egui::Margin::symmetric(5, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(label).size(11.0).strong().color(BASE),
                                    );
                                });
                        }
                    });
                });
            }
        });
}

fn score_details(score: &TopScore, ruleset: usize) -> String {
    let digits = score.score.to_string();
    let mut details = String::new();
    for (index, digit) in digits.bytes().enumerate() {
        if index != 0 && (digits.len() - index) % 3 == 0 {
            details.push(' ');
        }
        details.push(char::from(digit));
    }
    if let Some(combo) = score.max_combo {
        details.push_str(&format!("  ·  {combo}x"));
        if let Some(max) = score.map_max_combo {
            details.push_str(&format!(" / {max}x"));
        }
    }
    if let Some(n300) = score.n300 {
        let hits = match ruleset {
            1 => vec![n300, score.n100, score.nmiss],
            2 => vec![n300, score.n100, score.n50, score.nkatu, score.nmiss],
            3 => vec![
                score.ngeki,
                n300,
                score.nkatu,
                score.n100,
                score.n50,
                score.nmiss,
            ],
            _ => vec![n300, score.n100, score.n50, score.nmiss],
        };
        let hits: Vec<_> = hits.iter().map(i64::to_string).collect();
        details.push_str(&format!("  ·  [{}]", hits.join(" / ")));
    }
    details
}

fn date(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .filter(|_| timestamp > 0)
        .map_or_else(
            || "—".to_owned(),
            |date| {
                date.with_timezone(&chrono::Local)
                    .format("%d.%m.%Y")
                    .to_string()
            },
        )
}

fn mod_labels(mods: i64) -> Vec<String> {
    let mut labels = Vec::new();
    for (bit, code) in [
        (0, "NF"),
        (1, "EZ"),
        (3, "HD"),
        (4, "HR"),
        (5, "SD"),
        (6, "DT"),
        (7, "RX"),
        (8, "HT"),
        (9, "NC"),
        (10, "FL"),
        (12, "SO"),
        (13, "AP"),
        (14, "PF"),
        (15, "4K"),
        (16, "5K"),
        (17, "6K"),
        (18, "7K"),
        (19, "8K"),
        (20, "FI"),
        (24, "9K"),
        (26, "1K"),
        (27, "3K"),
        (28, "2K"),
        (30, "MR"),
    ] {
        if mods & (1 << bit) != 0
            && !(bit == 6 && mods & (1 << 9) != 0)
            && !(bit == 5 && mods & (1 << 14) != 0)
        {
            labels.push(code.to_owned());
        }
    }
    if labels.is_empty() && mods != 0 {
        labels.push(format!("+{mods}"));
    }
    labels
}
