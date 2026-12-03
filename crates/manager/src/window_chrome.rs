use eframe::egui::{self, pos2, vec2, CursorIcon, Rect, ResizeDirection, ViewportCommand};
use st_core::i18n::{tr, Lang};
use winit::platform::windows::WindowExtWindows;

use crate::theme::{BASE, MANTLE, RED, SURFACE0, SURFACE1, TEXT};
use crate::WINDOW_TITLE;

const TITLE_HEIGHT: f32 = 34.0;
const BUTTON_WIDTH: f32 = 44.0;
const EDGE: f32 = 5.0;

pub fn remove_system_top_border(cc: &eframe::CreationContext<'_>) {
    if let Some(window) = cc.winit_window() {
        // The native drop shadow on a borderless window reserves one top pixel.
        window.set_undecorated_shadow(false);
    }
}

pub fn title_bar(ui: &mut egui::Ui, logo: Option<&egui::TextureHandle>, lang: Lang) {
    let maximized = is_maximized(ui);
    egui::Panel::top("title_bar")
        .exact_size(TITLE_HEIGHT)
        .resizable(false)
        .frame(egui::Frame::new().fill(MANTLE))
        .show(ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(
                vec2(ui.available_width(), TITLE_HEIGHT),
                egui::Sense::hover(),
            );
            let right = rect.right() - EDGE;
            let title_end = right - 3.0 * BUTTON_WIDTH;
            let title = Rect::from_min_max(
                pos2(rect.left() + EDGE, rect.top() + EDGE),
                pos2(title_end, rect.bottom()),
            );
            let drag = ui.interact(
                title,
                ui.scope_id().with("drag_title"),
                egui::Sense::click_and_drag(),
            );
            if drag.double_clicked() {
                ui.ctx()
                    .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            } else if drag.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }

            let y = rect.center().y;
            let mut x = rect.left() + 13.0;
            if let Some(logo) = logo {
                let image = Rect::from_center_size(pos2(x + 9.0, y), vec2(18.0, 18.0));
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter()
                    .image(logo.id(), image, uv, egui::Color32::WHITE);
                x += 25.0;
            }
            ui.painter().text(
                pos2(x, y),
                egui::Align2::LEFT_CENTER,
                WINDOW_TITLE,
                egui::FontId::proportional(13.0),
                TEXT,
            );
            ui.painter().hline(
                rect.x_range(),
                rect.bottom() - 0.5,
                egui::Stroke::new(1.0, SURFACE1),
            );

            for (index, button) in [
                CaptionButton::Minimize,
                CaptionButton::Maximize(maximized),
                CaptionButton::Close,
            ]
            .into_iter()
            .enumerate()
            {
                let x = title_end + BUTTON_WIDTH * index as f32;
                let bounds = Rect::from_min_size(
                    pos2(x, rect.top() + EDGE),
                    vec2(BUTTON_WIDTH, TITLE_HEIGHT - EDGE - 1.0),
                );
                caption_button(ui, bounds, button, lang);
            }
        });
}

#[derive(Clone, Copy)]
enum CaptionButton {
    Minimize,
    Maximize(bool),
    Close,
}

fn caption_button(ui: &mut egui::Ui, rect: Rect, button: CaptionButton, lang: Lang) {
    let (label, command) = match button {
        CaptionButton::Minimize => (
            tr(lang, "Свернуть", "Minimize"),
            ViewportCommand::Minimized(true),
        ),
        CaptionButton::Maximize(false) => (
            tr(lang, "Развернуть", "Maximize"),
            ViewportCommand::Maximized(true),
        ),
        CaptionButton::Maximize(true) => (
            tr(lang, "Восстановить", "Restore"),
            ViewportCommand::Maximized(false),
        ),
        CaptionButton::Close => (tr(lang, "Закрыть", "Close"), ViewportCommand::Close),
    };
    let response = ui.interact(rect, ui.scope_id().with(label), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let active = response.hovered() || response.has_focus();
    let mut ink = TEXT;
    if active {
        let fill = if matches!(button, CaptionButton::Close) {
            ink = BASE;
            RED
        } else {
            SURFACE0
        };
        ui.painter().rect_filled(rect.shrink(1.0), 4.0, fill);
    }

    let center = rect.center() - vec2(0.0, 1.0);
    let symbol = Rect::from_center_size(center, vec2(10.0, 10.0));
    let painter = ui.painter();
    let stroke = egui::Stroke::new(1.0, ink);
    match button {
        CaptionButton::Minimize => {
            painter.hline(symbol.x_range(), center.y, stroke);
        }
        CaptionButton::Maximize(maximized) => {
            if maximized {
                let back = symbol.shrink(1.0).translate(vec2(1.5, -1.5));
                let front = symbol.shrink(1.0).translate(vec2(-1.5, 1.5));
                painter.rect_stroke(back, 0.0, stroke, egui::StrokeKind::Inside);
                painter.rect_filled(front, 0.0, if active { SURFACE0 } else { MANTLE });
                painter.rect_stroke(front, 0.0, stroke, egui::StrokeKind::Inside);
            } else {
                painter.rect_stroke(symbol, 0.0, stroke, egui::StrokeKind::Inside);
            }
        }
        CaptionButton::Close => {
            painter.line_segment([symbol.left_top(), symbol.right_bottom()], stroke);
            painter.line_segment([symbol.right_top(), symbol.left_bottom()], stroke);
        }
    }
    if response.on_hover_text(label).clicked() {
        ui.ctx().send_viewport_cmd(command);
    }
}

pub fn resize_edges(ui: &mut egui::Ui) {
    if is_maximized(ui) {
        return;
    }
    let bounds = ui.ctx().viewport_rect();
    let inner = bounds.shrink(EDGE);
    use CursorIcon::{ResizeHorizontal, ResizeNeSw, ResizeNwSe, ResizeVertical};
    use ResizeDirection::{East, North, NorthEast, NorthWest, South, SouthEast, SouthWest, West};
    for (direction, cursor, a, b) in [
        (NorthWest, ResizeNwSe, bounds.left_top(), inner.left_top()),
        (
            NorthEast,
            ResizeNeSw,
            pos2(inner.right(), bounds.top()),
            pos2(bounds.right(), inner.top()),
        ),
        (
            SouthWest,
            ResizeNeSw,
            pos2(bounds.left(), inner.bottom()),
            pos2(inner.left(), bounds.bottom()),
        ),
        (
            SouthEast,
            ResizeNwSe,
            inner.right_bottom(),
            bounds.right_bottom(),
        ),
        (
            North,
            ResizeVertical,
            pos2(inner.left(), bounds.top()),
            inner.right_top(),
        ),
        (
            South,
            ResizeVertical,
            inner.left_bottom(),
            pos2(inner.right(), bounds.bottom()),
        ),
        (
            West,
            ResizeHorizontal,
            pos2(bounds.left(), inner.top()),
            inner.left_bottom(),
        ),
        (
            East,
            ResizeHorizontal,
            inner.right_top(),
            pos2(bounds.right(), inner.bottom()),
        ),
    ] {
        let response = ui.interact(
            Rect::from_min_max(a, b),
            ui.scope_id().with(("resize", direction as u8)),
            egui::Sense::drag(),
        );
        if response
            .on_hover_cursor(cursor)
            .drag_started_by(egui::PointerButton::Primary)
        {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::BeginResize(direction));
        }
    }
}

fn is_maximized(ui: &egui::Ui) -> bool {
    ui.input(|input| input.viewport().maximized.unwrap_or(false))
}
