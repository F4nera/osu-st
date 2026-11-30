use std::fs;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};

use crate::paths;
use crate::process;
use crate::profile::{Profile, Service};

pub const CA_NAME: &str = "osu!ST Local CA";

#[derive(Clone, Debug)]
pub struct CertPaths {
    pub ca_cert: PathBuf,
    pub ca_key: PathBuf,
    pub leaf_cert: PathBuf,
    pub leaf_key: PathBuf,
    pub leaf_domains: PathBuf,
}

pub fn paths() -> CertPaths {
    let dir = paths::certs_dir();
    CertPaths {
        ca_cert: dir.join("ca.pem"),
        ca_key: dir.join("ca.key"),
        leaf_cert: dir.join("gateway.pem"),
        leaf_key: dir.join("gateway.key"),
        leaf_domains: dir.join("domains.json"),
    }
}

/// All hostnames that need to be covered by the gateway certificate.
pub fn domains_for_profiles(profiles: &[&Profile]) -> Vec<String> {
    let mut domains: Vec<String> = profiles
        .iter()
        .flat_map(|profile| profile.hosts())
        .map(|host| host.to_ascii_lowercase())
        .collect();
    domains.sort();
    domains.dedup();
    domains
}

pub fn ensure_ca() -> Result<()> {
    paths::ensure_dirs()?;
    let paths = paths();
    if paths.ca_cert.is_file() && paths.ca_key.is_file() {
        return Ok(());
    }

    let key = KeyPair::generate().map_err(|e| anyhow!("cannot generate CA key: {e}"))?;
    let mut params = CertificateParams::new(vec!["osu-st.local".to_string()])
        .map_err(|e| anyhow!("cannot build CA params: {e}"))?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, CA_NAME);
    params
        .distinguished_name
        .push(DnType::OrganizationName, "osu!ST");
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let cert = params
        .self_signed(&key)
        .map_err(|e| anyhow!("cannot sign CA certificate: {e}"))?;

    fs::write(&paths.ca_cert, cert.pem())
        .with_context(|| format!("cannot write {}", paths.ca_cert.display()))?;
    fs::write(&paths.ca_key, key.serialize_pem())
        .with_context(|| format!("cannot write {}", paths.ca_key.display()))?;
    Ok(())
}

/// Creates (or reuses) the TLS leaf certificate for the given domains.
///
/// The certificate is regenerated when the domain list changes, for example
/// after adding a profile.
pub fn ensure_leaf(domains: &[String]) -> Result<()> {
    paths::ensure_dirs()?;
    ensure_ca()?;

    let mut domains: Vec<String> = domains
        .iter()
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .collect();
    domains.sort();
    domains.dedup();
    if domains.is_empty() {
        bail!("no domains for certificate");
    }

    let paths = paths();
    let expected = serde_json::to_string(&domains)?;
    if paths.leaf_cert.is_file() && paths.leaf_key.is_file() {
        if let Ok(existing) = fs::read_to_string(&paths.leaf_domains) {
            if existing.trim() == expected {
                return Ok(());
            }
        }
    }

    let ca_key_pem = fs::read_to_string(&paths.ca_key)
        .with_context(|| format!("cannot read {}", paths.ca_key.display()))?;
    let ca_key = KeyPair::from_pem(&ca_key_pem).map_err(|e| anyhow!("cannot load CA key: {e}"))?;
    let mut ca_params = CertificateParams::new(vec!["osu-st.local".to_string()])
        .map_err(|e| anyhow!("cannot rebuild CA params: {e}"))?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, CA_NAME);
    ca_params
        .distinguished_name
        .push(DnType::OrganizationName, "osu!ST");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| anyhow!("cannot restore CA certificate: {e}"))?;

    let mut params = CertificateParams::new(domains.clone())
        .map_err(|e| anyhow!("cannot build certificate params: {e}"))?;
    params.distinguished_name.push(
        DnType::CommonName,
        domains
            .first()
            .cloned()
            .unwrap_or_else(|| "osu-st.local".into()),
    );
    params.is_ca = IsCa::NoCa;
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;

    let key = KeyPair::generate().map_err(|e| anyhow!("cannot generate leaf key: {e}"))?;
    let cert = params
        .signed_by(&key, &ca_cert, &ca_key)
        .map_err(|e| anyhow!("cannot sign gateway certificate: {e}"))?;

    fs::write(&paths.leaf_cert, cert.pem())
        .with_context(|| format!("cannot write {}", paths.leaf_cert.display()))?;
    fs::write(&paths.leaf_key, key.serialize_pem())
        .with_context(|| format!("cannot write {}", paths.leaf_key.display()))?;
    fs::write(&paths.leaf_domains, expected)
        .with_context(|| format!("cannot write {}", paths.leaf_domains.display()))?;
    Ok(())
}

/// Adds the CA to the current user's Windows Root store.
pub fn install_ca() -> Result<()> {
    ensure_ca()?;
    #[cfg(windows)]
    {
        let paths = paths();
        let mut command = Command::new("certutil");
        command.args([
            "-user",
            "-addstore",
            "-f",
            "Root",
            &paths.ca_cert.display().to_string(),
        ]);
        process::hide_console(&mut command);
        let output = command.output().context("cannot run certutil")?;
        if !output.status.success() {
            bail!(
                "certutil failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        bail!("certificate installation is only implemented on Windows")
    }
}

pub fn ca_installed() -> bool {
    #[cfg(windows)]
    {
        let ca = paths().ca_cert;
        if !ca.is_file() {
            return false;
        }
        // Look for the exact certificate in the store, even if an older CA
        // with the same display name is still installed.
        let script = r"$ErrorActionPreference='Stop'
$pem = [IO.File]::ReadAllText($env:OSU_ST_CA)
$match = [regex]::Match($pem, '-----BEGIN CERTIFICATE-----([^-]+)-----END CERTIFICATE-----')
$raw = [Convert]::FromBase64String($match.Groups[1].Value)
$thumb = [Security.Cryptography.X509Certificates.X509Certificate2]::new($raw).Thumbprint
if ((Test-Path -LiteralPath Cert:\LocalMachine\Root\$thumb) -or
    (Test-Path -LiteralPath Cert:\CurrentUser\Root\$thumb)) { exit 0 }
exit 1";
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("OSU_ST_CA", ca);
        process::hide_console(&mut command);
        command.output().is_ok_and(|out| out.status.success())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn uninstall_ca() -> Result<()> {
    #[cfg(windows)]
    {
        let mut command = Command::new("certutil");
        command.args(["-user", "-delstore", "Root", CA_NAME]);
        process::hide_console(&mut command);
        let output = command.output().context("cannot run certutil")?;
        if !output.status.success() {
            bail!(
                "certutil failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        anyhow::ensure!(
            !ca_installed(),
            "a copy of the CA remains in the machine Root store"
        );
        Ok(())
    }
    #[cfg(not(windows))]
    {
        bail!("certificate removal is only implemented on Windows")
    }
}

pub fn gateway_files_exist() -> bool {
    let paths = paths();
    paths.leaf_cert.is_file() && paths.leaf_key.is_file()
}

/// Helper for tests and the manager: the certificate SAN list.
pub fn expected_domains(profiles: &[&Profile]) -> Vec<String> {
    let mut domains = Vec::new();
    for profile in profiles {
        for service in Service::ALL {
            domains.push(profile.server.host_for(service));
        }
    }
    domains
}
