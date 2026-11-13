use futures::{Stream, StreamExt};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    task::{JoinHandle, spawn_local},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use webrtc_dtls::{
    config::{ClientAuthType::RequireAnyClientCert, Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
    listener::listen,
};
use webrtc_util::{Conn, Error, conn::Listener};

use crate::crypto;

#[derive(Error, Debug)]
pub enum ListenerCreationError {
    #[error(transparent)]
    WebrtcUtil(#[from] webrtc_util::Error),
    #[error(transparent)]
    WebrtcDtls(#[from] webrtc_dtls::Error),
}

type ArcConn = Arc<dyn Conn + Send + Sync>;
const LISTENER_SEND_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) enum ListenEvent {
    Msg {
        event: ProtoEvent,
        addr: SocketAddr,
        connection_id: u64,
    },
    Accept {
        addr: SocketAddr,
        fingerprint: String,
        connection_id: u64,
    },
    Rejected {
        fingerprint: String,
    },
    Disconnected {
        addr: SocketAddr,
        connection_id: u64,
    },
}

pub(crate) struct LanMouseListener {
    listen_rx: Receiver<ListenEvent>,
    listen_tx: Sender<ListenEvent>,
    listen_task: JoinHandle<()>,
    shutdown: CancellationToken,
    conns: Rc<RefCell<HashMap<SocketAddr, IncomingConnection>>>,
    request_port_change: Sender<u16>,
    port_changed: Receiver<Result<u16, ListenerCreationError>>,
}

struct IncomingConnection {
    id: u64,
    conn: ArcConn,
    fingerprint: String,
    reader: JoinHandle<()>,
    cancellation: CancellationToken,
}

impl Drop for IncomingConnection {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.reader.abort();
    }
}

impl IncomingConnection {
    async fn close(mut self) {
        self.cancellation.cancel();
        self.reader.abort();
        let _ = (&mut self.reader).await;
        match timeout(LISTENER_SEND_TIMEOUT, self.conn.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Incoming DTLS close failed"),
            Err(_) => tracing::warn!("Incoming DTLS close timed out"),
        }
    }
}

type VerifyPeerCertificateFn = Arc<
    dyn (Fn(&[Vec<u8>], &[CertificateDer<'static>]) -> Result<(), webrtc_dtls::Error>)
        + Send
        + Sync,
>;

impl LanMouseListener {
    pub(crate) async fn new(
        port: u16,
        cert: Certificate,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    ) -> Result<Self, ListenerCreationError> {
        let (listen_tx, listen_rx) = channel();
        let (request_port_change, mut request_port_change_rx) = channel();
        let (port_changed_tx, port_changed) = channel();
        let connection_attempts: Arc<Mutex<VecDeque<String>>> = Default::default();

        let authorized = authorized_keys.clone();
        let verify_peer_certificate: Option<VerifyPeerCertificateFn> = {
            let connection_attempts = connection_attempts.clone();
            Some(Arc::new(
                move |certs: &[Vec<u8>], _chains: &[CertificateDer<'static>]| {
                    assert!(certs.len() == 1);
                    let fingerprints = certs
                        .iter()
                        .map(|c| crypto::generate_fingerprint(c))
                        .collect::<Vec<_>>();
                    if authorized
                        .read()
                        .expect("lock")
                        .contains_key(&fingerprints[0])
                    {
                        Ok(())
                    } else {
                        let fingerprint = fingerprints.into_iter().next().expect("fingerprint");
                        connection_attempts
                            .lock()
                            .expect("lock")
                            .push_back(fingerprint);
                        Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
                    }
                },
            ))
        };
        let cfg = Config {
            certificates: vec![cert.clone()],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: RequireAnyClientCert,
            verify_peer_certificate,
            ..Default::default()
        };

        let listen_addr = SocketAddr::new("0.0.0.0".parse().expect("invalid ip"), port);
        let mut listener = listen(listen_addr, cfg.clone()).await?;

        let conns = Rc::new(RefCell::new(
            HashMap::<SocketAddr, IncomingConnection>::new(),
        ));

        let conns_clone = conns.clone();
        let shutdown = CancellationToken::new();
        let listen_task: JoinHandle<()> = {
            let listen_tx = listen_tx.clone();
            let connection_attempts = connection_attempts.clone();
            let shutdown = shutdown.clone();
            spawn_local(async move {
                let mut next_connection_id = 0_u64;
                loop {
                    let sleep = tokio::time::sleep(Duration::from_secs(2));
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        /* workaround for https://github.com/webrtc-rs/webrtc/issues/614 */
                        _ = sleep => continue,
                        c = listener.accept() => match c {
                            Ok((conn, addr)) => {
                                log::info!("dtls client connected, ip: {addr}");
                                let dtls_conn: &DTLSConn = conn.as_any().downcast_ref().expect("dtls conn");
                                let certs = dtls_conn.connection_state().await.peer_certificates;
                                let cert = certs.first().expect("cert");
                                let fingerprint = crypto::generate_fingerprint(cert);
                                next_connection_id = next_connection_id.checked_add(1).expect("connection identity exhausted");
                                let connection_id = next_connection_id;
                                let cancellation = CancellationToken::new();
                                let reader = spawn_local(read_loop(addr, connection_id, conn.clone(), listen_tx.clone(), cancellation.clone()));
                                let previous = conns_clone.borrow_mut().insert(addr, IncomingConnection {
                                    id: connection_id,
                                    conn,
                                    fingerprint: fingerprint.clone(),
                                    reader,
                                    cancellation,
                                });
                                if listen_tx.send(ListenEvent::Accept { addr, fingerprint, connection_id }).is_err() {
                                    break;
                                }
                                if let Some(previous) = previous {
                                    previous.close().await;
                                }
                            },
                            Err(e) => {
                                if let Error::Std(ref e) = e {
                                    if let Some(e) = e.0.downcast_ref::<webrtc_dtls::Error>() {
                                        match e {
                                            webrtc_dtls::Error::ErrVerifyDataMismatch => {
                                                if let Some(fingerprint) = connection_attempts.lock().expect("lock").pop_front() {
                                                    listen_tx.send(ListenEvent::Rejected { fingerprint }).expect("channel closed");
                                                }
                                            }
                                            _ => log::warn!("accept: {e}"),
                                        }
                                    } else {
                                        log::warn!("accept: {e:?}");
                                    }
                                } else {
                                    log::warn!("accept: {e:?}");
                                }
                            }
                        },
                        port = request_port_change_rx.recv() => {
                            let Some(port) = port else { break; };
                            let listen_addr = SocketAddr::new("0.0.0.0".parse().expect("invalid ip"), port);
                            match listen(listen_addr, cfg.clone()).await {
                                Ok(new_listener) => {
                                    let _ = timeout(LISTENER_SEND_TIMEOUT, listener.close()).await;
                                    listener = new_listener;
                                    port_changed_tx.send(Ok(port)).expect("channel closed");
                                }
                                Err(e) => {
                                    log::warn!("unable to change port: {e}");
                                    port_changed_tx.send(Err(e.into())).expect("channel closed");
                                }
                            };
                        },
                    };
                }
                let connections = std::mem::take(&mut *conns_clone.borrow_mut());
                for (_, connection) in connections {
                    connection.close().await;
                }
                match timeout(LISTENER_SEND_TIMEOUT, listener.close()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "DTLS listener close failed"),
                    Err(_) => tracing::warn!("DTLS listener close timed out"),
                }
            })
        };

        Ok(Self {
            conns,
            listen_rx,
            listen_tx,
            listen_task,
            shutdown,
            port_changed,
            request_port_change,
        })
    }

    pub(crate) fn request_port_change(&mut self, port: u16) {
        self.request_port_change.send(port).expect("channel closed");
    }

    pub(crate) async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
        self.port_changed.recv().await.expect("channel closed")
    }

    pub(crate) async fn terminate(&mut self) {
        self.shutdown.cancel();
        let _ = (&mut self.listen_task).await;
        let conns = std::mem::take(&mut *self.conns.borrow_mut());
        for (_, conn) in conns {
            conn.close().await;
        }
        self.listen_tx.close();
    }

    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) -> bool {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let conn = self
            .conns
            .borrow()
            .get(&addr)
            .map(|connection| (connection.id, connection.conn.clone()));
        if let Some((connection_id, conn)) = conn {
            match timeout(LISTENER_SEND_TIMEOUT, conn.send(&buf[..len])).await {
                Ok(Ok(_)) => return true,
                Ok(Err(error)) => log::warn!("reply to {addr} failed: {error}"),
                Err(_) => log::warn!("reply to {addr} timed out"),
            }
            self.disconnect(addr, connection_id).await;
        }
        false
    }

    pub(crate) async fn disconnect(&self, addr: SocketAddr, connection_id: u64) {
        let connection = {
            let mut conns = self.conns.borrow_mut();
            if conns
                .get(&addr)
                .is_none_or(|connection| connection.id != connection_id)
            {
                return;
            }
            conns.remove(&addr)
        };
        if let Some(connection) = connection {
            let connection_id = connection.id;
            connection.close().await;
            // Explicit removal must still publish the lifecycle event. It is
            // accepted only while no replacement occupies this address.
            let _ = self.listen_tx.send(ListenEvent::Disconnected {
                addr,
                connection_id,
            });
        }
    }

    pub(crate) async fn broadcast(&self, event: ProtoEvent) {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let conns = self
            .conns
            .borrow()
            .iter()
            .map(|(&addr, connection)| (addr, connection.id, connection.conn.clone()))
            .collect::<Vec<_>>();
        for (addr, connection_id, conn) in conns {
            match timeout(LISTENER_SEND_TIMEOUT, conn.send(&buf[..len])).await {
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => log::warn!("readiness broadcast failed: {error}"),
                Err(_) => log::warn!("readiness broadcast timed out"),
            }
            self.disconnect(addr, connection_id).await;
        }
    }

    pub(crate) async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String> {
        self.conns
            .borrow()
            .get(&addr)
            .map(|connection| connection.fingerprint.clone())
    }

    pub(crate) fn is_current(&self, addr: SocketAddr, connection_id: u64) -> bool {
        self.conns
            .borrow()
            .get(&addr)
            .is_some_and(|connection| connection.id == connection_id)
    }
}

impl Stream for LanMouseListener {
    type Item = ListenEvent;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        loop {
            let event = std::task::ready!(self.listen_rx.poll_next_unpin(cx));
            let Some(event) = event else {
                return std::task::Poll::Ready(None);
            };
            match &event {
                ListenEvent::Msg {
                    addr,
                    connection_id,
                    ..
                }
                | ListenEvent::Accept {
                    addr,
                    connection_id,
                    ..
                } => {
                    if !self.is_current(*addr, *connection_id) {
                        continue;
                    }
                }
                ListenEvent::Disconnected {
                    addr,
                    connection_id,
                } => {
                    if self
                        .conns
                        .borrow()
                        .get(addr)
                        .is_some_and(|connection| connection.id != *connection_id)
                    {
                        continue;
                    }
                    let connection = self.conns.borrow_mut().remove(addr);
                    if let Some(connection) = connection {
                        spawn_local(connection.close());
                    }
                }
                ListenEvent::Rejected { .. } => {}
            }
            return std::task::Poll::Ready(Some(event));
        }
    }
}

impl Drop for LanMouseListener {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for connection in self.conns.borrow().values() {
            connection.cancellation.cancel();
            connection.reader.abort();
        }
    }
}

async fn read_loop(
    addr: SocketAddr,
    connection_id: u64,
    conn: ArcConn,
    dtls_tx: Sender<ListenEvent>,
    cancellation: CancellationToken,
) {
    let mut b = [0u8; MAX_EVENT_SIZE];

    loop {
        let received = tokio::select! {
            _ = cancellation.cancelled() => return,
            received = conn.recv(&mut b) => received,
        };
        let Ok(length) = received else {
            break;
        };
        match ProtoEvent::try_from(&b[..length]) {
            Ok(event) => {
                if dtls_tx
                    .send(ListenEvent::Msg {
                        event,
                        addr,
                        connection_id,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(e) => {
                // Skip the malformed/unknown datagram and keep
                // listening. Each DTLS recv returns one full
                // datagram, so a parse error here can't desync a
                // stream; the next call gets a fresh, framed
                // message. This makes the protocol forward-
                // compatible: a peer running a newer Lan Mouse
                // version can introduce additional event types
                // and old peers will simply ignore them rather
                // than dropping the connection.
                log::debug!("ignoring undecodable event from {addr}: {e}");
            }
        }
    }
    log::info!("dtls client disconnected {addr:?}");
    let _ = dtls_tx.send(ListenEvent::Disconnected {
        addr,
        connection_id,
    });
}
