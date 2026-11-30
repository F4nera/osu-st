//! Generates a test CA/leaf certificate in `%TEMP%\osu-st-test-home`.
//!
//! Useful for checking the gateway without touching the real Windows store:
//! `cargo run -p osu-local --example gen-certs`

use st_core::cert;
use st_core::paths;
use st_core::profile::Service;

fn main() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join("osu-st-test-home");
    std::env::set_var("OSU_ST_HOME", &home);
    paths::ensure_dirs()?;

    let domain = "bancho.test.local".to_string();
    let mut domains = vec![domain.clone()];
    for service in Service::ALL {
        domains.push(format!("{}.{}", service.prefix(), domain));
    }
    cert::ensure_leaf(&domains)?;

    println!("home:     {}", home.display());
    println!("cert:     {}", cert::paths().leaf_cert.display());
    println!("key:      {}", cert::paths().leaf_key.display());
    println!("ca:       {}", cert::paths().ca_cert.display());
    println!("domains:  {domains:?}");
    Ok(())
}
