//! Small Windows shell helpers.
//!
//! Used for actions that leave the manager, such as opening the osu! OAuth
//! application page in the default browser.

/// Opens `url` in the default browser.
#[cfg(windows)]
pub fn open_url(url: &str) -> anyhow::Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    let operation = wide(OsStr::new("open"));
    let file = wide(OsStr::new(url));

    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    if result as isize <= 32 {
        anyhow::bail!("ShellExecuteW(open) failed with code {}", result as isize);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn open_url(_url: &str) -> anyhow::Result<()> {
    anyhow::bail!("opening a browser is only implemented on Windows")
}

/// Creates a shortcut to launch the manager's currently selected profile.
#[cfg(windows)]
pub fn create_game_shortcut() -> anyhow::Result<()> {
    use anyhow::{bail, Context};

    let exe = std::env::current_exe()?;
    let script = r"$ErrorActionPreference='Stop'
$desktop = [Environment]::GetFolderPath('DesktopDirectory')
$target = $env:OSU_ST_SHORTCUT_EXE
$shell = New-Object -ComObject WScript.Shell
$link = $shell.CreateShortcut((Join-Path $desktop 'osu!ST.lnk'))
$link.TargetPath = $target
$link.Arguments = '--launch-osu'
$link.WorkingDirectory = [IO.Path]::GetDirectoryName($target)
$link.IconLocation = $target + ',0'
$link.Save()";
    let mut command = std::process::Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("OSU_ST_SHORTCUT_EXE", exe);
    crate::process::hide_console(&mut command);
    let output = command.output().context("cannot run PowerShell")?;
    if !output.status.success() {
        bail!(
            "cannot create osu!ST shortcut: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn create_game_shortcut() -> anyhow::Result<()> {
    anyhow::bail!("Windows desktop shortcuts are only available on Windows")
}
