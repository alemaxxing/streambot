use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

/// PEM trust anchor for a private RTMPS server. Unset means the public roots only.
/// Certificate verification is never turned off.
const CA_ENV: &str = "STREAMBOT_TLS_CA";

fn config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG.get_or_init(build_config).clone()
}

fn build_config() -> Result<Arc<ClientConfig>, String> {
    // ring has no post-quantum suites; rustls marks that provider deprecated.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra_ca_path() {
        add_pem_roots(&mut roots, &path)?;
    }
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("tls: {err}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn extra_ca_path() -> Option<PathBuf> {
    let raw = std::env::var_os(CA_ENV)?;
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn add_pem_roots(roots: &mut RootCertStore, path: &Path) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let mut cursor = Cursor::new(bytes);
    let certs = rustls_pemfile::certs(&mut cursor)
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|err| format!("parse {}: {err}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("{} has no certificates", path.display()));
    }
    for cert in certs {
        roots
            .add(cert)
            .map_err(|err| format!("trust {}: {err}", path.display()))?;
    }
    Ok(())
}

pub(crate) async fn connect(host: &str, tcp: TcpStream) -> Result<TlsStream<TcpStream>, String> {
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| "bad tls server name".to_string())?;
    match tokio::time::timeout(
        crate::timeouts::TLS,
        TlsConnector::from(config()?).connect(name, tcp),
    )
    .await
    {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) => Err(format!("tls handshake: {err}")),
        Err(_) => Err("tls handshake timed out".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_ca_file_is_an_error() {
        let mut roots = RootCertStore::empty();
        let err = add_pem_roots(&mut roots, Path::new("/no/such/streambot-ca.pem")).unwrap_err();
        assert!(err.contains("streambot-ca.pem"), "{err}");
    }
}
