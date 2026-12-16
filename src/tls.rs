use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

/// Client trust for RTMPS. Certificate verification stays on.
#[derive(Clone)]
pub struct Tls {
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tls")
    }
}

impl Tls {
    /// Public roots, plus `ca` when it is set.
    ///
    /// A missing file, an empty file, or a certificate that cannot be added
    /// fails here. The error names `STREAMBOT_TLS_CA`.
    pub fn build(ca: Option<&Path>) -> Result<Self, Error> {
        // ring has no post-quantum suites; rustls marks that provider deprecated.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(path) = ca {
            add_pem_roots(&mut roots, path).map_err(|err| Error::Ca {
                path: path.to_path_buf(),
                reason: err.to_string(),
            })?;
        }
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| Error::Setup(err.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            config: Arc::new(config),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("tls: {0}")]
    Setup(String),
    #[error("bad STREAMBOT_TLS_CA {path}: {reason}")]
    Ca { path: PathBuf, reason: String },
    #[error("bad tls server name")]
    BadName,
    #[error("tls handshake: {0}")]
    Handshake(std::io::Error),
    #[error("tls handshake timed out")]
    Timeout,
    #[error("read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} has no certificates")]
    Empty { path: PathBuf },
    #[error("trust {path}: {reason}")]
    Trust { path: PathBuf, reason: String },
}

fn add_pem_roots(roots: &mut RootCertStore, path: &Path) -> Result<(), Error> {
    let bytes = std::fs::read(path).map_err(|source| Error::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut cursor = Cursor::new(bytes);
    let certs = rustls_pemfile::certs(&mut cursor)
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|source| Error::Parse {
            path: path.to_path_buf(),
            source,
        })?;
    if certs.is_empty() {
        return Err(Error::Empty {
            path: path.to_path_buf(),
        });
    }
    for cert in certs {
        roots.add(cert).map_err(|err| Error::Trust {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    }
    Ok(())
}

pub(crate) async fn connect(
    tls: &Tls,
    host: &str,
    tcp: TcpStream,
) -> Result<TlsStream<TcpStream>, Error> {
    let name = ServerName::try_from(host.to_string()).map_err(|_| Error::BadName)?;
    match tokio::time::timeout(
        crate::timeouts::TLS,
        TlsConnector::from(Arc::clone(&tls.config)).connect(name, tcp),
    )
    .await
    {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) => Err(Error::Handshake(err)),
        Err(_) => Err(Error::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_ca_file_is_an_error() {
        let mut roots = RootCertStore::empty();
        let err = add_pem_roots(&mut roots, Path::new("/no/such/streambot-ca.pem")).unwrap_err();
        assert!(err.to_string().contains("streambot-ca.pem"), "{err}");
    }
}
