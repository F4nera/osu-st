use std::fs;
use std::io::{Read, Seek, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use crate::config::GATEWAY_DOMAIN;
use crate::paths;
use crate::profile::Service;

pub const MARK_BEGIN: &str = "# >>> osu!ST managed block >>>";
pub const MARK_END: &str = "# <<< osu!ST managed block <<<";
const SESSION_MARK: &str = "# osu!ST gateway PID ";

pub fn hosts_path() -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
        let mut buffer = [0u16; 32768];
        let len = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        let root = if len > 0 && (len as usize) < buffer.len() {
            PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len as usize]))
        } else {
            PathBuf::from(r"C:\Windows")
        };
        root.join("System32")
            .join("drivers")
            .join("etc")
            .join("hosts")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/hosts")
    }
}

pub fn gateway_hosts() -> Vec<String> {
    std::iter::once(GATEWAY_DOMAIN.to_owned())
        .chain(Service::ALL.map(|service| format!("{}.{GATEWAY_DOMAIN}", service.prefix())))
        .collect()
}

pub fn render_block() -> String {
    let mut out = String::new();
    out.push_str(MARK_BEGIN);
    out.push_str("\r\n");
    for host in gateway_hosts() {
        out.push_str(&format!("127.0.0.1 {host}\r\n"));
    }
    out.push_str(MARK_END);
    out.push_str("\r\n");
    out
}

pub fn read_hosts() -> Result<String> {
    let path = hosts_path();
    fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))
}

fn edit_hosts(update: impl FnOnce(&str) -> String) -> Result<()> {
    let path = hosts_path();
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1); // FILE_SHARE_READ
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("cannot open {} for editing", path.display()))?;
    let mut current = String::new();
    file.read_to_string(&mut current)?;
    let next = update(&current);
    if next != current {
        file.rewind()?;
        file.write_all(next.as_bytes())?;
        file.set_len(next.len() as u64)?;
        file.sync_all()?;
    }
    Ok(())
}

pub fn backup() -> Result<PathBuf> {
    paths::ensure_dirs()?;
    let current = read_hosts()?;
    let backup = paths::app_dir().join("hosts.backup");
    fs::write(&backup, current).with_context(|| format!("cannot write {}", backup.display()))?;
    Ok(backup)
}

pub fn apply() -> Result<()> {
    edit_hosts(|current| {
        let mut next = strip_block(current);
        if !next.is_empty() && !next.ends_with('\n') {
            next.push_str("\r\n");
        }
        next.push_str(&render_block());
        next
    })
}

pub fn remove() -> Result<()> {
    edit_hosts(strip_block).context("cannot clean hosts")
}

pub fn strip_block(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == MARK_BEGIN {
            inside = true;
            continue;
        }
        if trimmed == MARK_END {
            inside = false;
            continue;
        }
        if !inside {
            out.push_str(line);
        }
    }
    out
}

pub fn current_block() -> Option<Vec<String>> {
    let text = read_hosts().ok()?;
    block_lines(&text)
}

fn block_lines(text: &str) -> Option<Vec<String>> {
    let mut inside = false;
    let mut seen = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == MARK_BEGIN {
            inside = true;
            seen = true;
            continue;
        }
        if trimmed == MARK_END {
            inside = false;
            continue;
        }
        if inside && !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    if seen {
        Some(lines)
    } else {
        None
    }
}

/// True when the managed block exactly matches the expected profiles.
pub fn is_applied() -> bool {
    let expected: Vec<String> = render_block()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && l != MARK_BEGIN && l != MARK_END)
        .collect();
    current_block()
        .map(|actual| {
            actual
                .into_iter()
                .filter(|line| !line.starts_with(SESSION_MARK))
                .eq(expected)
        })
        .unwrap_or(false)
}

pub fn ensure_writable() -> Result<()> {
    let path = hosts_path();
    if !path.is_file() {
        bail!("hosts file not found at {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_roundtrip() {
        let text = format!("127.0.0.1 localhost\n{}", render_block());
        let stripped = strip_block(&text);
        assert!(!stripped.contains(GATEWAY_DOMAIN));
        assert!(stripped.contains("127.0.0.1 localhost"));
    }
}
