use axum::Router;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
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
    time::Duration,
};
use thiserror::Error;
use tokio::{net::TcpListener, sync::Semaphore};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 64;
const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy)]
struct TlsServerLimits {
    max_connections: usize,
    handshake_timeout: Duration,
    header_read_timeout: Duration,
}

impl Default for TlsServerLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
            handshake_timeout: DEFAULT_TLS_HANDSHAKE_TIMEOUT,
            header_read_timeout: DEFAULT_HTTP_HEADER_READ_TIMEOUT,
        }
    }
}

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
    let cert_iter =
        CertificateDer::pem_file_iter(cert_path).map_err(|source| TlsError::ReadCert {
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
    serve_tls_with_limits(
        listener,
        tls_config,
        app,
        shutdown,
        TlsServerLimits::default(),
    )
    .await
}

async fn serve_tls_with_limits<F>(
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    app: Router,
    shutdown: F,
    limits: TlsServerLimits,
) -> std::io::Result<()>
where
    F: Future<Output = ()>,
{
    let acceptor = TlsAcceptor::from(tls_config);
    let graceful = GracefulShutdown::new();
    let connection_limit = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let permit = tokio::select! {
            _ = &mut shutdown => break,
            permit = Arc::clone(&connection_limit).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            }
        };

        let (stream, peer_addr) = tokio::select! {
            _ = &mut shutdown => {
                drop(permit);
                break;
            }
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    drop(permit);
                    warn!(event = "tls_accept_error", error = %error);
                    continue;
                }
            }
        };

        let acceptor = acceptor.clone();
        let service = TowerToHyperService::new(app.clone());
        let watcher = graceful.watcher();

        tokio::spawn(async move {
            let _permit = permit;
            let tls_stream =
                match tokio::time::timeout(limits.handshake_timeout, acceptor.accept(stream)).await
                {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => {
                        debug!(
                            event = "tls_handshake_failed",
                            peer = %peer_addr,
                            error = %error,
                        );
                        return;
                    }
                    Err(_) => {
                        debug!(
                            event = "tls_handshake_timeout",
                            peer = %peer_addr,
                        );
                        return;
                    }
                };

            let io = TokioIo::new(tls_stream);
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.header_read_timeout)
                .serve_connection(io, service);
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
        _ = tokio::time::sleep(Duration::from_secs(5)) => {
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
    use rustls::{pki_types::ServerName, ClientConfig, RootCertStore};
    use std::{
        fs,
        net::SocketAddr,
        sync::atomic::{AtomicU64, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };
    use tokio_rustls::TlsConnector;

    static NEXT_TEST_DIR_ID: AtomicU64 = AtomicU64::new(0);

    fn unique_test_dir(prefix: &str) -> PathBuf {
        let id = NEXT_TEST_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_test_cert_and_key(dir: &Path) -> (PathBuf, PathBuf, CertificateDer<'static>) {
        let certified =
            rcgen::generate_simple_self_signed(["127.0.0.1".to_string(), "localhost".to_string()])
                .unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        fs::write(&cert_path, certified.cert.pem()).unwrap();
        fs::write(&key_path, certified.key_pair.serialize_pem()).unwrap();
        (cert_path, key_path, certified.cert.der().to_owned())
    }

    fn test_tls_connector(cert_der: CertificateDer<'static>) -> TlsConnector {
        let mut roots = RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        TlsConnector::from(Arc::new(client_config))
    }

    async fn https_status_request(
        connector: &TlsConnector,
        addr: SocketAddr,
        token: &str,
    ) -> String {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let server_name = ServerName::try_from("127.0.0.1").unwrap();
        let mut tls_stream = connector.connect(server_name, tcp).await.unwrap();
        let req = format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\r\n",
            addr.port()
        );
        tls_stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        tls_stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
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
        let temp_dir = unique_test_dir("tv-multiview-tls-test");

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
        let connector = test_tls_connector(cert_der);
        let tls_resp_str = https_status_request(&connector, addr, token).await;
        assert!(
            tls_resp_str.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK over TLS, got: {tls_resp_str}"
        );

        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        coordinator_task.abort();
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn tls_listener_times_out_stalled_handshake_and_releases_permit() {
        let temp_dir = unique_test_dir("tv-multiview-tls-handshake-timeout");
        let (cert_path, key_path, cert_der) = write_test_cert_and_key(&temp_dir);
        let server_config = load_server_config(&cert_path, &key_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let token = "test-inert-token";
        let (app, coordinator_task) = test_app(token);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let limits = TlsServerLimits {
            max_connections: 1,
            handshake_timeout: Duration::from_millis(100),
            header_read_timeout: Duration::from_secs(1),
        };
        let server_task = tokio::spawn(async move {
            serve_tls_with_limits(
                listener,
                server_config,
                app,
                async {
                    let _ = shutdown_rx.await;
                },
                limits,
            )
            .await
            .unwrap();
        });

        // Open a TCP connection and stall without sending a TLS ClientHello.
        let mut stalled = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 16];
        let read_result = tokio::time::timeout(Duration::from_secs(2), stalled.read(&mut buf))
            .await
            .expect("stalled handshake was not closed by server within timeout");
        assert!(
            matches!(read_result, Ok(0) | Err(_)),
            "expected stalled connection to close, got {read_result:?}"
        );

        // Permit must have been released so a subsequent valid HTTPS client succeeds.
        let connector = test_tls_connector(cert_der);
        let resp = https_status_request(&connector, addr, token).await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK after stalled handshake cleanup, got: {resp}"
        );

        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        coordinator_task.abort();
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn tls_listener_times_out_stalled_http_headers() {
        let temp_dir = unique_test_dir("tv-multiview-tls-header-timeout");
        let (cert_path, key_path, cert_der) = write_test_cert_and_key(&temp_dir);
        let server_config = load_server_config(&cert_path, &key_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let token = "test-inert-token";
        let (app, coordinator_task) = test_app(token);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let limits = TlsServerLimits {
            max_connections: 1,
            handshake_timeout: Duration::from_secs(1),
            header_read_timeout: Duration::from_millis(100),
        };
        let server_task = tokio::spawn(async move {
            serve_tls_with_limits(
                listener,
                server_config,
                app,
                async {
                    let _ = shutdown_rx.await;
                },
                limits,
            )
            .await
            .unwrap();
        });

        let connector = test_tls_connector(cert_der);
        let tcp = TcpStream::connect(addr).await.unwrap();
        let server_name = ServerName::try_from("127.0.0.1").unwrap();
        let mut tls_stream = connector.connect(server_name, tcp).await.unwrap();
        // Send incomplete HTTP/1 headers and stall.
        tls_stream
            .write_all(b"GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let read_result = tokio::time::timeout(Duration::from_secs(2), tls_stream.read(&mut buf))
            .await
            .expect("stalled HTTP header connection was not closed within timeout");
        assert!(
            matches!(read_result, Ok(0) | Err(_)),
            "expected stalled header connection to close, got {read_result:?}"
        );

        let resp = https_status_request(&connector, addr, token).await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK after header timeout cleanup, got: {resp}"
        );

        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        coordinator_task.abort();
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn tls_listener_enforces_concurrency_cap() {
        let temp_dir = unique_test_dir("tv-multiview-tls-concurrency-cap");
        let (cert_path, key_path, cert_der) = write_test_cert_and_key(&temp_dir);
        let server_config = load_server_config(&cert_path, &key_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let token = "test-inert-token";
        let (app, coordinator_task) = test_app(token);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let limits = TlsServerLimits {
            max_connections: 1,
            handshake_timeout: Duration::from_secs(5),
            header_read_timeout: Duration::from_secs(5),
        };
        let server_task = tokio::spawn(async move {
            serve_tls_with_limits(
                listener,
                server_config,
                app,
                async {
                    let _ = shutdown_rx.await;
                },
                limits,
            )
            .await
            .unwrap();
        });

        // Hold the sole connection permit open with a stalled TCP client.
        let stalled = TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // A second client cannot complete its request while the concurrency cap is saturated.
        let connector = test_tls_connector(cert_der);
        let mut second_client =
            tokio::spawn(async move { https_status_request(&connector, addr, token).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut second_client)
                .await
                .is_err(),
            "second client completed despite concurrency cap of 1 being saturated"
        );

        // Closing the first client releases the permit and unblocks the second client.
        drop(stalled);
        let resp = tokio::time::timeout(Duration::from_secs(2), second_client)
            .await
            .expect("second client did not unblock after permit release")
            .unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK after permit release, got: {resp}"
        );

        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        coordinator_task.abort();
        let _ = fs::remove_dir_all(&temp_dir);
    }
}
