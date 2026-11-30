use std::env;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

/// Root directory for configuration, certificates and logs.
///
/// `OSU_ST_HOME` overrides the default (`%APPDATA%\osu!ST`) which is handy
/// for tests and portable installs.
pub fn app_dir() -> PathBuf {
    if let Some(home) = env::var_os("OSU_ST_HOME") {
        return PathBuf::from(home);
    }
    let base = env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("osu-st"));
    base.join("osu!ST")
}

pub fn local_server_dir(id: &str) -> PathBuf {
    let key = id
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    app_dir()
        .join("local-servers")
        .join(format!("profile-{key}"))
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn certs_dir() -> PathBuf {
    app_dir().join("certs")
}

pub fn logs_dir() -> PathBuf {
    app_dir().join("logs")
}

pub fn cache_dir() -> PathBuf {
    app_dir().join("cache")
}

pub fn game_config_backups_dir() -> PathBuf {
    app_dir().join("game-config-backups")
}

pub fn ensure_dirs() -> Result<()> {
    for dir in [app_dir(), certs_dir(), logs_dir(), cache_dir()] {
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    Ok(())
}

pub fn open_in_explorer(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

/// Looks for an installed osu!stable.
///
/// Checks the file association in the registry first (it stores the real
/// install location), then the usual locations.
pub fn detect_game_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = game_dir_from_registry() {
        candidates.push(dir);
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("osu!"));
    }
    if let Some(program_files) = env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(program_files).join("osu!"));
    }
    for drive in ["C:", "D:", "E:", "F:"] {
        candidates.push(PathBuf::from(format!("{drive}\\osu!")));
        candidates.push(PathBuf::from(format!("{drive}\\Games\\osu!")));
    }

    candidates
        .into_iter()
        .find(|dir| dir.join("osu!.exe").is_file())
}

pub fn game_dir_from_registry() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("reg");
        command.args(["query", r"HKEY_CLASSES_ROOT\osu\shell\open\command", "/ve"]);
        crate::process::hide_console(&mut command);
        let output = command.output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        // REG_SZ    "C:\osu!\osu!.exe" "%1"
        let start = text.find('"')? + 1;
        let rest = &text[start..];
        let end = rest.find('"')?;
        let exe = PathBuf::from(&rest[..end]);
        exe.parent().map(|p| p.to_path_buf())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn default_songs_dir(game_dir: &std::path::Path) -> PathBuf {
    game_dir.join("Songs")
}
