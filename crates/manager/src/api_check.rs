use std::process::Command;
use std::time::Instant;

pub struct Report {
    pub beatmapsets: usize,
    pub elapsed_ms: u64,
}

pub fn check(client_id: &str, client_secret: &str) -> Result<Report, String> {
    let started = Instant::now();
    let exe = crate::gateway::gateway_exe().map_err(|err| err.to_string())?;
    let mut command = Command::new(exe);
    command
        .arg("check-osu-api")
        .current_dir(st_core::paths::app_dir())
        .env("OSU_API_CLIENT_ID", client_id.trim())
        .env("OSU_API_CLIENT_SECRET", client_secret.trim());
    st_core::process::hide_console(&mut command);
    let output = command.output().map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let beatmapsets = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            line.strip_prefix("osu! API connection OK; ranked results on first page: ")
        })
        .and_then(|count| count.trim().parse().ok())
        .ok_or_else(|| "unexpected response from osu-direct-gateway".to_string())?;

    Ok(Report {
        beatmapsets,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
