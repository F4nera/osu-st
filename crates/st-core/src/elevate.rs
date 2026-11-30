//! Windows elevation helpers.
//!
//! Only the helper that edits the system hosts file needs administrator rights.

#[cfg(windows)]
pub fn is_elevated() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    true
}

#[cfg(windows)]
pub fn run_hosts_helper(operation: &str) -> anyhow::Result<()> {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, WaitForSingleObject, INFINITE,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
        SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    anyhow::ensure!(matches!(operation, "--apply-hosts" | "--remove-hosts"));
    let exe = std::env::current_exe()?;
    let runas = wide(OsStr::new("runas"));
    let file = wide(exe.as_os_str());
    let params = wide(OsStr::new(operation));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
    info.lpVerb = runas.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = SW_HIDE;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    anyhow::ensure!(
        !info.hProcess.is_null(),
        "Windows did not return a hosts helper process"
    );
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    let handle = process.as_raw_handle();
    if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut status = 0;
    if unsafe { GetExitCodeProcess(handle, &mut status) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    anyhow::ensure!(status == 0, "the hosts helper failed (exit code {status})");
    Ok(())
}

#[cfg(not(windows))]
pub fn run_hosts_helper(_operation: &str) -> anyhow::Result<()> {
    anyhow::bail!("elevation is only implemented on Windows")
}
