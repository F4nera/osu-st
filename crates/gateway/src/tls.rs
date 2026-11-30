//! HTTPS support.
//!
//! Modern osu!stable talks to bancho over **HTTPS** on port 443 and treats the
//! `-devserver` value as a domain: it builds `https://c4.<domain>`,
//! `https://osu.<domain>`, `https://a.<domain>` and so on. A plain HTTP server
//! on 127.0.0.1:8080 is therefore never contacted at all.
//!
//! To make the client work locally we serve TLS with a self-signed CA that has
//! to be imported into the Windows trusted root store once (see README).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use axum::Router;
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, IsCa, KeyPair};

/// Subdomains osu!stable prepends to the configured domain.
pub const SUBDOMAINS: [&str; 9] = ["c", "ce", "c4", "osu", "b", "api", "a", "assets", "notify"];

pub struct TlsFiles {
    /// Leaf certificate followed by the CA certificate (PEM chain).
    pub cert: PathBuf,
    pub key: PathBuf,
    /// CA certificate alone — this is what gets imported as a trusted root.
    pub ca: PathBuf,
}

/// Keeps one stable CA and issues a leaf certificate for every local profile.
pub fn ensure_cert_for_domains(dir: &Path, domains: &[String]) -> Result<TlsFiles> {
    let domains: Vec<String> = domains
        .iter()
        .map(|domain| domain.trim().to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect();
    let domains = if domains.is_empty() {
        vec!["osu.local".to_string()]
    } else {
        domains
    };
    let files = TlsFiles {
        cert: dir.join("server.crt"),
        key: dir.join("server.key"),
        ca: dir.join("ca.crt"),
    };
    let ca_key_path = dir.join("ca.key");
    let stamp = dir.join("domain.txt");

    let current = std::fs::read_to_string(&stamp).unwrap_or_default();
    let stamp_value = domains.join("\n");
    if current.trim() == stamp_value
        && files.cert.is_file()
        && files.key.is_file()
        && files.ca.is_file()
        && ca_key_path.is_file()
    {
        return Ok(files);
    }

    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;

    let mut ca_params = CertificateParams::default();
    let mut ca_name = DistinguishedName::new();
    ca_name.push(rcgen::DnType::CommonName, "osu-direct-gateway CA");
    ca_params.distinguished_name = ca_name;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);

    let (ca_pem, ca_key_pem) = if files.ca.is_file() && ca_key_path.is_file() {
        let ca_pem = std::fs::read_to_string(&files.ca)?;
        let ca_key_pem = std::fs::read_to_string(&ca_key_path)?;
        (ca_pem, ca_key_pem)
    } else {
        let ca_key = KeyPair::generate().context("failed to generate CA key")?;
        let ca_key_pem = ca_key.serialize_pem();
        let ca = rcgen::CertifiedIssuer::self_signed(ca_params, ca_key)
            .context("failed to self-sign CA")?;
        let ca_pem = ca.pem();
        (ca_pem, ca_key_pem)
    };
    let ca_key = KeyPair::from_pem(&ca_key_pem).context("failed to load CA key")?;
    let ca = rcgen::Issuer::from_ca_cert_pem(&ca_pem, ca_key).context("failed to load local CA")?;

    let mut names = Vec::new();
    for domain in &domains {
        names.push(domain.to_string());
        names.push(format!("*.{domain}"));
        for sub in SUBDOMAINS {
            names.push(format!("{sub}.{domain}"));
        }
    }
    let mut leaf_params =
        CertificateParams::new(names).context("failed to build certificate names")?;
    let mut leaf_name = DistinguishedName::new();
    leaf_name.push(rcgen::DnType::CommonName, &domains[0]);
    leaf_params.distinguished_name = leaf_name;

    let leaf_key = KeyPair::generate().context("failed to generate server key")?;
    let leaf = leaf_params
        .signed_by(&leaf_key, &ca)
        .context("failed to sign server certificate")?;

    std::fs::write(&files.ca, &ca_pem)?;
    std::fs::write(&ca_key_path, ca_key_pem)?;
    std::fs::write(&files.cert, format!("{}{}", leaf.pem(), ca_pem))?;
    std::fs::write(&files.key, leaf_key.serialize_pem())?;
    std::fs::write(&stamp, &stamp_value)?;

    tracing::info!(
        "generated TLS certificate for {} in {}",
        domains.join(", "),
        dir.display()
    );
    Ok(files)
}

/// Serves the same router over HTTPS.
pub async fn serve(addr: SocketAddr, app: Router, files: &TlsFiles) -> Result<()> {
    let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&files.cert, &files.key)
        .await
        .context("failed to load TLS certificate")?;

    axum_server::bind_rustls(addr, config)
        .serve(app.into_make_service())
        .await
        .context("https server error")?;
    Ok(())
}
