// Hide the console window in every build: the manager is a GUI application.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod api_check;
mod app;
mod gateway;
mod local_server;
mod theme;
mod update_restart;
#[cfg(windows)]
mod window_chrome;

use std::io::Write;

use st_core::config::AppConfig;
use st_core::paths;

fn main() -> eframe::Result<()> {
    // Without a console, startup errors would be lost. Keep them in
    // `%APPDATA%\osu!ST\logs\manager.log` instead.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_line(&format!("panic: {info}"));
        default_hook(info);
    }));

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [operation] = args.as_slice() {
        let action = match operation.as_str() {
            "--apply-hosts" => Some(st_core::hosts::apply as fn() -> anyhow::Result<()>),
            "--remove-hosts" => Some(st_core::hosts::remove as fn() -> anyhow::Result<()>),
            _ => None,
        };
        if let Some(action) = action {
            std::process::exit(if !st_core::elevate::is_elevated() {
                2
            } else if action().is_err() {
                1
            } else {
                0
            });
        }
    }
    let launch_on_start = args.iter().any(|arg| arg == "--launch-osu");

    let _ = paths::ensure_dirs();
    if let Ok(exe) = std::env::current_exe() {
        log_line(&format!("osu!ST manager started from {}", exe.display()));
    }
    let (config, config_error) = match AppConfig::load() {
        Ok(config) => (config, None),
        Err(err) => {
            let mut message = format!("cannot load the configuration: {err:#}");
            if let Some(backup) = AppConfig::backup_broken() {
                message.push_str(&format!("; a copy is kept in {}", backup.display()));
            }
            report(&message);
            (AppConfig::default(), Some(message))
        }
    };
    if !AppConfig::config_path().is_file() {
        if let Err(err) = config.save() {
            report(&format!("cannot save the initial configuration: {err:#}"));
        }
    }

    let icon = load_icon();

    let options = eframe::NativeOptions {
        viewport: {
            let mut viewport = egui::ViewportBuilder::default()
                .with_inner_size([980.0, 730.0])
                .with_min_inner_size([900.0, 640.0])
                .with_title(WINDOW_TITLE)
                .with_decorations(!cfg!(windows));
            if let Some(icon) = &icon {
                viewport = viewport.with_icon(std::sync::Arc::new(icon.clone()));
            }
            viewport
        },
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::App::new(
                cc,
                config,
                icon,
                config_error,
                launch_on_start,
            )))
        }),
    )
}

const WINDOW_TITLE: &str = "osu! Server Tweaks";

fn load_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/app.ico");
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Ico)
        .ok()?
        .to_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}

fn report(message: &str) {
    eprintln!("osu!ST: {message}");
    log_line(message);
}

fn log_line(message: &str) {
    let _ = std::fs::create_dir_all(paths::logs_dir());
    let path = paths::logs_dir().join("manager.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "{} {message}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
    }
}
