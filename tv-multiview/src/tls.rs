use axum::Router;
use hyper::server::conn::http1;
use hyper_util::{
    rt::TokioIo,
    server::graceful::GracefulShutdown,
    service::TowerToHyperService,
};
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig,
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

#[derive(Debug, Error)]
pub enum TlsError {
    #[error("failed to read TLS certificate {path}: {source}")]
    ReadCert {
        path: PathBuf,
        source: rustls::pki_types::pem::Error,
    },
    #[error("TLS certificate file {path} contains no certificates")]
    EmptyCertChain { path: PathBuf },
    #[error("failed to read TLS private key {path}: {source}")]
    ReadKey {
        path: PathBuf,
        source: rustls::pki_types::pem::Error,
    },
    #[error("invalid TLS server configuration: {0}")]
    Rustls(#[from] rustls::Error),
}

pub fn load_server_config(
    cert_path: &Path,
    key_path: &Path,
) -> Result<Arc<ServerConfig>, TlsError> {
    let cert_iter = CertificateDer::pem_file_iter(cert_path).map_err(|source| TlsError::ReadCert {
        path: cert_path.to_path_buf(),
        source,
    })?;
    let mut certs = Vec::new();
    for cert in cert_iter {
        certs.push(cert.map_err(|source| TlsError::ReadCert {
            path: cert_path.to_path_buf(),
            source,
        })?);
    }
    if certs.is_empty() {
        return Err(TlsError::EmptyCertChain {
            path: cert_path.to_path_buf(),
        });
    }

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|source| TlsError::ReadKey {
        path: key_path.to_path_buf(),
        source,
    })?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

pub async fn serve_tls<F>(
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    app: Router,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()>,
{
    let acceptor = TlsAcceptor::from(tls_config);
    let graceful = GracefulShutdown::new();
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let (stream, peer_addr) = tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    warn!(event = "tls_accept_error", error = %error);
                    continue;
                }
            }
        };

        let acceptor = acceptor.clone();
        let service = TowerToHyperService::new(app.clone());
        let watcher = graceful.watcher();

        tokio::spawn(async move {
            let tls_stream = match acceptor.accept(stream).await {
                Ok(stream) => stream,
                Err(error) => {
                    debug!(
                        event = "tls_handshake_failed",
                        peer = %peer_addr,
                        error = %error,
                    );
                    return;
                }
            };

            let io = TokioIo::new(tls_stream);
            let conn = http1::Builder::new().serve_connection(io, service);
            let conn = watcher.watch(conn);
            if let Err(error) = conn.await {
                debug!(
                    event = "tls_connection_error",
                    peer = %peer_addr,
                    error = %error,
                );
            }
        });
    }

    tokio::select! {
        _ = graceful.shutdown() => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
            warn!(event = "tls_shutdown_timeout");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        coordinator,
        domain::{Host, ProtocolState},
        http, observability,
        protocol::ProtocolTiming,
    };
    use rustls::{
        pki_types::ServerName,
        ClientConfig, RootCertStore,
    };
    use std::fs;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };
    use tokio_rustls::TlsConnector;

    fn write_test_cert_and_key(dir: &Path) -> (PathBuf, PathBuf, CertificateDer<'static>) {
        let certified = rcgen::generate_simple_self_signed([
            "127.0.0.1".to_string(),
            "localhost".to_string(),
        ])
        .unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        fs::write(&cert_path, certified.cert.pem()).unwrap();
        fs::write(&key_path, certified.key_pair.serialize_pem()).unwrap();
        (cert_path, key_path, certified.cert.der().to_owned())
    }

    fn test_app(token: &str) -> (Router, tokio::task::JoinHandle<()>) {
        let (coordinator, _effects, task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 8),
            ProtocolTiming {
                command_ms: 1_000,
                observation_ms: 1_000,
                grant_ms: 1_000,
                wake_ms: 1_000,
                lease_ms: 5_000,
                signal_poll_ms: 1_000,
            },
            16,
            8,
        );
        let router = http::router(
            coordinator,
            token.to_string(),
            5_000,
            observability::RuntimeMetrics::default(),
        );
        (router, task)
    }

    #[tokio::test]
    async fn tls_listener_rejects_plaintext_http_and_serves_https() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tv-multiview-tls-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let (cert_path, key_path, cert_der) = write_test_cert_and_key(&temp_dir);
        let server_config = load_server_config(&cert_path, &key_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let token = "test-inert-token";
        let (app, coordinator_task) = test_app(token);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            serve_tls(listener, server_config, app, async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
        });

        // 1. Plaintext HTTP request with valid bearer token must NOT return HTTP/1.1 200 OK.
        let mut raw = TcpStream::connect(addr).await.unwrap();
        let raw_req = format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\r\n",
            addr.port()
        );
        raw.write_all(raw_req.as_bytes()).await.unwrap();
        let mut raw_resp = Vec::new();
        let _ = raw.read_to_end(&mut raw_resp).await;
        assert!(
            !String::from_utf8_lossy(&raw_resp).starts_with("HTTP/1.1 200 OK"),
            "plaintext HTTP unexpectedly succeeded: {:?}",
            String::from_utf8_lossy(&raw_resp)
        );

        // 2. TLS request with trusted controller certificate and valid bearer token succeeds.
        let mut roots = RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_config));

        let tcp = TcpStream::connect(addr).await.unwrap();
        let server_name = ServerName::try_from("127.0.0.1").unwrap();
        let mut tls_stream = connector.connect(server_name, tcp).await.unwrap();
        tls_stream.write_all(raw_req.as_bytes()).await.unwrap();
        let mut tls_resp = Vec::new();
        tls_stream.read_to_end(&mut tls_resp).await.unwrap();
        let tls_resp_str = String::from_utf8_lossy(&tls_resp);
        assert!(
            tls_resp_str.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK over TLS, got: {tls_resp_str}"
        );

        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        coordinator_task.abort();
        let _ = fs::remove_dir_all(&temp_dir);
    }
}
