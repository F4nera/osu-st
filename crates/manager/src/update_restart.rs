use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

pub fn trace_path() -> PathBuf {
    st_core::paths::logs_dir().join("updater-trace.log")
}

pub fn trace(message: &str) {
    let Ok(mut log) = OpenOptions::new()
        .append(true)
        .create(true)
        .open(trace_path())
    else {
        return;
    };
    let _ = writeln!(
        log,
        "{} manager: {message}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
    );
}

fn file_timestamp(path: &Path) -> Option<SystemTime> {
    path.metadata().ok()?.modified().ok()
}

pub fn log_timestamp(game_dir: &Path) -> Option<SystemTime> {
    game_dir
        .join("Logs")
        .join("update_success.log")
        .metadata()
        .ok()?
        .modified()
        .ok()
}

pub struct Relaunch {
    pub profile_id: String,
    pub game_dir: PathBuf,
    pub started_at: SystemTime,
}

pub enum UpdateEvent {
    ClosedUnprofiledGame,
    UnconfirmedClient,
    Finished(Result<Option<Relaunch>>),
}

pub struct UpdateWatch {
    pub receiver: Receiver<UpdateEvent>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for UpdateWatch {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Watch the update log from the start of the launch. The original process
/// handle can remain open while the updater has already started another client.
pub fn watch(mut child: Child, launch: Relaunch, baseline: Option<SystemTime>) -> UpdateWatch {
    let (send, receiver) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    thread::spawn(move || {
        let result = recover_after_update(&mut child, &launch, baseline, &worker_cancelled, &send)
            .map(|restart| restart.then_some(launch));
        let _ = send.send(UpdateEvent::Finished(result));
    });
    UpdateWatch {
        receiver,
        cancelled,
    }
}

fn completed_update(
    game_dir: &Path,
    baseline: Option<SystemTime>,
    started_at: SystemTime,
) -> Option<SystemTime> {
    let updated = log_timestamp(game_dir)?;
    (updated >= started_at && baseline.is_none_or(|previous| updated > previous)).then_some(updated)
}

fn recover_after_update(
    child: &mut Child,
    launch: &Relaunch,
    mut baseline: Option<SystemTime>,
    cancelled: &AtomicBool,
    events: &Sender<UpdateEvent>,
) -> Result<bool> {
    let mut exited_at = None;
    let marker = launch.game_dir.join(".require_update");
    let mut last_marker = file_timestamp(&marker);
    while !cancelled.load(Ordering::Relaxed) {
        let original_exited = child
            .try_wait()
            .context("cannot check the launched osu! process")?
            .is_some();
        if original_exited {
            exited_at.get_or_insert_with(Instant::now);
        }
        let marker_timestamp = file_timestamp(&marker);
        if marker_timestamp != last_marker {
            let changed = marker_timestamp
                .map(|time| chrono::DateTime::<chrono::Local>::from(time).to_rfc3339())
                .unwrap_or_else(|| "absent".into());
            trace(&format!(
                "original PID {}: .require_update changed; mtime={changed}",
                child.id()
            ));
            last_marker = marker_timestamp;
        }
        if let Some(updated) = completed_update(&launch.game_dir, baseline, launch.started_at) {
            baseline = Some(updated);
            let message = format!(
                "osu!updater: completion log advanced; original PID {} exited: {original_exited}",
                child.id()
            );
            crate::log_line(&message);
            trace(&message);
            if let Some(pid) = terminate_updater_relaunch(launch, child.id(), updated, cancelled)? {
                if events.send(UpdateEvent::ClosedUnprofiledGame).is_err() {
                    return Ok(false);
                }
                let mut idle_since = None;
                while !cancelled.load(Ordering::Relaxed) {
                    if st_core::process::is_alive(pid)
                        || st_core::process::game_or_updater_running()?
                    {
                        idle_since = None;
                    } else if idle_since.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_millis(650)
                    {
                        return Ok(true);
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                return Ok(false);
            }

            if !cancelled.load(Ordering::Relaxed) {
                let _ = events.send(UpdateEvent::UnconfirmedClient);
            }
        }
        if let Some(exited_at) = exited_at {
            let elapsed = exited_at.elapsed();
            if elapsed >= Duration::from_secs(120)
                || (elapsed >= Duration::from_secs(4)
                    && !st_core::process::game_or_updater_running()?)
            {
                return Ok(false);
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(false)
}

#[cfg(windows)]
fn terminate_updater_relaunch(
    launch: &Relaunch,
    original_pid: u32,
    updated: SystemTime,
    cancelled: &AtomicBool,
) -> Result<Option<u32>> {
    // Stable can also run its updater under the name osu!.exe. Require
    // fresh runtime output and completed update logs before touching a PID.
    let script = r#"$ErrorActionPreference='Stop'
$game = [IO.Path]::GetFullPath($env:OSU_ST_UPDATE_GAME)
$epoch = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$env:OSU_ST_UPDATE_TIME).UtcDateTime
$launchStart = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$env:OSU_ST_GAME_START).UtcDateTime
$originalPid = [uint32]$env:OSU_ST_ORIGINAL_PID
$session = (Get-Process -Id $PID).SessionId
$gameDir = [IO.Path]::GetDirectoryName($game)
$logs = Join-Path $gameDir 'Logs'
$runtimePath = Join-Path $logs 'runtime.log'
$updatePath = Join-Path $logs 'update.log'
$successPath = Join-Path $logs 'update_success.log'
$pendingPath = Join-Path $gameDir '.require_update'
$deadline = [DateTime]::UtcNow.AddSeconds(45)

$lastReason = 'no fresh game runtime'

function Get-RuntimeBlock($started) {
    $pending = Get-Item -LiteralPath $pendingPath -Force -ErrorAction SilentlyContinue
    if ($pending -and $pending.LastWriteTimeUtc -ge $epoch) { return 'another update is pending' }
    $update = Get-Item -LiteralPath $updatePath -ErrorAction SilentlyContinue
    if ($update -and $update.LastWriteTimeUtc -gt $epoch) { return 'update.log is newer than the last completion' }
    $runtime = Get-Item -LiteralPath $runtimePath -ErrorAction SilentlyContinue
    if (!$runtime -or $runtime.LastWriteTimeUtc -lt $started -or $runtime.LastWriteTimeUtc -le $epoch) {
        return 'runtime.log does not confirm this game'
    }
    return ''
}

while ([DateTime]::UtcNow -lt $deadline) {
    if (!(Get-Process -Id $env:OSU_ST_PARENT -ErrorAction SilentlyContinue)) { exit 2 }
    $success = Get-Item -LiteralPath $successPath -ErrorAction SilentlyContinue
    if ($success -and $success.LastWriteTimeUtc -gt $epoch) { $epoch = $success.LastWriteTimeUtc }
    $lastReason = Get-RuntimeBlock $launchStart
    if ($lastReason) {
        Start-Sleep -Milliseconds 200
        continue
    }
    $apps = @(Get-CimInstance Win32_Process -Filter "Name='osu!.exe' OR Name='osu!updater.exe'" |
        Where-Object { $_.SessionId -eq $session })
    if ($apps | Where-Object { $_.Name -eq 'osu!updater.exe' -and $_.ExecutablePath -and
        [IO.Path]::GetDirectoryName($_.ExecutablePath) -eq $gameDir }) {
        $lastReason = 'the installed osu!updater is still running'
        Start-Sleep -Milliseconds 200
        continue
    }
    $candidates = @($apps | Where-Object {
        $_.Name -eq 'osu!.exe' -and $_.ExecutablePath -eq $game -and $_.ProcessId -ne $originalPid -and
        $_.CommandLine -and $_.CommandLine -notmatch '(?i)(?:^|[\s"])-devserver(?:[\s"=]|$)' -and
        $_.CreationDate.ToUniversalTime() -ge $launchStart -and
        $_.CreationDate.ToUniversalTime() -le $epoch.AddSeconds(6)
    })
    $lastReason = "found $($candidates.Count) matching game processes"
    if ($candidates.Count -eq 1) {
        $candidate = $candidates[0]
        $app = Get-Process -Id $candidate.ProcessId -ErrorAction SilentlyContinue
        if ($app) {
            try {
                $null = $app.Handle
                $sameStart = [Math]::Abs(($app.StartTime.ToUniversalTime() - $candidate.CreationDate.ToUniversalTime()).TotalMilliseconds) -lt 100
                $lastReason = Get-RuntimeBlock $app.StartTime.ToUniversalTime()
                if (!$lastReason -and $sameStart -and $app.SessionId -eq $session -and $app.Path -eq $game -and
                    !$app.HasExited -and
                    (Get-Process -Id $env:OSU_ST_PARENT -ErrorAction SilentlyContinue)) {
                    $app.Kill()
                    Write-Output $candidate.ProcessId
                    exit 0
                }
                if (!$lastReason) { $lastReason = 'could not revalidate the selected process' }
            } catch {
                if (!$app.HasExited) { throw }
                $lastReason = 'the selected process already exited'
            } finally {
                $app.Dispose()
            }
        }
    }
    Start-Sleep -Milliseconds 200
}
[Console]::Error.WriteLine($lastReason)
exit 2"#;
    let millis = updated.duration_since(SystemTime::UNIX_EPOCH)?.as_millis();
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("OSU_ST_UPDATE_GAME", launch.game_dir.join("osu!.exe"))
        .env("OSU_ST_UPDATE_TIME", millis.to_string())
        .env(
            "OSU_ST_GAME_START",
            launch
                .started_at
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_millis()
                .to_string(),
        )
        .env("OSU_ST_ORIGINAL_PID", original_pid.to_string())
        .env("OSU_ST_PARENT", std::process::id().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    st_core::process::hide_console(&mut command);
    let mut inspector = command
        .spawn()
        .context("cannot handle the osu! updater relaunch")?;
    let deadline = Instant::now() + Duration::from_secs(50);
    while inspector.try_wait()?.is_none() {
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            let _ = inspector.kill();
            let _ = inspector.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(100));
    }
    let output = inspector.wait_with_output()?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .context("invalid osu! process id")?,
        )),
        Some(2) => {
            let reason = String::from_utf8_lossy(&output.stderr);
            if !reason.trim().is_empty() {
                crate::log_line(&format!("osu!updater: {}", reason.trim()));
            }
            Ok(None)
        }
        _ => anyhow::bail!(
            "cannot end the osu! updater relaunch: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

#[cfg(not(windows))]
fn terminate_updater_relaunch(
    _launch: &Relaunch,
    _original_pid: u32,
    _updated: SystemTime,
    _cancelled: &AtomicBool,
) -> Result<Option<u32>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_completion_during_the_launch_even_before_the_original_process_exits() -> Result<()>
    {
        let game_dir = std::env::temp_dir().join(format!("osu-st-update-{}", std::process::id()));
        let logs = game_dir.join("Logs");
        std::fs::create_dir_all(&logs)?;
        let log = logs.join("update_success.log");
        let started = SystemTime::now() - Duration::from_secs(20);
        std::fs::write(&log, "NoUpdate")?;
        let modified = log_timestamp(&game_dir).unwrap();
        assert_eq!(
            completed_update(&game_dir, Some(started), started),
            Some(modified)
        );
        assert_eq!(completed_update(&game_dir, Some(modified), modified), None);
        assert_eq!(
            completed_update(&game_dir, None, modified + Duration::from_secs(10)),
            None
        );
        std::fs::remove_file(log)?;
        std::fs::remove_dir(logs)?;
        std::fs::remove_dir(game_dir)?;
        Ok(())
    }
}
