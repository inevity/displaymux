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
    sync::{mpsc, oneshot},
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
type ConnectionMap = Rc<RefCell<HashMap<SocketAddr, IncomingConnection>>>;
const LISTENER_SEND_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_PENDING_REJECTED_ATTEMPTS: usize = 256;
#[cfg(test)]
pub(crate) const LISTENER_SEND_QUEUE_CAPACITY: usize = 32;
#[cfg(not(test))]
const LISTENER_SEND_QUEUE_CAPACITY: usize = 32;

struct OutboundFrame {
    buf: [u8; MAX_EVENT_SIZE],
    len: usize,
    ack: Option<oneshot::Sender<bool>>,
}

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
    conns: ConnectionMap,
    request_port_change: Sender<u16>,
    port_changed: Receiver<Result<u16, ListenerCreationError>>,
    #[cfg(test)]
    next_test_connection_id: std::cell::Cell<u64>,
}

struct IncomingConnection {
    id: u64,
    conn: ArcConn,
    fingerprint: String,
    tx: mpsc::Sender<OutboundFrame>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    cancellation: CancellationToken,
}

impl Drop for IncomingConnection {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl IncomingConnection {
    fn cancel(&self) {
        self.cancellation.cancel();
        self.reader.abort();
        self.writer.abort();
    }

    async fn close(mut self) {
        self.cancel();
        let _ = (&mut self.reader).await;
        let _ = (&mut self.writer).await;
        match timeout(LISTENER_SEND_TIMEOUT, self.conn.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "Incoming DTLS close failed"),
            Err(_) => tracing::warn!("Incoming DTLS close timed out"),
        }
    }
}

fn register_connection(
    conns: &ConnectionMap,
    listen_tx: &Sender<ListenEvent>,
    addr: SocketAddr,
    connection_id: u64,
    conn: ArcConn,
    fingerprint: String,
) -> bool {
    let cancellation = CancellationToken::new();
    let (tx, rx) = mpsc::channel(LISTENER_SEND_QUEUE_CAPACITY);
    let reader = spawn_local(read_loop(
        addr,
        connection_id,
        conn.clone(),
        conns.clone(),
        listen_tx.clone(),
        cancellation.clone(),
    ));
    let writer = spawn_local(write_loop(
        addr,
        connection_id,
        conn.clone(),
        rx,
        conns.clone(),
        listen_tx.clone(),
        cancellation.clone(),
    ));
    let previous = conns.borrow_mut().insert(
        addr,
        IncomingConnection {
            id: connection_id,
            conn,
            fingerprint: fingerprint.clone(),
            tx,
            reader,
            writer,
            cancellation,
        },
    );
    if let Some(previous) = previous {
        previous.cancellation.cancel();
        spawn_local(previous.close());
    }
    listen_tx
        .send(ListenEvent::Accept {
            addr,
            fingerprint,
            connection_id,
        })
        .is_ok()
}

fn disconnect_connection(
    conns: &ConnectionMap,
    listen_tx: &Sender<ListenEvent>,
    addr: SocketAddr,
    connection_id: u64,
) {
    let connection = {
        let mut conns = conns.borrow_mut();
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
        connection.cancellation.cancel();
        spawn_local(connection.close());
        // Explicit removal must still publish the lifecycle event. It is
        // accepted only while no replacement occupies this address.
        let _ = listen_tx.send(ListenEvent::Disconnected {
            addr,
            connection_id,
        });
    }
}

fn record_rejected_attempt(attempts: &mut VecDeque<String>, fingerprint: String) {
    while attempts.len() >= MAX_PENDING_REJECTED_ATTEMPTS {
        attempts.pop_front();
    }
    attempts.push_back(fingerprint);
}

type VerifyPeerCertificateFn = Arc<
    dyn (Fn(&[Vec<u8>], &[CertificateDer<'static>]) -> Result<(), webrtc_dtls::Error>)
        + Send
        + Sync,
>;

fn verify_peer_certificate(
    certs: &[Vec<u8>],
    authorized: &RwLock<HashMap<String, String>>,
    connection_attempts: &Mutex<VecDeque<String>>,
) -> Result<(), webrtc_dtls::Error> {
    let [cert] = certs else {
        return Err(webrtc_dtls::Error::ErrInvalidCertificate);
    };
    let fingerprint = crypto::generate_fingerprint(cert);
    if authorized.read().expect("lock").contains_key(&fingerprint) {
        Ok(())
    } else {
        record_rejected_attempt(&mut connection_attempts.lock().expect("lock"), fingerprint);
        Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
    }
}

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
                    verify_peer_certificate(certs, &authorized, &connection_attempts)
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
                                let Some(cert) = certs.first() else {
                                    log::warn!("dtls client {addr} missing peer certificate after accept");
                                    spawn_local(async move {
                                        let _ = timeout(LISTENER_SEND_TIMEOUT, conn.close()).await;
                                    });
                                    continue;
                                };
                                let fingerprint = crypto::generate_fingerprint(cert);
                                next_connection_id = next_connection_id.checked_add(1).expect("connection identity exhausted");
                                let connection_id = next_connection_id;
                                if !register_connection(
                                    &conns_clone,
                                    &listen_tx,
                                    addr,
                                    connection_id,
                                    conn,
                                    fingerprint,
                                ) {
                                    break;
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
            #[cfg(test)]
            next_test_connection_id: std::cell::Cell::new(0),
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

    pub(crate) fn reply(&self, addr: SocketAddr, event: ProtoEvent) -> bool {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let result = {
            let conns = self.conns.borrow();
            conns.get(&addr).map(|connection| {
                let frame = OutboundFrame {
                    buf,
                    len,
                    ack: None,
                };
                (connection.id, connection.tx.try_send(frame))
            })
        };
        match result {
            Some((_, Ok(()))) => true,
            Some((connection_id, Err(error))) => {
                log::warn!("reply to {addr} failed: {error}");
                self.disconnect(addr, connection_id);
                false
            }
            None => false,
        }
    }

    pub(crate) fn reply_with_ack(
        &self,
        addr: SocketAddr,
        connection_id: u64,
        event: ProtoEvent,
    ) -> oneshot::Receiver<bool> {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let (ack_tx, ack_rx) = oneshot::channel();
        let result = {
            let conns = self.conns.borrow();
            conns
                .get(&addr)
                .filter(|connection| connection.id == connection_id)
                .map(|connection| {
                    let frame = OutboundFrame {
                        buf,
                        len,
                        ack: Some(ack_tx),
                    };
                    connection.tx.try_send(frame)
                })
        };
        match result {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                log::warn!("reply to {addr} failed: {error}");
                self.disconnect(addr, connection_id);
            }
            None => {}
        }
        ack_rx
    }

    pub(crate) fn disconnect(&self, addr: SocketAddr, connection_id: u64) {
        disconnect_connection(&self.conns, &self.listen_tx, addr, connection_id);
    }

    pub(crate) fn broadcast(&self, event: ProtoEvent) {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let failed = {
            let conns = self.conns.borrow();
            let mut failed = Vec::new();
            for (&addr, connection) in conns.iter() {
                let frame = OutboundFrame {
                    buf,
                    len,
                    ack: None,
                };
                if let Err(error) = connection.tx.try_send(frame) {
                    log::warn!("readiness broadcast to {addr} failed: {error}");
                    failed.push((addr, connection.id));
                }
            }
            failed
        };
        for (addr, connection_id) in failed {
            self.disconnect(addr, connection_id);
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
        self.listen_task.abort();
        for connection in self.conns.borrow().values() {
            connection.cancel();
        }
    }
}

async fn write_loop(
    addr: SocketAddr,
    connection_id: u64,
    conn: ArcConn,
    mut rx: mpsc::Receiver<OutboundFrame>,
    conns: ConnectionMap,
    listen_tx: Sender<ListenEvent>,
    cancellation: CancellationToken,
) {
    loop {
        let frame = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return,
            frame = rx.recv() => match frame {
                Some(frame) => frame,
                None => return,
            },
        };
        let send_result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                if let Some(ack) = frame.ack {
                    let _ = ack.send(false);
                }
                return;
            }
            result = timeout(LISTENER_SEND_TIMEOUT, conn.send(&frame.buf[..frame.len])) => result,
        };
        match send_result {
            Ok(Ok(_)) => {
                if let Some(ack) = frame.ack {
                    let _ = ack.send(true);
                }
            }
            Ok(Err(error)) => {
                log::warn!("write to {addr} failed: {error}");
                if let Some(ack) = frame.ack {
                    let _ = ack.send(false);
                }
                disconnect_connection(&conns, &listen_tx, addr, connection_id);
                return;
            }
            Err(_) => {
                log::warn!("write to {addr} timed out");
                if let Some(ack) = frame.ack {
                    let _ = ack.send(false);
                }
                disconnect_connection(&conns, &listen_tx, addr, connection_id);
                return;
            }
        }
    }
}

async fn read_loop(
    addr: SocketAddr,
    connection_id: u64,
    conn: ArcConn,
    conns: ConnectionMap,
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
    disconnect_connection(&conns, &dtls_tx, addr, connection_id);
}

#[cfg(test)]
impl LanMouseListener {
    pub(crate) fn new_for_test() -> Self {
        let (listen_tx, listen_rx) = channel();
        let (request_port_change, _request_port_change_rx) = channel();
        let (_port_changed_tx, port_changed) = channel();
        let conns: ConnectionMap = Rc::new(RefCell::new(HashMap::new()));
        let shutdown = CancellationToken::new();
        let listen_task = {
            let conns = conns.clone();
            let shutdown = shutdown.clone();
            spawn_local(async move {
                shutdown.cancelled().await;
                let connections = std::mem::take(&mut *conns.borrow_mut());
                for (_, connection) in connections {
                    connection.close().await;
                }
            })
        };
        Self {
            listen_rx,
            listen_tx,
            listen_task,
            shutdown,
            conns,
            request_port_change,
            port_changed,
            next_test_connection_id: std::cell::Cell::new(0),
        }
    }

    pub(crate) fn insert_test_connection(
        &self,
        addr: SocketAddr,
        conn: ArcConn,
        fingerprint: String,
    ) -> u64 {
        let next = self
            .next_test_connection_id
            .get()
            .checked_add(1)
            .expect("connection identity exhausted");
        self.next_test_connection_id.set(next);
        register_connection(&self.conns, &self.listen_tx, addr, next, conn, fingerprint);
        next
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::{any::Any, future::Future, pin::Pin};
    use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc as tokio_mpsc};

    #[derive(Clone)]
    pub(crate) enum SendBehavior {
        Immediate,
        StallForever,
        FailOnAck,
        GateOnAck {
            entered: Arc<Notify>,
            release: Arc<AsyncMutex<Option<oneshot::Receiver<bool>>>>,
        },
    }

    #[derive(Clone, Copy)]
    pub(crate) enum CloseBehavior {
        Immediate,
        StallForever,
    }

    pub(crate) struct MockConn {
        addr: SocketAddr,
        inbound_rx: AsyncMutex<tokio_mpsc::UnboundedReceiver<Vec<u8>>>,
        outbound_tx: tokio_mpsc::UnboundedSender<ProtoEvent>,
        send_behavior: SendBehavior,
        close_behavior: CloseBehavior,
    }

    pub(crate) struct MockPeerHandle {
        pub(crate) inbound_tx: tokio_mpsc::UnboundedSender<Vec<u8>>,
        pub(crate) outbound_rx: tokio_mpsc::UnboundedReceiver<ProtoEvent>,
    }

    impl MockPeerHandle {
        pub(crate) fn send_to_listener(&self, event: ProtoEvent) {
            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            self.inbound_tx
                .send(buf[..len].to_vec())
                .expect("mock inbound channel closed");
        }

        pub(crate) async fn recv_from_listener(&mut self) -> ProtoEvent {
            self.outbound_rx
                .recv()
                .await
                .expect("mock outbound channel closed")
        }
    }

    impl MockConn {
        pub(crate) fn pair(
            addr: SocketAddr,
            send_behavior: SendBehavior,
            close_behavior: CloseBehavior,
        ) -> (ArcConn, MockPeerHandle) {
            let (inbound_tx, inbound_rx) = tokio_mpsc::unbounded_channel();
            let (outbound_tx, outbound_rx) = tokio_mpsc::unbounded_channel();
            let conn = Arc::new(Self {
                addr,
                inbound_rx: AsyncMutex::new(inbound_rx),
                outbound_tx,
                send_behavior,
                close_behavior,
            });
            (
                conn,
                MockPeerHandle {
                    inbound_tx,
                    outbound_rx,
                },
            )
        }
    }

    fn closed_error() -> Error {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "mock closed").into()
    }

    impl Conn for MockConn {
        fn connect<'life0, 'async_trait>(
            &'life0 self,
            _addr: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = webrtc_util::Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }

        fn recv<'life0, 'life1, 'async_trait>(
            &'life0 self,
            buf: &'life1 mut [u8],
        ) -> Pin<Box<dyn Future<Output = webrtc_util::Result<usize>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                let mut rx = self.inbound_rx.lock().await;
                match rx.recv().await {
                    Some(bytes) => {
                        let len = bytes.len().min(buf.len());
                        buf[..len].copy_from_slice(&bytes[..len]);
                        Ok(len)
                    }
                    None => Err(closed_error()),
                }
            })
        }

        fn recv_from<'life0, 'life1, 'async_trait>(
            &'life0 self,
            buf: &'life1 mut [u8],
        ) -> Pin<
            Box<
                dyn Future<Output = webrtc_util::Result<(usize, SocketAddr)>> + Send + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                let len = self.recv(buf).await?;
                Ok((len, self.addr))
            })
        }

        fn send<'life0, 'life1, 'async_trait>(
            &'life0 self,
            buf: &'life1 [u8],
        ) -> Pin<Box<dyn Future<Output = webrtc_util::Result<usize>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            let bytes = buf.to_vec();
            Box::pin(async move {
                let parsed = ProtoEvent::try_from(bytes.as_slice()).ok();
                match &self.send_behavior {
                    SendBehavior::Immediate => {}
                    SendBehavior::StallForever => {
                        std::future::pending::<()>().await;
                    }
                    SendBehavior::FailOnAck => {
                        if matches!(parsed, Some(ProtoEvent::Ack { .. })) {
                            return Err(closed_error());
                        }
                    }
                    SendBehavior::GateOnAck { entered, release } => {
                        if matches!(parsed, Some(ProtoEvent::Ack { .. })) {
                            entered.notify_one();
                            let rx = release.lock().await.take();
                            if let Some(rx) = rx {
                                if !rx.await.unwrap_or(false) {
                                    return Err(closed_error());
                                }
                            }
                        }
                    }
                }
                if let Some(event) = parsed {
                    let _ = self.outbound_tx.send(event);
                }
                Ok(bytes.len())
            })
        }

        fn send_to<'life0, 'life1, 'async_trait>(
            &'life0 self,
            buf: &'life1 [u8],
            _target: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = webrtc_util::Result<usize>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            self.send(buf)
        }

        fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
            Ok(self.addr)
        }

        fn remote_addr(&self) -> Option<SocketAddr> {
            Some(self.addr)
        }

        fn close<'life0, 'async_trait>(
            &'life0 self,
        ) -> Pin<Box<dyn Future<Output = webrtc_util::Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                match self.close_behavior {
                    CloseBehavior::Immediate => Ok(()),
                    CloseBehavior::StallForever => {
                        std::future::pending::<()>().await;
                        Ok(())
                    }
                }
            })
        }

        fn as_any(&self) -> &(dyn Any + Send + Sync) {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::{Event, PointerEvent};
    use lan_mouse_proto::Ownership;
    use std::time::Instant;
    use test_support::{CloseBehavior, MockConn, SendBehavior};
    use tokio::task::LocalSet;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unresponsive_peer_does_not_stall_healthy_peer_input() {
        LocalSet::new()
            .run_until(async {
                let mut listener = LanMouseListener::new_for_test();
                let peer_a = addr(5001);
                let peer_b = addr(5002);

                let (conn_a, _handle_a) = MockConn::pair(
                    peer_a,
                    SendBehavior::StallForever,
                    CloseBehavior::StallForever,
                );
                let (conn_b, mut handle_b) =
                    MockConn::pair(peer_b, SendBehavior::Immediate, CloseBehavior::Immediate);

                let id_a = listener.insert_test_connection(peer_a, conn_a, "fp-a".into());
                let id_b = listener.insert_test_connection(peer_b, conn_b, "fp-b".into());
                assert!(matches!(
                    listener.next().await,
                    Some(ListenEvent::Accept { addr, connection_id, .. }) if addr == peer_a && connection_id == id_a
                ));
                assert!(matches!(
                    listener.next().await,
                    Some(ListenEvent::Accept { addr, connection_id, .. }) if addr == peer_b && connection_id == id_b
                ));

                let start = Instant::now();
                listener.broadcast(ProtoEvent::Readiness {
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch: 1,
                });
                assert!(listener.reply(peer_a, ProtoEvent::Pong(true)));

                let input = ProtoEvent::Input {
                    event: Event::Pointer(PointerEvent::Motion {
                        time: 1,
                        dx: 4.0,
                        dy: -2.0,
                    }),
                    ownership: Ownership {
                        source_epoch: 1,
                        receiver_epoch: 1,
                        lease_epoch: 1,
                    },
                };
                handle_b.send_to_listener(input);

                let received = timeout(Duration::from_millis(100), listener.next())
                    .await
                    .expect("healthy peer input timed out");
                let elapsed = start.elapsed();
                assert!(
                    elapsed < Duration::from_millis(10),
                    "healthy peer input was delayed by {elapsed:?}"
                );
                assert!(matches!(
                    received,
                    Some(ListenEvent::Msg { addr, connection_id, event })
                        if addr == peer_b && connection_id == id_b && event == input
                ));
                assert!(matches!(
                    timeout(Duration::from_millis(50), handle_b.recv_from_listener())
                        .await
                        .expect("healthy peer did not receive broadcast"),
                    ProtoEvent::Readiness {
                        keyboard_ready: true,
                        pointer_ready: true,
                        session_epoch: 1
                    }
                ));

                // Peer A disconnects asynchronously after its send timeout.
                let disconnected = timeout(Duration::from_secs(2), listener.next())
                    .await
                    .expect("stalled peer did not disconnect");
                assert!(matches!(
                    disconnected,
                    Some(ListenEvent::Disconnected { addr, connection_id })
                        if addr == peer_a && connection_id == id_a
                ));
                assert!(!listener.is_current(peer_a, id_a));
                assert!(listener.is_current(peer_b, id_b));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broadcast_is_non_blocking_with_multiple_unresponsive_peers() {
        LocalSet::new()
            .run_until(async {
                let mut listener = LanMouseListener::new_for_test();
                let peer_a = addr(5011);
                let peer_b = addr(5012);
                let peer_c = addr(5013);

                let (conn_a, _handle_a) = MockConn::pair(
                    peer_a,
                    SendBehavior::StallForever,
                    CloseBehavior::StallForever,
                );
                let (conn_b, _handle_b) = MockConn::pair(
                    peer_b,
                    SendBehavior::StallForever,
                    CloseBehavior::StallForever,
                );
                let (conn_c, mut handle_c) =
                    MockConn::pair(peer_c, SendBehavior::Immediate, CloseBehavior::Immediate);

                listener.insert_test_connection(peer_a, conn_a, "fp-a".into());
                listener.insert_test_connection(peer_b, conn_b, "fp-b".into());
                listener.insert_test_connection(peer_c, conn_c, "fp-c".into());
                for _ in 0..3 {
                    assert!(matches!(
                        listener.next().await,
                        Some(ListenEvent::Accept { .. })
                    ));
                }

                let readiness = ProtoEvent::Readiness {
                    keyboard_ready: true,
                    pointer_ready: false,
                    session_epoch: 42,
                };
                let start = Instant::now();
                listener.broadcast(readiness);
                let broadcast_elapsed = start.elapsed();
                assert!(
                    broadcast_elapsed < Duration::from_millis(50),
                    "broadcast blocked for {broadcast_elapsed:?}"
                );

                let delivered = timeout(Duration::from_millis(50), handle_c.recv_from_listener())
                    .await
                    .expect("healthy peer did not receive broadcast immediately");
                assert_eq!(delivered, readiness);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reply_preserves_fifo_order_and_queue_overflow_disconnects_stalled_peer() {
        LocalSet::new()
            .run_until(async {
                let mut listener = LanMouseListener::new_for_test();
                let healthy = addr(5021);
                let stalled = addr(5022);

                let (healthy_conn, mut healthy_handle) =
                    MockConn::pair(healthy, SendBehavior::Immediate, CloseBehavior::Immediate);
                let (stalled_conn, _stalled_handle) = MockConn::pair(
                    stalled,
                    SendBehavior::StallForever,
                    CloseBehavior::StallForever,
                );

                let healthy_id =
                    listener.insert_test_connection(healthy, healthy_conn, "fp-h".into());
                let stalled_id =
                    listener.insert_test_connection(stalled, stalled_conn, "fp-s".into());
                for _ in 0..2 {
                    assert!(matches!(
                        listener.next().await,
                        Some(ListenEvent::Accept { .. })
                    ));
                }

                // Back-to-back replies to a healthy peer arrive in exact FIFO order.
                let expected = [
                    ProtoEvent::Pong(true),
                    ProtoEvent::Readiness {
                        keyboard_ready: true,
                        pointer_ready: true,
                        session_epoch: 7,
                    },
                    ProtoEvent::Hello { commit: [1; 8] },
                    ProtoEvent::ReleaseRequest {
                        ownership: Ownership {
                            source_epoch: 2,
                            receiver_epoch: 7,
                            lease_epoch: 3,
                        },
                        release_epoch: 9,
                    },
                ];
                for event in expected {
                    assert!(listener.reply(healthy, event));
                }
                for event in expected {
                    let received = timeout(
                        Duration::from_millis(50),
                        healthy_handle.recv_from_listener(),
                    )
                    .await
                    .expect("healthy peer missed FIFO frame");
                    assert_eq!(received, event);
                }

                // Overflowing the stalled peer's bounded queue triggers disconnect without blocking.
                let start = Instant::now();
                let mut overflowed = false;
                for _ in 0..(LISTENER_SEND_QUEUE_CAPACITY + 2) {
                    if !listener.reply(stalled, ProtoEvent::Pong(true)) {
                        overflowed = true;
                        break;
                    }
                }
                assert!(overflowed, "bounded send queue did not overflow");
                assert!(
                    start.elapsed() < Duration::from_millis(50),
                    "overflow disconnect blocked"
                );
                assert!(!listener.is_current(stalled, stalled_id));
                assert!(listener.is_current(healthy, healthy_id));

                let event = timeout(Duration::from_millis(50), listener.next())
                    .await
                    .expect("missing disconnect after queue overflow");
                assert!(matches!(
                    event,
                    Some(ListenEvent::Disconnected { addr, connection_id })
                        if addr == stalled && connection_id == stalled_id
                ));

                // Healthy peer still receives frames immediately.
                assert!(listener.reply(healthy, ProtoEvent::Pong(false)));
                assert_eq!(
                    timeout(
                        Duration::from_millis(50),
                        healthy_handle.recv_from_listener()
                    )
                    .await
                    .expect("healthy peer stalled after overflow"),
                    ProtoEvent::Pong(false)
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accept_replacement_fences_old_connection_disconnect() {
        LocalSet::new()
            .run_until(async {
                let mut listener = LanMouseListener::new_for_test();
                let peer = addr(5031);

                let (old_conn, _old_handle) = MockConn::pair(
                    peer,
                    SendBehavior::StallForever,
                    CloseBehavior::StallForever,
                );
                let old_id = listener.insert_test_connection(peer, old_conn, "fp-old".into());
                assert!(matches!(
                    listener.next().await,
                    Some(ListenEvent::Accept { connection_id, .. }) if connection_id == old_id
                ));
                assert!(listener.reply(peer, ProtoEvent::Pong(true)));
                tokio::task::yield_now().await;

                let (new_conn, mut new_handle) =
                    MockConn::pair(peer, SendBehavior::Immediate, CloseBehavior::Immediate);
                let start = Instant::now();
                let new_id = listener.insert_test_connection(peer, new_conn, "fp-new".into());
                assert!(
                    start.elapsed() < Duration::from_millis(50),
                    "Accept replacement blocked closing old connection"
                );
                assert!(matches!(
                    listener.next().await,
                    Some(ListenEvent::Accept { connection_id, .. }) if connection_id == new_id
                ));
                assert!(!listener.is_current(peer, old_id));
                assert!(listener.is_current(peer, new_id));

                assert!(listener.reply(peer, ProtoEvent::Pong(true)));
                assert_eq!(
                    timeout(Duration::from_millis(50), new_handle.recv_from_listener())
                        .await
                        .expect("replacement peer did not receive reply"),
                    ProtoEvent::Pong(true)
                );

                // Even after the old connection's close timeout, the replacement stays current.
                let late_event = timeout(Duration::from_millis(1200), listener.next()).await;
                assert!(
                    late_event.is_err(),
                    "unexpected event for fenced old connection"
                );
                assert!(listener.is_current(peer, new_id));
            })
            .await;
    }

    #[test]
    fn rejected_attempt_queue_stays_bounded_under_burst() {
        let mut attempts = VecDeque::new();
        let total = MAX_PENDING_REJECTED_ATTEMPTS + 64;
        for i in 0..total {
            record_rejected_attempt(&mut attempts, format!("fp-{i:04}"));
            assert!(attempts.len() <= MAX_PENDING_REJECTED_ATTEMPTS);
        }

        assert_eq!(attempts.len(), MAX_PENDING_REJECTED_ATTEMPTS);
        assert_eq!(attempts.front().map(String::as_str), Some("fp-0064"));
        assert_eq!(
            attempts.back().map(String::as_str),
            Some(format!("fp-{:04}", total - 1).as_str())
        );
    }

    #[test]
    fn verify_peer_certificate_rejects_empty_and_chained_certs() {
        let cert_a = vec![1, 2, 3, 4];
        let cert_b = vec![5, 6, 7, 8];
        let fp_a = crypto::generate_fingerprint(&cert_a);
        let fp_b = crypto::generate_fingerprint(&cert_b);

        let authorized = RwLock::new(HashMap::from([(fp_a.clone(), "peer-a".to_string())]));
        let connection_attempts = Mutex::new(VecDeque::new());

        // 0 certificates -> ErrInvalidCertificate, no recorded attempt.
        let res = verify_peer_certificate(&[], &authorized, &connection_attempts);
        assert!(
            matches!(res, Err(webrtc_dtls::Error::ErrInvalidCertificate)),
            "expected ErrInvalidCertificate for 0 certs, got {res:?}"
        );
        assert!(connection_attempts.lock().expect("lock").is_empty());

        // 2 certificates (even with authorized leaf) -> ErrInvalidCertificate, no recorded attempt.
        let res = verify_peer_certificate(
            &[cert_a.clone(), cert_b.clone()],
            &authorized,
            &connection_attempts,
        );
        assert!(
            matches!(res, Err(webrtc_dtls::Error::ErrInvalidCertificate)),
            "expected ErrInvalidCertificate for 2 certs, got {res:?}"
        );
        assert!(connection_attempts.lock().expect("lock").is_empty());

        // 1 unauthorized certificate -> ErrVerifyDataMismatch, fingerprint recorded.
        let res = verify_peer_certificate(&[cert_b], &authorized, &connection_attempts);
        assert!(
            matches!(res, Err(webrtc_dtls::Error::ErrVerifyDataMismatch)),
            "expected ErrVerifyDataMismatch for unauthorized cert, got {res:?}"
        );
        assert_eq!(
            connection_attempts.lock().expect("lock").pop_front(),
            Some(fp_b)
        );

        // 1 authorized certificate -> Ok(()), no recorded attempt.
        let res = verify_peer_certificate(&[cert_a], &authorized, &connection_attempts);
        assert!(
            res.is_ok(),
            "expected Ok(()) for authorized cert, got {res:?}"
        );
        assert!(connection_attempts.lock().expect("lock").is_empty());
    }

    async fn dtls_connect(
        server_addr: SocketAddr,
        certificates: Vec<Certificate>,
    ) -> Result<DTLSConn, webrtc_dtls::Error> {
        let udp = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind client udp"),
        );
        udp.connect(server_addr).await.expect("connect client udp");
        let cfg = Config {
            certificates,
            server_name: "ignored".to_owned(),
            insecure_skip_verify: true,
            extended_master_secret: ExtendedMasterSecretType::Require,
            ..Default::default()
        };
        DTLSConn::new(udp, cfg, true, None).await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn listener_rejects_zero_and_chained_certs_and_stays_alive() {
        LocalSet::new()
            .run_until(async {
                let server_cert =
                    Certificate::generate_self_signed(["server".to_owned()]).expect("server cert");
                let authorized_client_cert =
                    Certificate::generate_self_signed(["authorized".to_owned()])
                        .expect("authorized client cert");
                let unauthorized_client_cert =
                    Certificate::generate_self_signed(["unauthorized".to_owned()])
                        .expect("unauthorized client cert");
                let extra_cert =
                    Certificate::generate_self_signed(["extra".to_owned()]).expect("extra cert");

                let authorized_fp = crypto::certificate_fingerprint(&authorized_client_cert);
                let unauthorized_fp = crypto::certificate_fingerprint(&unauthorized_client_cert);

                let authorized_keys = Arc::new(RwLock::new(HashMap::from([(
                    authorized_fp.clone(),
                    "authorized-peer".to_owned(),
                )])));

                // Pick a free UDP port for the listener.
                let port = {
                    let sock =
                        std::net::UdpSocket::bind("0.0.0.0:0").expect("bind ephemeral udp port");
                    sock.local_addr().expect("local addr").port()
                };
                let server_addr = addr(port);

                let mut listener = LanMouseListener::new(port, server_cert, authorized_keys)
                    .await
                    .expect("start listener");

                // 1. Client with a 2-certificate chain must be rejected without panicking the listener.
                let mut chained_cert = authorized_client_cert.clone();
                chained_cert
                    .certificate
                    .push(extra_cert.certificate[0].clone());
                let chained_result = timeout(
                    Duration::from_secs(5),
                    dtls_connect(server_addr, vec![chained_cert]),
                )
                .await
                .expect("chained cert handshake timed out");
                assert!(
                    chained_result.is_err(),
                    "expected 2-certificate handshake to fail"
                );

                // 2. Client with 0 certificates must be rejected without panicking the listener.
                let empty_result =
                    timeout(Duration::from_secs(5), dtls_connect(server_addr, vec![]))
                        .await
                        .expect("empty cert handshake timed out");
                assert!(
                    empty_result.is_err(),
                    "expected 0-certificate handshake to fail"
                );

                // 3. Unauthorized single-certificate client still emits ListenEvent::Rejected.
                let unauth_result = timeout(
                    Duration::from_secs(5),
                    dtls_connect(server_addr, vec![unauthorized_client_cert]),
                )
                .await
                .expect("unauthorized cert handshake timed out");
                assert!(
                    unauth_result.is_err(),
                    "expected unauthorized single-cert handshake to fail"
                );
                let rejected = timeout(Duration::from_secs(5), listener.next())
                    .await
                    .expect("missing Rejected event");
                assert!(
                    matches!(
                        rejected,
                        Some(ListenEvent::Rejected { ref fingerprint })
                            if fingerprint == &unauthorized_fp
                    ),
                    "expected ListenEvent::Rejected for unauthorized peer, got {:?}",
                    rejected.is_some()
                );

                // 4. Subsequent authorized single-certificate client connects cleanly.
                let client_conn = timeout(
                    Duration::from_secs(5),
                    dtls_connect(server_addr, vec![authorized_client_cert]),
                )
                .await
                .expect("authorized cert handshake timed out")
                .expect("authorized client should connect");
                let accepted = timeout(Duration::from_secs(5), listener.next())
                    .await
                    .expect("missing Accept event");
                assert!(matches!(
                    accepted,
                    Some(ListenEvent::Accept { ref fingerprint, .. })
                        if fingerprint == &authorized_fp
                ));

                let _ = client_conn.close().await;
                listener.terminate().await;
            })
            .await;
    }
}
