//! Stops the gateway when the osu! client it was started for has closed.
//!
//! The manager starts the gateway in the background and then launches the
//! game. Because the manager itself may be closed (and the desktop shortcut
//! starts both processes from a short-lived helper), the gateway watches the
//! game process directly. Manual gateway starts do not set `OSU_AUTO_EXIT`, so
//! they keep running until the user stops them.

use std::time::{Duration, Instant};

/// How long to wait for the game to appear after the gateway starts.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(180);
/// osu!stable restarts itself for updates; keep the gateway alive briefly so
/// the relaunched client can still connect.
const EXIT_GRACE: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

fn game_active(game: &str) -> bool {
    // During an update osu! exits and hands over to the updater. Keep the
    // gateway up so the game can connect again once the update finishes.
    process_running(game) || process_running("osu!updater.exe")
}

pub fn spawn(config: &crate::config::Config) {
    if !config.auto_exit || !(config.gateway_mode || config.managed_local) {
        return;
    }
    let game = std::env::var("OSU_GAME_EXE")
        .ok()
        .map(std::path::PathBuf::from)
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "osu!.exe".to_string());

    let config = config.clone();
    let runtime = tokio::runtime::Handle::current();
    if let Err(error) = std::thread::Builder::new()
        .name("osu-watch".into())
        .spawn(move || watch(&game, &config, runtime))
    {
        tracing::warn!("could not start the osu! process watcher: {error}");
    }
}

fn watch(game: &str, config: &crate::config::Config, runtime: tokio::runtime::Handle) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if game_active(game) {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    if !game_active(game) {
        tracing::warn!(
            "{game} did not start within {} s; stopping the gateway",
            STARTUP_TIMEOUT.as_secs()
        );
        std::process::exit(0);
    }

    tracing::info!("{game} detected; the gateway will stop after the game closes");
    let mut missing_since: Option<Instant> = None;
    loop {
        std::thread::sleep(POLL_INTERVAL);
        if game_active(game) {
            missing_since = None;
            continue;
        }
        let since = *missing_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= EXIT_GRACE {
            runtime.block_on(crate::replay_import::flush(config));
            tracing::info!("{game} closed; stopping the gateway");
            std::process::exit(0);
        }
    }
}

#[cfg(windows)]
fn process_running(name: &str) -> bool {
    process_id(name).is_some()
}

#[cfg(windows)]
fn process_id(name: &str) -> Option<u32> {
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct ProcessEntry32W {
        size: u32,
        usage: u32,
        process_id: u32,
        default_heap_id: usize,
        module_id: u32,
        threads: u32,
        parent_process_id: u32,
        base_priority: i32,
        flags: u32,
        exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot as isize == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ProcessEntry32W>() as u32;

    let mut found = None;
    let mut next = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while next {
        let end = entry
            .exe_file
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(entry.exe_file.len());
        if let Ok(entry_name) = String::from_utf16(&entry.exe_file[..end]) {
            if entry_name.eq_ignore_ascii_case(name) {
                found = Some(entry.process_id);
                break;
            }
        }
        next = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }

    unsafe {
        CloseHandle(snapshot);
    }
    found
}

#[cfg(not(windows))]
fn process_running(_name: &str) -> bool {
    // Auto-exit is only requested by the Windows manager.
    true
}
