use crate::client::ClientManager;
use crate::config::local_commit;
use crate::crypto;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
    time::{MissedTickBehavior, timeout},
};
use tokio_util::sync::CancellationToken;
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTION_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
const CONNECTION_SEND_TIMEOUT: Duration = CONNECTION_MAINTENANCE_INTERVAL;

type AuthorizedKeys = Arc<RwLock<HashMap<String, String>>>;

#[derive(Clone, Debug, Default)]
struct PeerIdentity {
    hostname: Option<String>,
    switch_target: Option<String>,
}

fn is_authorized_peer_fingerprint(
    presented_fingerprint: &str,
    authorized_keys: &HashMap<String, String>,
    peer: &PeerIdentity,
) -> bool {
    if authorized_keys.is_empty() {
        return false;
    }

    let mut matched_target_entry = false;
    for (fingerprint, description) in authorized_keys {
        let matches_target = peer
            .hostname
            .as_deref()
            .is_some_and(|hostname| description == hostname)
            || peer
                .switch_target
                .as_deref()
                .is_some_and(|target| description == target);
        if matches_target {
            matched_target_entry = true;
            if fingerprint
                .trim()
                .eq_ignore_ascii_case(presented_fingerprint)
            {
                return true;
            }
        }
    }

    if matched_target_entry {
        return false;
    }

    authorized_keys.keys().any(|fingerprint| {
        fingerprint
            .trim()
            .eq_ignore_ascii_case(presented_fingerprint)
    })
}

async fn connect(
    addr: SocketAddr,
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
    peer_identity: PeerIdentity,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    let verify_peer_certificate = Arc::new(
        move |certs: &[Vec<u8>], _chains: &[CertificateDer<'static>]| {
            if certs.len() != 1 {
                log::warn!(
                    "rejecting DTLS peer {addr}: expected 1 certificate, received {}",
                    certs.len()
                );
                return Err(webrtc_dtls::Error::ErrVerifyDataMismatch);
            }
            let fingerprint = crypto::generate_fingerprint(&certs[0]);
            let Ok(authorized) = authorized_keys.read() else {
                log::warn!("rejecting DTLS peer {addr}: authorized_keys lock poisoned");
                return Err(webrtc_dtls::Error::ErrVerifyDataMismatch);
            };
            if is_authorized_peer_fingerprint(&fingerprint, &authorized, &peer_identity) {
                Ok(())
            } else {
                log::warn!(
                    "rejecting DTLS peer {addr}: untrusted server certificate fingerprint {fingerprint}"
                );
                Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
            }
        },
    );
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        verify_peer_certificate: Some(verify_peer_certificate),
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, LanMouseConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(e) => Err((addr, e.into())),
        }
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
    peer_identity: PeerIdentity,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(
            addr,
            cert.clone(),
            authorized_keys.clone(),
            peer_identity.clone(),
        ));
    }
    loop {
        match joinset.join_next().await {
            None => return Err(LanMouseConnectionError::NotConnected),
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`")
                }
            },
        };
    }
}

struct ActiveConnection {
    conn: Arc<dyn Conn + Send + Sync>,
    tasks: CancellationToken,
}

impl ActiveConnection {
    fn new(conn: Arc<dyn Conn + Send + Sync>, tasks: CancellationToken) -> Self {
        Self { conn, tasks }
    }
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        // DTLS close may fail before waking recv. Registry ownership must also
        // own the tasks holding this connection, including blocked send/recv.
        self.tasks.cancel();
    }
}

type ConnectionMap = Mutex<HashMap<SocketAddr, ActiveConnection>>;

fn spawn_connection_task(
    tasks: CancellationToken,
    work: impl std::future::Future<Output = ()> + 'static,
) -> tokio::task::JoinHandle<()> {
    spawn_local(async move {
        tokio::select! {
            _ = tasks.cancelled() => {}
            _ = work => {}
        }
    })
}

pub(crate) struct LanMouseConnection {
    cert: Certificate,
    client_manager: ClientManager,
    authorized_keys: AuthorizedKeys,
    conns: Rc<ConnectionMap>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    maintenance_task: tokio::task::JoinHandle<()>,
    tasks: CancellationToken,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
}

#[derive(Clone)]
pub(crate) struct LanMouseConnectionSender {
    inner: SenderInner,
}

#[derive(Clone)]
enum SenderInner {
    Dtls(Rc<DtlsSender>),
    #[cfg(test)]
    Test(Sender<(ClientHandle, ProtoEvent)>),
}

struct DtlsSender {
    cert: Certificate,
    client_manager: ClientManager,
    authorized_keys: AuthorizedKeys,
    conns: Rc<ConnectionMap>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tasks: CancellationToken,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
}

impl LanMouseConnection {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        authorized_keys: AuthorizedKeys,
    ) -> Self {
        let (recv_tx, recv_rx) = channel();
        let conns: Rc<ConnectionMap> = Default::default();
        let connecting: Rc<Mutex<HashSet<ClientHandle>>> = Default::default();
        let ping_response: Rc<RefCell<HashSet<SocketAddr>>> = Default::default();
        let tasks = CancellationToken::new();
        let maintenance_task = spawn_connection_maintenance(
            client_manager.clone(),
            cert.clone(),
            authorized_keys.clone(),
            conns.clone(),
            connecting.clone(),
            recv_tx.clone(),
            ping_response.clone(),
            tasks.clone(),
        );
        Self {
            cert,
            client_manager,
            authorized_keys,
            conns,
            connecting,
            maintenance_task,
            tasks,
            recv_rx,
            recv_tx,
            ping_response,
        }
    }

    pub(crate) fn sender(&self) -> LanMouseConnectionSender {
        LanMouseConnectionSender {
            inner: SenderInner::Dtls(Rc::new(DtlsSender {
                cert: self.cert.clone(),
                client_manager: self.client_manager.clone(),
                authorized_keys: self.authorized_keys.clone(),
                conns: self.conns.clone(),
                connecting: self.connecting.clone(),
                tasks: self.tasks.clone(),
                recv_tx: self.recv_tx.clone(),
                ping_response: self.ping_response.clone(),
            })),
        }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    #[cfg(test)]
    pub(crate) fn inject_event_for_test(&self, handle: ClientHandle, event: ProtoEvent) {
        self.recv_tx.send((handle, event)).expect("channel closed");
    }
}

impl LanMouseConnectionSender {
    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, Receiver<(ClientHandle, ProtoEvent)>) {
        let (tx, rx) = channel();
        (
            Self {
                inner: SenderInner::Test(tx),
            },
            rx,
        )
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let dtls = match &self.inner {
            SenderInner::Dtls(dtls) => dtls,
            #[cfg(test)]
            SenderInner::Test(tx) => {
                tx.send((handle, event))
                    .map_err(|_| LanMouseConnectionError::NotConnected)?;
                return Ok(());
            }
        };
        let DtlsSender {
            cert,
            client_manager,
            authorized_keys,
            conns,
            connecting,
            tasks,
            recv_tx,
            ping_response,
        } = dtls.as_ref();

        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        if let Some(addr) = client_manager.active_addr(handle) {
            let conn = {
                let conns = conns.lock().await;
                conns.get(&addr).map(|active| active.conn.clone())
            };
            if let Some(conn) = conn {
                if !client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match timeout(CONNECTION_SEND_TIMEOUT, conn.send(buf)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        log::warn!("client {handle} failed to send: {e}");
                        fail_connection(
                            client_manager,
                            handle,
                            addr,
                            &conn,
                            conns,
                            ping_response,
                            recv_tx,
                        )
                        .await;
                        return Err(e.into());
                    }
                    Err(_) => {
                        log::warn!("client {handle} send timed out");
                        fail_connection(
                            client_manager,
                            handle,
                            addr,
                            &conn,
                            conns,
                            ping_response,
                            recv_tx,
                        )
                        .await;
                        return Err(LanMouseConnectionError::Timeout);
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        request_connection(
            client_manager.clone(),
            cert.clone(),
            authorized_keys.clone(),
            handle,
            conns.clone(),
            connecting.clone(),
            recv_tx.clone(),
            ping_response.clone(),
            tasks.clone(),
        );
        Err(LanMouseConnectionError::NotConnected)
    }
}

impl Drop for LanMouseConnection {
    fn drop(&mut self) {
        self.maintenance_task.abort();
        self.tasks.cancel();
    }
}

fn spawn_connection_maintenance(
    client_manager: ClientManager,
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
    conns: Rc<ConnectionMap>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    tasks: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    spawn_local(async move {
        let mut interval = tokio::time::interval(CONNECTION_MAINTENANCE_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            for handle in client_manager.active_clients() {
                request_connection(
                    client_manager.clone(),
                    cert.clone(),
                    authorized_keys.clone(),
                    handle,
                    conns.clone(),
                    connecting.clone(),
                    tx.clone(),
                    ping_response.clone(),
                    tasks.clone(),
                );
            }
        }
    })
}

fn request_connection(
    client_manager: ClientManager,
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
    handle: ClientHandle,
    conns: Rc<ConnectionMap>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    tasks: CancellationToken,
) {
    if client_manager.active_addr(handle).is_some()
        || !client_manager
            .get_state(handle)
            .is_some_and(|(_, state)| state.active)
    {
        return;
    }

    spawn_connection_task(tasks.clone(), async move {
        let mut connecting_guard = connecting.lock().await;
        if !connecting_guard.insert(handle) {
            return;
        }
        drop(connecting_guard);

        if let Err(error) = connect_to_handle(
            client_manager,
            cert,
            authorized_keys,
            handle,
            conns,
            connecting,
            tx,
            ping_response,
            tasks,
        )
        .await
        {
            log::debug!("client {handle} connection attempt ended: {error}");
        }
    });
}

async fn connect_to_handle(
    client_manager: ClientManager,
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
    handle: ClientHandle,
    conns: Rc<ConnectionMap>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    tasks: CancellationToken,
) -> Result<(), LanMouseConnectionError> {
    log::info!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        let peer_identity = PeerIdentity {
            hostname: client_manager.get_hostname(handle),
            switch_target: client_manager
                .switch_target(handle)
                .map(|target| target.to_string()),
        };
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert, authorized_keys, peer_identity).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        let active = ActiveConnection::new(conn.clone(), tasks.child_token());
        let tasks = active.tasks.clone();
        conns.lock().await.insert(addr, active);
        connecting.lock().await.remove(&handle);

        // Send our commit hash before starting the connection's background tasks.
        // A failed send invalidates this transport just like an input send failure.
        // The heartbeat repeats this handshake so losing one datagram cannot
        // leave the receiver permanently unable to authorize an Enter.
        let (buf, len) = ProtoEvent::Hello {
            commit: local_commit(),
        }
        .into();
        let hello = timeout(CONNECTION_SEND_TIMEOUT, conn.send(&buf[..len])).await;
        if !matches!(hello, Ok(Ok(_))) {
            tracing::warn!(%addr, result = ?hello, "version handshake send failed");
            fail_connection(
                &client_manager,
                handle,
                addr,
                &conn,
                &conns,
                &ping_response,
                &tx,
            )
            .await;
            return Err(LanMouseConnectionError::NotConnected);
        }

        // poll connection for active
        spawn_connection_task(
            tasks.clone(),
            ping_pong(
                client_manager.clone(),
                handle,
                addr,
                conn.clone(),
                conns.clone(),
                tx.clone(),
                ping_response.clone(),
            ),
        );

        // receiver
        spawn_connection_task(
            tasks,
            receive_loop(
                client_manager,
                handle,
                addr,
                conn,
                conns,
                tx,
                ping_response.clone(),
            ),
        );
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

async fn ping_pong(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<ConnectionMap>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
) {
    loop {
        // send 4 pings, at least one must be answered
        for ping in 0..4 {
            let hello = (ping == 0).then_some(ProtoEvent::Hello {
                commit: local_commit(),
            });
            for event in hello.into_iter().chain(std::iter::once(ProtoEvent::Ping)) {
                let (buf, len) = event.into();
                let sent = timeout(CONNECTION_SEND_TIMEOUT, conn.send(&buf[..len])).await;
                if !matches!(sent, Ok(Ok(_))) {
                    tracing::warn!(%addr, result = ?sent, "heartbeat send failed, closing connection");
                    fail_connection(
                        &client_manager,
                        handle,
                        addr,
                        &conn,
                        &conns,
                        &ping_response,
                        &tx,
                    )
                    .await;
                    return;
                }
            }
            log::trace!("PING >->->->->- {addr}");

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !ping_response.borrow_mut().remove(&addr) {
            log::warn!("{addr} did not respond, closing connection");
            fail_connection(
                &client_manager,
                handle,
                addr,
                &conn,
                &conns,
                &ping_response,
                &tx,
            )
            .await;
            return;
        }
    }
}

async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<ConnectionMap>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
) {
    let mut buf = [0u8; MAX_EVENT_SIZE];
    let mut latest_peer_session_epoch = None;
    while let Ok(length) = conn.recv(&mut buf).await {
        let current = conns
            .lock()
            .await
            .get(&addr)
            .is_some_and(|active| Arc::ptr_eq(&active.conn, &conn));
        if !current {
            break;
        }
        match ProtoEvent::try_from(&buf[..length]) {
            Ok(event) => {
                log::trace!("{addr} <==<==<== {event}");
                match event {
                    ProtoEvent::Pong(control_ready) => {
                        record_pong(&client_manager, handle, addr, control_ready);
                        ping_response.borrow_mut().insert(addr);
                    }
                    ProtoEvent::Hello { commit } => {
                        if client_manager.set_peer_commit(handle, Some(commit)) {
                            tx.send((handle, ProtoEvent::Hello { commit }))
                                .expect("channel closed");
                        }
                    }
                    ProtoEvent::Readiness {
                        keyboard_ready,
                        pointer_ready,
                        session_epoch,
                    } => {
                        if !accept_readiness_epoch(
                            &mut latest_peer_session_epoch,
                            keyboard_ready,
                            pointer_ready,
                            session_epoch,
                        ) {
                            continue;
                        }
                        client_manager.set_peer_readiness(
                            handle,
                            keyboard_ready,
                            pointer_ready,
                            session_epoch,
                        );
                        tx.send((handle, event)).expect("channel closed");
                    }
                    event => tx.send((handle, event)).expect("channel closed"),
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    fail_connection(
        &client_manager,
        handle,
        addr,
        &conn,
        &conns,
        &ping_response,
        &tx,
    )
    .await;
}

fn record_pong(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    _control_ready: bool,
) {
    // Receipt proves transport liveness. Atomic input availability is carried
    // separately by Readiness and must not make a responsive daemon offline.
    client_manager.set_active_addr(handle, Some(addr));
    client_manager.set_alive(handle, true);
}

fn accept_readiness_epoch(
    latest: &mut Option<u64>,
    keyboard_ready: bool,
    pointer_ready: bool,
    candidate: u64,
) -> bool {
    if candidate == 0 {
        return latest.is_none() && !keyboard_ready && !pointer_ready;
    }
    if latest.is_some_and(|current| candidate < current) {
        return false;
    }
    *latest = Some(candidate);
    true
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    expected_conn: &Arc<dyn Conn + Send + Sync>,
    conns: &ConnectionMap,
) -> bool {
    log::warn!("client ({handle}) @ {addr} connection closed");
    let mut conns_guard = conns.lock().await;
    let current = conns_guard
        .get(&addr)
        .is_some_and(|active| Arc::ptr_eq(&active.conn, expected_conn));
    if !current {
        return false;
    }
    conns_guard.remove(&addr);
    let active: Vec<SocketAddr> = conns_guard.keys().copied().collect();
    drop(conns_guard);
    client_manager.set_active_addr(handle, None);
    client_manager.set_alive(handle, false);
    client_manager.set_peer_commit(handle, None);
    client_manager.clear_peer_readiness(handle);
    log::info!("active connections: {active:?}");
    true
}

async fn fail_connection(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: &Arc<dyn Conn + Send + Sync>,
    conns: &ConnectionMap,
    ping_response: &RefCell<HashSet<SocketAddr>>,
    tx: &Sender<(ClientHandle, ProtoEvent)>,
) {
    // Reconnection state is authoritative and must not depend on a blocked
    // receive task or on the failed transport accepting a close operation.
    if disconnect(client_manager, handle, addr, conn, conns).await {
        ping_response.borrow_mut().remove(&addr);
        tx.send((
            handle,
            ProtoEvent::Readiness {
                keyboard_ready: false,
                pointer_ready: false,
                session_epoch: 0,
            },
        ))
        .expect("channel closed");
    }

    match timeout(CONNECTION_SEND_TIMEOUT, conn.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%addr, %error, "failed to close connection; background tasks canceled")
        }
        Err(_) => log::warn!("timed out closing failed connection {addr}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_ipc::{ClientConfig, ClientState};
    use std::collections::HashSet;
    use tokio::task::LocalSet;

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn failed_dtls_close_releases_receive_task_and_socket() {
        use std::os::fd::AsRawFd;
        LocalSet::new()
            .run_until(async {
                let client_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                let server_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                let addr = server_socket.local_addr().unwrap();
                server_socket
                    .connect(client_socket.local_addr().unwrap())
                    .await
                    .unwrap();
                client_socket.connect(addr).await.unwrap();
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
                let cfg = Config {
                    certificates: vec![cert],
                    insecure_skip_verify: true,
                    ..Default::default()
                };
                let (client, server) = timeout(Duration::from_secs(2), async {
                    tokio::join!(
                        DTLSConn::new(client_socket.clone(), cfg.clone(), true, None),
                        DTLSConn::new(server_socket.clone(), cfg, false, None)
                    )
                })
                .await
                .unwrap();
                let conn: Arc<dyn Conn + Send + Sync> = Arc::new(client.unwrap());
                let server = server.unwrap();
                let weak_conn = Arc::downgrade(&conn);
                let weak_socket = Arc::downgrade(&client_socket);
                let client_manager = ClientManager::default();
                let handle = client_manager.add_client();
                client_manager.set_active_addr(handle, Some(addr));
                client_manager.set_alive(handle, true);
                let active = ActiveConnection::new(conn.clone(), CancellationToken::new());
                let tasks = active.tasks.clone();
                let conns = Rc::new(Mutex::new(HashMap::from([(addr, active)])));
                let ping_response = Rc::new(RefCell::new(HashSet::new()));
                let (tx, _rx) = channel();
                let receiver = spawn_connection_task(
                    tasks,
                    receive_loop(
                        client_manager.clone(),
                        handle,
                        addr,
                        conn.clone(),
                        conns.clone(),
                        tx.clone(),
                        ping_response.clone(),
                    ),
                );
                tokio::task::yield_now().await;
                // Force a real UDP send failure, including the DTLS close notification.
                // The socket remains owned and readable, but cannot send the close alert.
                assert_eq!(
                    unsafe { libc::shutdown(client_socket.as_raw_fd(), libc::SHUT_WR) },
                    0
                );
                assert!(client_socket.send(b"test").await.is_err());
                fail_connection(
                    &client_manager,
                    handle,
                    addr,
                    &conn,
                    &conns,
                    &ping_response,
                    &tx,
                )
                .await;
                drop(conn);
                drop(client_socket);
                let cleanup = timeout(Duration::from_secs(1), async {
                    while weak_conn.upgrade().is_some() || weak_socket.upgrade().is_some() {
                        tokio::task::yield_now().await;
                    }
                })
                .await;
                receiver.abort();
                drop(server);
                assert!(
                    cleanup.is_ok(),
                    "failed DTLS close left the receive task holding the connection and UDP socket"
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timed_out_connect_releases_its_udp_socket() {
        LocalSet::new()
            .run_until(async {
                let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let addr = sink.local_addr().unwrap();
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
                let authorized_keys = Arc::new(RwLock::new(HashMap::new()));
                let attempt = spawn_local(connect(
                    addr,
                    cert,
                    authorized_keys,
                    PeerIdentity::default(),
                ));
                let mut packet = [0; 2048];
                let (_, source_addr) = timeout(Duration::from_secs(1), sink.recv_from(&mut packet))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    attempt.await.unwrap(),
                    Err((_, LanMouseConnectionError::Timeout))
                ));
                timeout(Duration::from_secs(1), async {
                    loop {
                        match UdpSocket::bind(source_addr).await {
                            Ok(socket) => break socket,
                            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                                tokio::task::yield_now().await
                            }
                            Err(error) => panic!("socket reuse failed: {error}"),
                        }
                    }
                })
                .await
                .expect("timed-out connection retained its UDP socket");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn active_client_starts_connection_without_input_send() {
        LocalSet::new()
            .run_until(async {
                let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let sink_addr = sink.local_addr().unwrap();
                let client_manager = ClientManager::default();
                let handle = client_manager.add_client();
                let ip = sink_addr.ip();
                client_manager.set_config(
                    handle,
                    ClientConfig {
                        fix_ips: vec![ip],
                        port: sink_addr.port(),
                        ..Default::default()
                    },
                );
                client_manager.set_state(
                    handle,
                    ClientState {
                        active: true,
                        ips: HashSet::from([ip]),
                        ..Default::default()
                    },
                );
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
                let authorized_keys = Arc::new(RwLock::new(HashMap::new()));
                let connection = LanMouseConnection::new(cert, client_manager, authorized_keys);

                tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        if connection.connecting.lock().await.contains(&handle) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("active client did not start a readiness connection");
                let mut packet = [0; 2048];
                let (_, source_addr) = timeout(Duration::from_secs(1), sink.recv_from(&mut packet))
                    .await
                    .unwrap()
                    .unwrap();
                drop(connection);
                timeout(Duration::from_secs(1), async {
                    loop {
                        match UdpSocket::bind(source_addr).await {
                            Ok(socket) => break socket,
                            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                                tokio::task::yield_now().await
                            }
                            Err(error) => panic!("socket reuse failed: {error}"),
                        }
                    }
                })
                .await
                .expect("dropping connection owner retained an in-flight socket");
            })
            .await;
    }

    #[test]
    fn readiness_order_is_scoped_to_one_connection() {
        let mut first_connection = None;
        assert!(accept_readiness_epoch(
            &mut first_connection,
            true,
            true,
            100
        ));
        assert!(accept_readiness_epoch(
            &mut first_connection,
            false,
            false,
            102
        ));
        assert!(!accept_readiness_epoch(
            &mut first_connection,
            true,
            true,
            101
        ));

        let mut restarted_connection = None;
        assert!(accept_readiness_epoch(
            &mut restarted_connection,
            true,
            true,
            3
        ));
    }

    #[test]
    fn zero_epoch_only_describes_initial_unavailability() {
        let mut latest = None;
        assert!(accept_readiness_epoch(&mut latest, false, false, 0));
        assert!(!accept_readiness_epoch(&mut latest, true, true, 0));
        assert!(accept_readiness_epoch(&mut latest, true, true, 7));
        assert!(!accept_readiness_epoch(&mut latest, false, false, 0));
    }

    #[test]
    fn pong_proves_liveness_even_when_input_is_unavailable() {
        let client_manager = ClientManager::default();
        let handle = client_manager.add_client();
        let addr = "127.0.0.1:4242".parse().unwrap();

        record_pong(&client_manager, handle, addr, false);

        assert!(client_manager.alive(handle));
        assert_eq!(client_manager.active_addr(handle), Some(addr));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn transport_failure_clears_reconnect_gate_before_receive_loop_exit() {
        LocalSet::new()
            .run_until(async {
                let client_manager = ClientManager::default();
                let handle = client_manager.add_client();
                let addr: SocketAddr = "127.0.0.1:4243".parse().unwrap();
                client_manager.set_active_addr(handle, Some(addr));
                client_manager.set_alive(handle, true);
                client_manager.set_peer_commit(handle, Some(local_commit()));
                assert!(client_manager.set_peer_readiness(handle, true, true, 17));

                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let conn: Arc<dyn Conn + Send + Sync> = Arc::new(socket);
                let conns = Mutex::new(HashMap::from([(
                    addr,
                    ActiveConnection::new(conn.clone(), CancellationToken::new()),
                )]));
                let ping_response = RefCell::new(HashSet::from([addr]));
                let (tx, mut rx) = channel();

                fail_connection(
                    &client_manager,
                    handle,
                    addr,
                    &conn,
                    &conns,
                    &ping_response,
                    &tx,
                )
                .await;

                assert_eq!(client_manager.active_addr(handle), None);
                assert!(!client_manager.alive(handle));
                assert_eq!(
                    client_manager.peer_input_readiness(handle),
                    Some((false, false, false, 0))
                );
                assert!(conns.lock().await.is_empty());
                assert!(!ping_response.borrow().contains(&addr));
                let (event_handle, event) = rx.recv().await.expect("readiness reset event");
                assert_eq!(event_handle, handle);
                assert!(
                    matches!(
                        event,
                        ProtoEvent::Readiness {
                            keyboard_ready: false,
                            pointer_ready: false,
                            session_epoch: 0,
                        }
                    ),
                    "unexpected event: {event:?}"
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_failure_preserves_replacement_connection_and_heartbeat() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let addr = "127.0.0.1:4243".parse().unwrap();
        manager.set_active_addr(handle, Some(addr));
        manager.set_alive(handle, true);
        let old: Arc<dyn Conn + Send + Sync> =
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let new: Arc<dyn Conn + Send + Sync> =
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let old_entry = ActiveConnection::new(old.clone(), CancellationToken::new());
        let old_tasks = old_entry.tasks.clone();
        let new_entry = ActiveConnection::new(new.clone(), CancellationToken::new());
        let new_tasks = new_entry.tasks.clone();
        let conns = Mutex::new(HashMap::from([(addr, old_entry)]));
        conns.lock().await.insert(addr, new_entry);
        assert!(old_tasks.is_cancelled());
        let responses = RefCell::new(HashSet::from([addr]));
        let (tx, _rx) = channel();
        fail_connection(&manager, handle, addr, &old, &conns, &responses, &tx).await;
        assert!(manager.alive(handle));
        assert_eq!(manager.active_addr(handle), Some(addr));
        assert!(responses.borrow().contains(&addr));
        assert!(!new_tasks.is_cancelled());
        assert!(Arc::ptr_eq(
            &conns.lock().await.get(&addr).unwrap().conn,
            &new
        ));
    }

    #[test]
    fn peer_fingerprint_matching_enforces_pinning_and_case_insensitivity() {
        let peer_a_fp = "aa:bb:cc:dd:ee:ff";
        let peer_b_fp = "11:22:33:44:55:66";
        let unknown_fp = "99:88:77:66:55:44";

        // Empty authorized_keys fails closed.
        let empty = HashMap::new();
        assert!(!is_authorized_peer_fingerprint(
            peer_a_fp,
            &empty,
            &PeerIdentity::default()
        ));

        let authorized = HashMap::from([
            (peer_a_fp.to_uppercase(), "peer-a".to_owned()),
            (peer_b_fp.to_owned(), "left".to_owned()),
        ]);

        // Hostname-bound client accepts its own fingerprint (case-insensitively)
        // and rejects another authorized peer's fingerprint.
        let peer_a = PeerIdentity {
            hostname: Some("peer-a".to_owned()),
            switch_target: None,
        };
        assert!(is_authorized_peer_fingerprint(
            peer_a_fp,
            &authorized,
            &peer_a
        ));
        assert!(!is_authorized_peer_fingerprint(
            peer_b_fp,
            &authorized,
            &peer_a
        ));
        assert!(!is_authorized_peer_fingerprint(
            unknown_fp,
            &authorized,
            &peer_a
        ));

        // Switch-target-bound client accepts its matching fingerprint and rejects others.
        let peer_b = PeerIdentity {
            hostname: Some("unmapped-host".to_owned()),
            switch_target: Some("left".to_owned()),
        };
        assert!(is_authorized_peer_fingerprint(
            peer_b_fp,
            &authorized,
            &peer_b
        ));
        assert!(!is_authorized_peer_fingerprint(
            peer_a_fp,
            &authorized,
            &peer_b
        ));

        // Unmapped client accepts any authorized key, but rejects unknown keys.
        let unmapped = PeerIdentity {
            hostname: Some("unmapped-host".to_owned()),
            switch_target: None,
        };
        assert!(is_authorized_peer_fingerprint(
            peer_a_fp,
            &authorized,
            &unmapped
        ));
        assert!(is_authorized_peer_fingerprint(
            peer_b_fp,
            &authorized,
            &unmapped
        ));
        assert!(!is_authorized_peer_fingerprint(
            unknown_fp,
            &authorized,
            &unmapped
        ));
    }

    async fn run_dtls_connect_attempt(
        server_cert: Certificate,
        client_cert: Certificate,
        authorized_keys: AuthorizedKeys,
        peer_identity: PeerIdentity,
    ) -> (
        Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)>,
        SocketAddr,
        SocketAddr,
    ) {
        let server_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = server_socket.local_addr().unwrap();
        let attempt = spawn_local(connect(
            server_addr,
            client_cert,
            authorized_keys,
            peer_identity,
        ));
        let mut packet = [0u8; 2048];
        let (_, client_addr) =
            timeout(Duration::from_secs(2), server_socket.peek_from(&mut packet))
                .await
                .expect("client hello timed out")
                .unwrap();
        server_socket.connect(client_addr).await.unwrap();
        let server_cfg = Config {
            certificates: vec![server_cert],
            extended_master_secret: ExtendedMasterSecretType::Require,
            ..Default::default()
        };
        let server_task = spawn_local(DTLSConn::new(server_socket, server_cfg, false, None));
        let client_result = timeout(Duration::from_secs(3), attempt)
            .await
            .expect("dtls connect timed out")
            .unwrap();
        if let Ok((ref conn, _)) = client_result {
            let _ = timeout(Duration::from_secs(1), conn.close()).await;
        }
        if let Ok(Ok(Ok(server_conn))) = timeout(Duration::from_secs(1), server_task).await {
            let _ = timeout(Duration::from_secs(1), server_conn.close()).await;
        }
        (client_result, server_addr, client_addr)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn connect_accepts_matching_pinned_server_certificate() {
        LocalSet::new()
            .run_until(async {
                let server_cert = Certificate::generate_self_signed(["server".to_owned()]).unwrap();
                let client_cert = Certificate::generate_self_signed(["client".to_owned()]).unwrap();
                let server_fp = crypto::certificate_fingerprint(&server_cert);
                let authorized_keys = Arc::new(RwLock::new(HashMap::from([(
                    server_fp.to_uppercase(),
                    "peer-host".to_owned(),
                )])));
                let peer = PeerIdentity {
                    hostname: Some("peer-host".to_owned()),
                    switch_target: None,
                };

                let (result, server_addr, _) =
                    run_dtls_connect_attempt(server_cert, client_cert, authorized_keys, peer).await;

                match result {
                    Ok((_, connected_addr)) => assert_eq!(connected_addr, server_addr),
                    Err((_, error)) => panic!("expected pinned handshake to succeed, got {error}"),
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn connect_rejects_unpinned_server_certificate_and_releases_socket() {
        LocalSet::new()
            .run_until(async {
                let server_cert = Certificate::generate_self_signed(["mitm".to_owned()]).unwrap();
                let other_cert = Certificate::generate_self_signed(["other".to_owned()]).unwrap();
                let client_cert = Certificate::generate_self_signed(["client".to_owned()]).unwrap();
                let other_fp = crypto::certificate_fingerprint(&other_cert);
                let authorized_keys = Arc::new(RwLock::new(HashMap::from([(
                    other_fp,
                    "peer-host".to_owned(),
                )])));
                let peer = PeerIdentity {
                    hostname: Some("peer-host".to_owned()),
                    switch_target: None,
                };

                let (result, _, client_addr) =
                    run_dtls_connect_attempt(server_cert, client_cert, authorized_keys, peer).await;

                assert!(
                    matches!(
                        result,
                        Err((
                            _,
                            LanMouseConnectionError::Dtls(
                                webrtc_dtls::Error::ErrVerifyDataMismatch
                            )
                        ))
                    ),
                    "expected DTLS verification failure"
                );

                timeout(Duration::from_secs(1), async {
                    loop {
                        match UdpSocket::bind(client_addr).await {
                            Ok(socket) => break socket,
                            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                                tokio::task::yield_now().await
                            }
                            Err(error) => panic!("socket reuse failed: {error}"),
                        }
                    }
                })
                .await
                .expect("failed verification retained its UDP socket");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn connect_respects_live_authorized_keys_updates() {
        LocalSet::new()
            .run_until(async {
                let server_cert = Certificate::generate_self_signed(["server".to_owned()]).unwrap();
                let client_cert = Certificate::generate_self_signed(["client".to_owned()]).unwrap();
                let server_fp = crypto::certificate_fingerprint(&server_cert);
                let authorized_keys = Arc::new(RwLock::new(HashMap::new()));
                let peer = PeerIdentity {
                    hostname: Some("peer-host".to_owned()),
                    switch_target: None,
                };

                // Empty authorized_keys fails closed.
                let (rejected, _, _) = run_dtls_connect_attempt(
                    server_cert.clone(),
                    client_cert.clone(),
                    authorized_keys.clone(),
                    peer.clone(),
                )
                .await;
                assert!(matches!(
                    rejected,
                    Err((
                        _,
                        LanMouseConnectionError::Dtls(webrtc_dtls::Error::ErrVerifyDataMismatch)
                    ))
                ));

                // Adding the server's fingerprint live allows the next handshake to succeed.
                authorized_keys
                    .write()
                    .unwrap()
                    .insert(server_fp, "peer-host".to_owned());
                let (accepted, server_addr, _) =
                    run_dtls_connect_attempt(server_cert, client_cert, authorized_keys, peer).await;
                match accepted {
                    Ok((_, connected_addr)) => assert_eq!(connected_addr, server_addr),
                    Err((_, error)) => {
                        panic!("expected handshake after live key update to succeed, got {error}")
                    }
                }
            })
            .await;
    }
}
