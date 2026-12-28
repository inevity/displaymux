use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{Arc, RwLock},
    time::Duration,
};

use lan_mouse_clipboard::{
    AuthenticatedPeer, AuthoritySessionId, AuthorizedPeers, CLIPBOARD_TEXT_V1,
    CertificateFingerprint, ClipboardHello, ClipboardReason, ConnectionId, FrameMetadata, HostId,
    MessageType, NegotiatedPeer, PeerFence, PeerRegistry, ProcessSessionId, RegistrationOutcome,
    TlsIdentity, TransportError, TransportHandle, WireMessage, authenticate_alpn,
    authenticate_hello, authenticate_peer_certificates, client_config, clipboard_server_name,
    encode_message, read_frame, run_writer, server_config, spawn_reader, transport_queues,
    write_frame,
};
use lan_mouse_ipc::SwitchHost;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tokio_util::sync::CancellationToken;

use crate::config::ConfigClient;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_BUDGET: Duration = Duration::from_secs(10);
const TRANSFER_BUDGET: Duration = Duration::from_secs(10);
const RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const PER_PEER_EVENT_CLASSES: usize = 10;
const FIXED_EVENT_CLASSES: usize = 2;

#[derive(Clone, Debug)]
pub(crate) enum PeerEndpoint {
    Ip(SocketAddr),
    Hostname(String, u16),
}

impl PeerEndpoint {
    async fn connect(&self) -> Result<TcpStream, EstablishError> {
        let connect = async {
            match self {
                Self::Ip(address) => TcpStream::connect(address).await,
                Self::Hostname(hostname, port) => {
                    TcpStream::connect((hostname.as_str(), *port)).await
                }
            }
        };
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| EstablishError::Timeout)?
            .map_err(EstablishError::Io)?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ClipboardPeerConfig {
    pub(crate) host_id: HostId,
    pub(crate) fingerprint: CertificateFingerprint,
    pub(crate) endpoints: Vec<PeerEndpoint>,
}

pub(crate) fn configured_peers(
    clients: Vec<ConfigClient>,
    authorized_fingerprints: &HashMap<String, String>,
) -> (Vec<ClipboardPeerConfig>, AuthorizedPeers) {
    let mut peer_by_host = HashMap::<HostId, ClipboardPeerConfig>::new();
    let mut authorized = Vec::new();

    for client in clients {
        let (Some(target), Some(hostname)) = (client.switch_target, client.hostname.as_ref())
        else {
            continue;
        };
        let canonical_host = HostId::from(target.to_string());
        let fingerprint = authorized_fingerprints
            .iter()
            .find_map(|(fingerprint, description)| {
                (description == hostname || description == canonical_host.as_str())
                    .then(|| CertificateFingerprint::parse(fingerprint).ok())
                    .flatten()
            });
        let Some(fingerprint) = fingerprint else {
            tracing::debug!(
                event = "clipboard_backend_unavailable",
                host = %canonical_host,
                reason = ClipboardReason::CapabilityMissing.code(),
                "clipboard peer has no canonical authorized fingerprint mapping"
            );
            continue;
        };

        let mut endpoints = client
            .ips
            .iter()
            .copied()
            .map(|ip| PeerEndpoint::Ip(SocketAddr::new(ip, client.port)))
            .collect::<Vec<_>>();
        endpoints.push(PeerEndpoint::Hostname(hostname.clone(), client.port));
        let peer = ClipboardPeerConfig {
            host_id: canonical_host.clone(),
            fingerprint,
            endpoints,
        };
        authorized.push((fingerprint, canonical_host.clone()));
        peer_by_host.insert(canonical_host, peer);
    }

    let mut peers = peer_by_host.into_values().collect::<Vec<_>>();
    peers.sort_by(|left, right| left.host_id.cmp(&right.host_id));
    (peers, AuthorizedPeers::new(authorized))
}

#[derive(Clone)]
pub(crate) enum ClipboardTransportRole {
    Authority {
        authority_session_id: AuthoritySessionId,
    },
    Peer {
        authority_session_id: Arc<RwLock<Option<AuthoritySessionId>>>,
    },
}

#[derive(Clone)]
pub(crate) struct ClipboardTransportConfig {
    pub(crate) enabled: bool,
    pub(crate) local_host: HostId,
    pub(crate) process_session_id: ProcessSessionId,
    pub(crate) max_bytes: usize,
    pub(crate) capabilities: u64,
    pub(crate) port: u16,
    pub(crate) identity: TlsIdentity,
    pub(crate) peers: Vec<ClipboardPeerConfig>,
    pub(crate) authorized_peers: AuthorizedPeers,
    pub(crate) role: ClipboardTransportRole,
}

pub(crate) enum ClipboardTransportEvent {
    Connected {
        peer: NegotiatedPeer,
        outbound: TransportHandle,
    },
    Disconnected {
        host_id: HostId,
        process_session_id: ProcessSessionId,
        connection_id: ConnectionId,
    },
    Message {
        host_id: HostId,
        process_session_id: ProcessSessionId,
        connection_id: ConnectionId,
        message: WireMessage,
    },
}

pub(crate) struct ClipboardTransport {
    event_rx: mpsc::Receiver<ClipboardTransportEvent>,
    cancellation: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl ClipboardTransport {
    pub(crate) fn start(config: ClipboardTransportConfig) -> Self {
        let event_capacity = FIXED_EVENT_CLASSES.saturating_add(
            config
                .peers
                .len()
                .max(1)
                .saturating_mul(PER_PEER_EVENT_CLASSES),
        );
        let (event_tx, event_rx) = mpsc::channel(event_capacity);
        let cancellation = CancellationToken::new();
        let task = config
            .enabled
            .then(|| tokio::task::spawn_local(run_manager(config, event_tx, cancellation.clone())));
        Self {
            event_rx,
            cancellation,
            task,
        }
    }

    pub(crate) async fn event(&mut self) -> Option<ClipboardTransportEvent> {
        self.event_rx.recv().await
    }

    pub(crate) fn shutdown(&mut self) {
        self.cancellation.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for ClipboardTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct RawConnection {
    authenticated_peer: AuthenticatedPeer,
    hello: ClipboardHello,
    stream: TlsStream<TcpStream>,
    reconnect: Option<oneshot::Sender<()>>,
}

enum ManagerEvent {
    Connection(RawConnection),
    Ended {
        host_id: HostId,
        connection_id: ConnectionId,
    },
}

struct ActiveConnection {
    process_session_id: ProcessSessionId,
    connection_id: ConnectionId,
    outbound: TransportHandle,
    cancellation: CancellationToken,
    reconnect: Option<oneshot::Sender<()>>,
}

async fn run_manager(
    config: ClipboardTransportConfig,
    event_tx: mpsc::Sender<ClipboardTransportEvent>,
    cancellation: CancellationToken,
) {
    let manager_capacity = config.peers.len().max(1).saturating_mul(2);
    let (manager_tx, mut manager_rx) = mpsc::channel(manager_capacity);
    match &config.role {
        ClipboardTransportRole::Authority { .. } => {
            for peer in config.peers.clone() {
                tokio::task::spawn_local(run_connector(
                    peer,
                    config.identity.clone(),
                    config.local_host.clone(),
                    config.process_session_id,
                    config.capabilities,
                    config.max_bytes,
                    manager_tx.clone(),
                    cancellation.child_token(),
                ));
            }
        }
        ClipboardTransportRole::Peer { .. } => {
            tokio::task::spawn_local(run_listener(
                config.port,
                config.identity.clone(),
                config.authorized_peers.clone(),
                config.local_host.clone(),
                config.process_session_id,
                config.capabilities,
                config.max_bytes,
                manager_tx.clone(),
                cancellation.child_token(),
            ));
        }
    }

    let mut registry = PeerRegistry::default();
    let mut active = HashMap::<HostId, ActiveConnection>::new();
    loop {
        tokio::select! {
            _ = cancellation.cancelled() => break,
            event = manager_rx.recv() => {
                let Some(event) = event else { break };
                match event {
                    ManagerEvent::Connection(raw) => {
                        let outcome = registry.register(
                            &raw.authenticated_peer,
                            &raw.hello,
                            config.max_bytes,
                        );
                        let peer = match outcome {
                            Ok(RegistrationOutcome::Accepted(peer)) => peer,
                            Ok(RegistrationOutcome::Replaced { peer, .. }) => {
                                if let Some(previous) = active.remove(&peer.host_id) {
                                    previous.outbound.shutdown();
                                    previous.cancellation.cancel();
                                    if let Some(reconnect) = previous.reconnect {
                                        let _ = reconnect.send(());
                                    }
                                }
                                peer
                            }
                            Ok(RegistrationOutcome::DuplicateRejected { .. }) | Err(_) => {
                                if let Some(reconnect) = raw.reconnect {
                                    let _ = reconnect.send(());
                                }
                                continue;
                            }
                        };
                        let (outbound, connection_cancellation) = start_connection(
                            raw.stream,
                            peer.clone(),
                            config.role.clone(),
                            config.local_host.clone(),
                            config.process_session_id,
                            config.max_bytes,
                            manager_tx.clone(),
                            event_tx.clone(),
                        );
                        if event_tx.try_send(ClipboardTransportEvent::Connected {
                            peer: peer.clone(),
                            outbound: outbound.clone(),
                        }).is_err() {
                            outbound.shutdown();
                            connection_cancellation.cancel();
                            if let Some(reconnect) = raw.reconnect {
                                let _ = reconnect.send(());
                            }
                            continue;
                        }
                        active.insert(peer.host_id.clone(), ActiveConnection {
                            process_session_id: peer.process_session_id,
                            connection_id: peer.connection_id,
                            outbound,
                            cancellation: connection_cancellation,
                            reconnect: raw.reconnect,
                        });
                    }
                    ManagerEvent::Ended { host_id, connection_id } => {
                        if active.get(&host_id).is_some_and(|connection| {
                            connection.connection_id == connection_id
                        }) {
                            let connection = active.remove(&host_id).expect("active checked");
                            registry.unregister(&host_id, connection_id);
                            let _ = event_tx.try_send(ClipboardTransportEvent::Disconnected {
                                host_id,
                                process_session_id: connection.process_session_id,
                                connection_id,
                            });
                            if let Some(reconnect) = connection.reconnect {
                                let _ = reconnect.send(());
                            }
                        }
                    }
                }
            }
        }
    }
    for (_, connection) in active {
        connection.outbound.shutdown();
        connection.cancellation.cancel();
        if let Some(reconnect) = connection.reconnect {
            let _ = reconnect.send(());
        }
    }
}

fn start_connection(
    stream: TlsStream<TcpStream>,
    peer: NegotiatedPeer,
    role: ClipboardTransportRole,
    local_host: HostId,
    local_process_session_id: ProcessSessionId,
    max_bytes: usize,
    manager_tx: mpsc::Sender<ManagerEvent>,
    event_tx: mpsc::Sender<ClipboardTransportEvent>,
) -> (TransportHandle, CancellationToken) {
    let (reader, mut writer) = tokio::io::split(stream);
    let (outbound, mut outbound_rx) = transport_queues();
    let cancellation = CancellationToken::new();
    let reader_cancellation = cancellation.child_token();
    let validator = metadata_validator(
        role.clone(),
        peer.clone(),
        local_host,
        local_process_session_id,
    );
    let (mut inbound, mut reader_task) = spawn_reader(
        reader,
        peer.effective_max_bytes.unwrap_or(max_bytes),
        TRANSFER_BUDGET,
        reader_cancellation,
        validator,
    );
    let mut writer_task = tokio::spawn(async move {
        run_writer(
            &mut writer,
            &mut outbound_rx,
            peer.effective_max_bytes.unwrap_or(max_bytes),
            TRANSFER_BUDGET,
        )
        .await
    });
    let connection_id = peer.connection_id;
    let host_id = peer.host_id.clone();
    let process_session_id = peer.process_session_id;
    let task_cancellation = cancellation.clone();
    tokio::task::spawn_local(async move {
        loop {
            tokio::select! {
                _ = task_cancellation.cancelled() => break,
                result = &mut reader_task => {
                    if let Ok(Err(error)) = result {
                        tracing::debug!(
                            event = "clipboard_transfer_rejected",
                            host = %host_id,
                            reason = error.reason().code(),
                            "clipboard reader stopped"
                        );
                    }
                    break;
                }
                result = &mut writer_task => {
                    if let Ok(Err(error)) = result {
                        tracing::debug!(
                            event = "clipboard_transfer_rejected",
                            host = %host_id,
                            reason = error.reason().code(),
                            "clipboard writer stopped"
                        );
                    }
                    break;
                }
                message = inbound.control_rx.recv() => {
                    let Some(message) = message else { break };
                    if !accept_authority_state(&role, process_session_id, &message) {
                        break;
                    }
                    if event_tx.try_send(ClipboardTransportEvent::Message {
                        host_id: host_id.clone(),
                        process_session_id,
                        connection_id,
                        message,
                    }).is_err() {
                        break;
                    }
                }
                payload = inbound.payload_rx.recv() => {
                    let Some(payload) = payload else { break };
                    let message = match &role {
                        ClipboardTransportRole::Authority { .. } => WireMessage::SnapshotOffer(payload),
                        ClipboardTransportRole::Peer { .. } => WireMessage::SnapshotDeliver(payload),
                    };
                    if event_tx.try_send(ClipboardTransportEvent::Message {
                        host_id: host_id.clone(),
                        process_session_id,
                        connection_id,
                        message,
                    }).is_err() {
                        break;
                    }
                }
            }
        }
        task_cancellation.cancel();
        reader_task.abort();
        writer_task.abort();
        let _ = manager_tx
            .send(ManagerEvent::Ended {
                host_id,
                connection_id,
            })
            .await;
    });
    (outbound, cancellation)
}

fn metadata_validator(
    role: ClipboardTransportRole,
    peer: NegotiatedPeer,
    local_host: HostId,
    local_process_session_id: ProcessSessionId,
) -> impl Fn(&FrameMetadata) -> Result<(), TransportError> + Send + Sync + 'static {
    move |metadata| match &role {
        ClipboardTransportRole::Authority {
            authority_session_id,
        } => {
            let fence = PeerFence {
                authority_session_id: *authority_session_id,
                host_id: peer.host_id.clone(),
                process_session_id: peer.process_session_id,
                connection_id: peer.connection_id,
            };
            match metadata.message_type {
                MessageType::SnapshotOffer => fence.validate_source_metadata(metadata),
                MessageType::PrepareResult | MessageType::ApplyResult => {
                    fence.validate_target_metadata(metadata)
                }
                MessageType::ProtocolError => Ok(()),
                _ => Err(TransportError::AuthenticatedHostMismatch),
            }
        }
        ClipboardTransportRole::Peer {
            authority_session_id,
        } => validate_authority_metadata(
            metadata,
            authority_session_id,
            &local_host,
            local_process_session_id,
        ),
    }
}

fn validate_authority_metadata(
    metadata: &FrameMetadata,
    authority_session: &RwLock<Option<AuthoritySessionId>>,
    local_host: &HostId,
    local_process_session_id: ProcessSessionId,
) -> Result<(), TransportError> {
    if matches!(metadata.message_type, MessageType::AuthorityState) {
        return Ok(());
    }
    if matches!(metadata.message_type, MessageType::ProtocolError) {
        return Ok(());
    }
    let authority_session_id = authority_session
        .read()
        .expect("authority session lock poisoned")
        .ok_or(TransportError::StaleAuthoritySession)?;
    let handoff_id = metadata.handoff_id.ok_or(TransportError::MissingIdentity)?;
    if handoff_id.authority_session_id != authority_session_id {
        return Err(TransportError::StaleAuthoritySession);
    }
    if matches!(
        metadata.message_type,
        MessageType::PrepareTarget | MessageType::OwnershipActivated | MessageType::SnapshotDeliver
    ) {
        if metadata
            .target_token
            .as_ref()
            .is_none_or(|token| token.owner_host_id != *local_host)
        {
            return Err(TransportError::AuthenticatedHostMismatch);
        }
        if metadata.target_process_session_id != Some(local_process_session_id) {
            return Err(TransportError::StalePeerSession);
        }
    }
    Ok(())
}

fn accept_authority_state(
    role: &ClipboardTransportRole,
    peer_process_session_id: ProcessSessionId,
    message: &WireMessage,
) -> bool {
    let ClipboardTransportRole::Peer {
        authority_session_id,
    } = role
    else {
        return true;
    };
    let WireMessage::AuthorityState(state) = message else {
        return true;
    };
    if state.authority_process_session_id != peer_process_session_id {
        return false;
    }
    let session = state.current_token.authority_session_id;
    if state.active_handoff.as_ref().is_some_and(|handoff| {
        handoff.handoff_id.authority_session_id != session
            || handoff.source_token.authority_session_id != session
            || handoff.target_token.authority_session_id != session
    }) {
        return false;
    }
    *authority_session_id
        .write()
        .expect("authority session lock poisoned") = Some(session);
    true
}

async fn run_connector(
    peer: ClipboardPeerConfig,
    identity: TlsIdentity,
    local_host: HostId,
    process_session_id: ProcessSessionId,
    capabilities: u64,
    max_bytes: usize,
    manager_tx: mpsc::Sender<ManagerEvent>,
    cancellation: CancellationToken,
) {
    let config = match client_config(&identity, peer.fingerprint) {
        Ok(config) => config,
        Err(_) => {
            tracing::warn!(
                event = "clipboard_backend_unavailable",
                host = %peer.host_id,
                reason = ClipboardReason::ProtocolError.code()
            );
            return;
        }
    };
    let mut backoff = RECONNECT_INITIAL;
    loop {
        let connection = connect_peer(
            &peer,
            config.clone(),
            local_host.clone(),
            process_session_id,
            capabilities,
            max_bytes,
            &cancellation,
        )
        .await;
        match connection {
            Ok((authenticated_peer, hello, stream)) => {
                backoff = RECONNECT_INITIAL;
                let (reconnect_tx, reconnect_rx) = oneshot::channel();
                if manager_tx
                    .send(ManagerEvent::Connection(RawConnection {
                        authenticated_peer,
                        hello,
                        stream,
                        reconnect: Some(reconnect_tx),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::select! {
                    _ = cancellation.cancelled() => return,
                    _ = reconnect_rx => {}
                }
            }
            Err(error) => tracing::debug!(
                event = "clipboard_backend_unavailable",
                host = %peer.host_id,
                reason = error.reason().code(),
                "clipboard peer connection failed"
            ),
        }
        tokio::select! {
            _ = cancellation.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = backoff.saturating_mul(2).min(RECONNECT_MAX);
    }
}

async fn race_endpoint_connects<F, Fut>(
    endpoints: &[PeerEndpoint],
    cancellation: &CancellationToken,
    mut connect: F,
) -> Result<TcpStream, EstablishError>
where
    F: FnMut(PeerEndpoint) -> Fut,
    Fut: std::future::Future<Output = Result<TcpStream, EstablishError>> + 'static,
{
    if endpoints.is_empty() {
        return Err(EstablishError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "clipboard peer has no endpoint",
        )));
    }
    if cancellation.is_cancelled() {
        return Err(EstablishError::Canceled);
    }

    let mut join_set = JoinSet::new();
    for endpoint in endpoints.iter().cloned() {
        join_set.spawn_local(connect(endpoint));
    }

    let mut last_error = None;
    loop {
        let next = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                join_set.abort_all();
                return Err(EstablishError::Canceled);
            }
            result = join_set.join_next() => result,
        };
        let Some(result) = next else {
            break;
        };
        match result {
            Ok(Ok(stream)) => {
                join_set.abort_all();
                return Ok(stream);
            }
            Ok(Err(error)) => {
                last_error = Some(error);
            }
            Err(error) if error.is_cancelled() => {}
            Err(error) => {
                last_error = Some(EstablishError::Io(io::Error::other(error)));
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        EstablishError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "clipboard peer has no endpoint",
        ))
    }))
}

async fn connect_any_endpoint(
    endpoints: &[PeerEndpoint],
    cancellation: &CancellationToken,
) -> Result<TcpStream, EstablishError> {
    race_endpoint_connects(endpoints, cancellation, |endpoint| async move {
        endpoint.connect().await
    })
    .await
}

async fn connect_peer(
    peer: &ClipboardPeerConfig,
    config: Arc<rustls::ClientConfig>,
    local_host: HostId,
    process_session_id: ProcessSessionId,
    capabilities: u64,
    max_bytes: usize,
    cancellation: &CancellationToken,
) -> Result<(AuthenticatedPeer, ClipboardHello, TlsStream<TcpStream>), EstablishError> {
    let stream = connect_any_endpoint(&peer.endpoints, cancellation).await?;
    let connector = TlsConnector::from(config);
    let stream = tokio::time::timeout(
        HANDSHAKE_BUDGET,
        connector.connect(clipboard_server_name(), stream),
    )
    .await
    .map_err(|_| EstablishError::Timeout)??;
    authenticate_alpn(stream.get_ref().1.alpn_protocol())?;
    let authenticated_peer = AuthenticatedPeer {
        host_id: peer.host_id.clone(),
        fingerprint: peer.fingerprint,
    };
    let stream = TlsStream::Client(stream);
    let (stream, hello) = exchange_hello(
        stream,
        &authenticated_peer,
        local_host,
        process_session_id,
        capabilities,
        max_bytes,
        cancellation,
    )
    .await?;
    Ok((authenticated_peer, hello, stream))
}

async fn run_listener(
    port: u16,
    identity: TlsIdentity,
    authorized_peers: AuthorizedPeers,
    local_host: HostId,
    process_session_id: ProcessSessionId,
    capabilities: u64,
    max_bytes: usize,
    manager_tx: mpsc::Sender<ManagerEvent>,
    cancellation: CancellationToken,
) {
    let config = match server_config(&identity, authorized_peers.clone()) {
        Ok(config) => config,
        Err(_) => {
            tracing::warn!(
                event = "clipboard_backend_unavailable",
                reason = ClipboardReason::ProtocolError.code()
            );
            return;
        }
    };
    let listener = match TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(_) => {
            tracing::warn!(
                event = "clipboard_backend_unavailable",
                reason = ClipboardReason::ChannelUnavailable.code()
            );
            return;
        }
    };
    run_listener_on(
        listener,
        config,
        authorized_peers,
        local_host,
        process_session_id,
        capabilities,
        max_bytes,
        manager_tx,
        cancellation,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_listener_on(
    listener: TcpListener,
    config: Arc<rustls::ServerConfig>,
    authorized_peers: AuthorizedPeers,
    local_host: HostId,
    process_session_id: ProcessSessionId,
    capabilities: u64,
    max_bytes: usize,
    manager_tx: mpsc::Sender<ManagerEvent>,
    cancellation: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = cancellation.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            continue;
        };
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(
                event = "clipboard_connection_rejected",
                reason = ClipboardReason::ChannelUnavailable.code(),
                %error,
                "failed to enable TCP_NODELAY on inbound clipboard socket"
            );
            continue;
        }
        let acceptor = TlsAcceptor::from(config.clone());
        let authorized_peers = authorized_peers.clone();
        let local_host = local_host.clone();
        let manager_tx = manager_tx.clone();
        let cancellation = cancellation.child_token();
        tokio::task::spawn_local(async move {
            let result = async {
                let stream = tokio::time::timeout(HANDSHAKE_BUDGET, acceptor.accept(stream))
                    .await
                    .map_err(|_| EstablishError::Timeout)??;
                authenticate_alpn(stream.get_ref().1.alpn_protocol())?;
                let authenticated_peer = authenticate_peer_certificates(
                    stream.get_ref().1.peer_certificates(),
                    &authorized_peers,
                )?;
                let stream = TlsStream::Server(stream);
                let (stream, hello) = exchange_hello(
                    stream,
                    &authenticated_peer,
                    local_host,
                    process_session_id,
                    capabilities,
                    max_bytes,
                    &cancellation,
                )
                .await?;
                Ok::<_, EstablishError>((authenticated_peer, hello, stream))
            }
            .await;
            if let Ok((authenticated_peer, hello, stream)) = result {
                let _ = manager_tx
                    .send(ManagerEvent::Connection(RawConnection {
                        authenticated_peer,
                        hello,
                        stream,
                        reconnect: None,
                    }))
                    .await;
            }
        });
    }
}

async fn exchange_hello(
    mut stream: TlsStream<TcpStream>,
    authenticated_peer: &AuthenticatedPeer,
    local_host: HostId,
    process_session_id: ProcessSessionId,
    capabilities: u64,
    max_bytes: usize,
    cancellation: &CancellationToken,
) -> Result<(TlsStream<TcpStream>, ClipboardHello), EstablishError> {
    let hello = WireMessage::ClipboardHello(ClipboardHello {
        host_id: local_host,
        process_session_id,
        offered_capabilities: capabilities,
        max_receive_bytes: u64::try_from(max_bytes).map_err(|_| EstablishError::InvalidLimit)?,
    });
    let frame = encode_message(&hello, max_bytes)?;
    write_frame(&mut stream, &frame, HANDSHAKE_BUDGET, cancellation).await?;
    let peer_hello =
        match read_frame(&mut stream, max_bytes, HANDSHAKE_BUDGET, cancellation).await? {
            WireMessage::ClipboardHello(hello) => hello,
            _ => return Err(EstablishError::MissingHello),
        };
    authenticate_hello(authenticated_peer, &peer_hello)?;
    Ok((stream, peer_hello))
}

#[derive(Debug, thiserror::Error)]
enum EstablishError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] lan_mouse_clipboard::FrameError),
    #[error(transparent)]
    Tls(#[from] lan_mouse_clipboard::TlsError),
    #[error("clipboard handshake timed out")]
    Timeout,
    #[error("clipboard connection canceled")]
    Canceled,
    #[error("clipboard peer did not send hello first")]
    MissingHello,
    #[error("clipboard maximum is not representable on the wire")]
    InvalidLimit,
}

impl EstablishError {
    fn reason(&self) -> ClipboardReason {
        match self {
            Self::Io(_) => ClipboardReason::ChannelUnavailable,
            Self::Frame(error) => error.reason(),
            Self::Tls(_) | Self::MissingHello => ClipboardReason::ProtocolError,
            Self::Timeout => ClipboardReason::TransferTimeout,
            Self::Canceled => ClipboardReason::Canceled,
            Self::InvalidLimit => ClipboardReason::Oversize,
        }
    }
}

pub(crate) fn text_v1_capability(backend_ready: bool) -> u64 {
    if backend_ready { CLIPBOARD_TEXT_V1 } else { 0 }
}

pub(crate) fn host_id(host: SwitchHost) -> HostId {
    HostId::from(host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashSet, net::IpAddr};

    fn client(hostname: &str, target: SwitchHost) -> ConfigClient {
        ConfigClient {
            ips: HashSet::from([IpAddr::from([127, 0, 0, 1])]),
            hostname: Some(hostname.to_string()),
            port: 4242,
            pos: lan_mouse_ipc::Position::Left,
            active: true,
            switch_target: Some(target),
        }
    }

    #[test]
    fn configured_fingerprint_label_maps_to_canonical_switch_host() {
        let fingerprint = "00:01:02:03:04:05:06:07:08:09:0a:0b:0c:0d:0e:0f:10:11:12:13:14:15:16:17:18:19:1a:1b:1c:1d:1e:1f";
        let authorized = HashMap::from([(fingerprint.to_string(), "win-desktop".to_string())]);

        let (peers, authorized_peers) =
            configured_peers(vec![client("win-desktop", SwitchHost::Left)], &authorized);

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].host_id, HostId::from("left"));
        assert_eq!(
            authorized_peers.host_for(CertificateFingerprint::parse(fingerprint).unwrap()),
            Some(HostId::from("left"))
        );
    }

    #[test]
    fn unmatched_fingerprint_is_not_authorized_for_clipboard() {
        let (peers, authorized_peers) = configured_peers(
            vec![client("win-desktop", SwitchHost::Left)],
            &HashMap::new(),
        );

        assert!(peers.is_empty());
        assert!(
            authorized_peers
                .host_for(CertificateFingerprint::from_certificate(b"unknown"))
                .is_none()
        );
    }

    #[test]
    fn capability_is_absent_until_native_backend_is_ready() {
        assert_eq!(text_v1_capability(false), 0);
        assert_eq!(text_v1_capability(true), CLIPBOARD_TEXT_V1);
    }

    #[test]
    fn establishment_failures_map_to_stable_public_reasons() {
        assert_eq!(
            EstablishError::Timeout.reason(),
            ClipboardReason::TransferTimeout
        );
        assert_eq!(EstablishError::Canceled.reason(), ClipboardReason::Canceled);
        assert_eq!(
            EstablishError::MissingHello.reason(),
            ClipboardReason::ProtocolError
        );
        assert_eq!(
            EstablishError::InvalidLimit.reason(),
            ClipboardReason::Oversize
        );
    }

    fn test_identity(name: &str) -> TlsIdentity {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed([name.to_string()]).unwrap();
        TlsIdentity::new(
            vec![cert.der().to_owned()],
            Arc::<[u8]>::from(key_pair.serialize_der()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn client_and_server_sockets_enable_tcp_nodelay() {
        // Verify direct PeerEndpoint::connect enables TCP_NODELAY for Ip and Hostname endpoints.
        let raw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raw_addr = raw_listener.local_addr().unwrap();

        let (done_tx, done_rx) = oneshot::channel::<()>();
        let accept_task = tokio::spawn(async move {
            let _first = raw_listener.accept().await.unwrap();
            let _second = raw_listener.accept().await.unwrap();
            let _ = done_rx.await;
        });

        let ip_stream = PeerEndpoint::Ip(raw_addr).connect().await.unwrap();
        assert!(ip_stream.nodelay().unwrap());

        let host_stream = PeerEndpoint::Hostname("127.0.0.1".to_string(), raw_addr.port())
            .connect()
            .await
            .unwrap();
        assert!(host_stream.nodelay().unwrap());
        let _ = done_tx.send(());
        accept_task.await.unwrap();

        // Verify end-to-end client (connect_peer) and server (run_listener_on) TLS sockets
        // both have TCP_NODELAY enabled on their underlying TcpStream.
        let server_identity = test_identity("server");
        let client_identity = test_identity("left");
        let server_authorized =
            AuthorizedPeers::new([(client_identity.fingerprint(), HostId::from("left"))]);
        let server_tls = server_config(&server_identity, server_authorized.clone()).unwrap();
        let client_tls = client_config(&client_identity, server_identity.fingerprint()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (manager_tx, mut manager_rx) = mpsc::channel(4);
        let cancellation = CancellationToken::new();

        let peer = ClipboardPeerConfig {
            host_id: HostId::from("server"),
            fingerprint: server_identity.fingerprint(),
            endpoints: vec![PeerEndpoint::Ip(addr)],
        };

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let listener_cancel = cancellation.clone();
                let listener_task = tokio::task::spawn_local(run_listener_on(
                    listener,
                    server_tls,
                    server_authorized,
                    HostId::from("server"),
                    ProcessSessionId::new(1),
                    CLIPBOARD_TEXT_V1,
                    64 * 1024,
                    manager_tx,
                    listener_cancel,
                ));

                let (_peer, _hello, client_stream) = connect_peer(
                    &peer,
                    client_tls,
                    HostId::from("left"),
                    ProcessSessionId::new(2),
                    CLIPBOARD_TEXT_V1,
                    64 * 1024,
                    &cancellation,
                )
                .await
                .unwrap();

                assert!(
                    client_stream.get_ref().0.nodelay().unwrap(),
                    "client clipboard socket should have TCP_NODELAY enabled"
                );

                let server_event = tokio::time::timeout(Duration::from_secs(5), manager_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                match server_event {
                    ManagerEvent::Connection(raw) => {
                        assert!(
                            raw.stream.get_ref().0.nodelay().unwrap(),
                            "server clipboard socket should have TCP_NODELAY enabled"
                        );
                    }
                    _ => panic!("expected ManagerEvent::Connection"),
                }

                cancellation.cancel();
                listener_task.await.unwrap();
            })
            .await;
    }

    struct AbortCounter(Arc<std::sync::atomic::AtomicUsize>);

    impl Drop for AbortCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn empty_endpoints_returns_not_found_io_error() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let cancellation = CancellationToken::new();
                let err = connect_any_endpoint(&[], &cancellation)
                    .await
                    .expect_err("empty endpoints must fail");
                match err {
                    EstablishError::Io(io_err) => {
                        assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
                    }
                    other => panic!("expected Io(NotFound), got {other:?}"),
                }
            })
            .await;
    }

    #[tokio::test]
    async fn connect_races_past_stalled_endpoint_and_aborts_loser() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind local listener");
                let live_addr = listener.local_addr().expect("listener addr");
                let accept_task = tokio::task::spawn_local(async move { listener.accept().await });

                let stalled_addr = SocketAddr::from(([192, 0, 2, 1], 4242));
                let endpoints = vec![PeerEndpoint::Ip(stalled_addr), PeerEndpoint::Ip(live_addr)];
                let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let cancellation = CancellationToken::new();

                let started = tokio::time::Instant::now();
                let stream = race_endpoint_connects(&endpoints, &cancellation, {
                    let dropped = dropped.clone();
                    move |endpoint| {
                        let dropped = dropped.clone();
                        async move {
                            match endpoint {
                                PeerEndpoint::Ip(addr) if addr == stalled_addr => {
                                    let _guard = AbortCounter(dropped);
                                    tokio::time::timeout(
                                        CONNECT_TIMEOUT,
                                        std::future::pending::<io::Result<TcpStream>>(),
                                    )
                                    .await
                                    .map_err(|_| EstablishError::Timeout)?
                                    .map_err(EstablishError::Io)
                                }
                                other => other.connect().await,
                            }
                        }
                    }
                })
                .await
                .expect("should fail over immediately to reachable listener");
                let elapsed = started.elapsed();

                assert_eq!(stream.peer_addr().expect("peer addr"), live_addr);
                assert!(
                    elapsed < Duration::from_secs(1),
                    "failover took too long: {elapsed:?}"
                );
                let (_accepted, _) = accept_task
                    .await
                    .expect("accept task joined")
                    .expect("listener accepted");
                // Allow aborted task to drop on the local runtime.
                tokio::task::yield_now().await;
                assert_eq!(
                    dropped.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "stalled losing connect task should be aborted"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn connect_returns_timeout_when_all_endpoints_expire() {
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(5));
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let endpoints = vec![
                    PeerEndpoint::Ip(SocketAddr::from(([192, 0, 2, 1], 4242))),
                    PeerEndpoint::Ip(SocketAddr::from(([198, 51, 100, 1], 4242))),
                ];
                let cancellation = CancellationToken::new();
                let test_timeout = Duration::from_millis(50);
                let started = tokio::time::Instant::now();

                let err =
                    race_endpoint_connects(&endpoints, &cancellation, |_endpoint| async move {
                        tokio::time::timeout(
                            test_timeout,
                            std::future::pending::<io::Result<TcpStream>>(),
                        )
                        .await
                        .map_err(|_| EstablishError::Timeout)?
                        .map_err(EstablishError::Io)
                    })
                    .await
                    .expect_err("all stalled endpoints must time out");

                assert!(
                    matches!(err, EstablishError::Timeout),
                    "expected EstablishError::Timeout, got {err:?}"
                );
                let elapsed = started.elapsed();
                assert!(
                    elapsed >= test_timeout && elapsed < Duration::from_secs(1),
                    "expected concurrent timeout near {test_timeout:?}, elapsed {elapsed:?}"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn connect_cancels_promptly_and_aborts_pending_endpoints() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let endpoints = vec![
                    PeerEndpoint::Ip(SocketAddr::from(([192, 0, 2, 1], 4242))),
                    PeerEndpoint::Ip(SocketAddr::from(([198, 51, 100, 1], 4242))),
                ];
                let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let cancellation = CancellationToken::new();
                let cancel_trigger = cancellation.clone();
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    cancel_trigger.cancel();
                });

                let started = tokio::time::Instant::now();
                let err = race_endpoint_connects(&endpoints, &cancellation, {
                    let dropped = dropped.clone();
                    move |_endpoint| {
                        let dropped = dropped.clone();
                        async move {
                            let _guard = AbortCounter(dropped);
                            tokio::time::timeout(
                                CONNECT_TIMEOUT,
                                std::future::pending::<io::Result<TcpStream>>(),
                            )
                            .await
                            .map_err(|_| EstablishError::Timeout)?
                            .map_err(EstablishError::Io)
                        }
                    }
                })
                .await
                .expect_err("canceled connect must return Canceled");

                assert!(
                    matches!(err, EstablishError::Canceled),
                    "expected EstablishError::Canceled, got {err:?}"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "cancellation took too long: {:?}",
                    started.elapsed()
                );
                tokio::task::yield_now().await;
                assert_eq!(
                    dropped.load(std::sync::atomic::Ordering::SeqCst),
                    endpoints.len(),
                    "all pending connect tasks should be aborted on cancellation"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn connect_peer_succeeds_over_tls_past_unreachable_endpoint() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let make_identity = || {
                    let certified = rcgen::generate_simple_self_signed(vec![
                        "lan-mouse-clipboard.invalid".to_string(),
                    ])
                    .expect("generate self-signed cert");
                    TlsIdentity::new(
                        vec![certified.cert.der().clone()],
                        certified.key_pair.serialize_der(),
                    )
                    .expect("build tls identity")
                };

                let client_identity = make_identity();
                let server_identity = make_identity();
                let server_host = HostId::from("left");
                let client_host = HostId::from("right");
                let server_session = ProcessSessionId::new(1);
                let client_session = ProcessSessionId::new(2);

                let authorized =
                    AuthorizedPeers::new([(client_identity.fingerprint(), client_host.clone())]);
                let server_cfg =
                    server_config(&server_identity, authorized.clone()).expect("server config");
                let client_cfg = client_config(&client_identity, server_identity.fingerprint())
                    .expect("client config");

                // Reserve and immediately release a loopback port so it refuses connections.
                let closed_addr = {
                    let temp = TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind temp listener");
                    temp.local_addr().expect("temp addr")
                };
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind live tls listener");
                let live_addr = listener.local_addr().expect("live addr");

                let server_cancel = CancellationToken::new();
                let server_task = tokio::task::spawn_local({
                    let server_host = server_host.clone();
                    let server_cancel = server_cancel.clone();
                    async move {
                        let (stream, _) = listener.accept().await.expect("accept client");
                        let acceptor = TlsAcceptor::from(server_cfg);
                        let stream = acceptor.accept(stream).await.expect("tls accept");
                        authenticate_alpn(stream.get_ref().1.alpn_protocol()).expect("server alpn");
                        let auth_peer = authenticate_peer_certificates(
                            stream.get_ref().1.peer_certificates(),
                            &authorized,
                        )
                        .expect("server auth peer");
                        let (_stream, hello) = exchange_hello(
                            TlsStream::Server(stream),
                            &auth_peer,
                            server_host,
                            server_session,
                            CLIPBOARD_TEXT_V1,
                            1024,
                            &server_cancel,
                        )
                        .await
                        .expect("server exchange hello");
                        hello
                    }
                });

                let peer = ClipboardPeerConfig {
                    host_id: server_host.clone(),
                    fingerprint: server_identity.fingerprint(),
                    endpoints: vec![PeerEndpoint::Ip(closed_addr), PeerEndpoint::Ip(live_addr)],
                };
                let client_cancel = CancellationToken::new();
                let (authenticated_peer, hello, _stream) = connect_peer(
                    &peer,
                    client_cfg,
                    client_host.clone(),
                    client_session,
                    CLIPBOARD_TEXT_V1,
                    1024,
                    &client_cancel,
                )
                .await
                .expect("connect_peer should succeed on reachable endpoint");

                assert_eq!(authenticated_peer.host_id, server_host);
                assert_eq!(hello.host_id, server_host);
                assert_eq!(hello.process_session_id, server_session);

                let server_seen_hello = server_task.await.expect("server task finished");
                assert_eq!(server_seen_hello.host_id, client_host);
                assert_eq!(server_seen_hello.process_session_id, client_session);
            })
            .await;
    }

    #[tokio::test]
    async fn connect_any_endpoint_fails_over_past_unreachable_test_net_ip() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind local listener");
                let live_addr = listener.local_addr().expect("listener addr");
                let accept_task = tokio::task::spawn_local(async move { listener.accept().await });

                let endpoints = vec![
                    PeerEndpoint::Ip(SocketAddr::from(([192, 0, 2, 1], 4242))),
                    PeerEndpoint::Ip(live_addr),
                ];
                let cancellation = CancellationToken::new();
                let started = tokio::time::Instant::now();
                let stream = connect_any_endpoint(&endpoints, &cancellation)
                    .await
                    .expect("should connect to local listener immediately");
                let elapsed = started.elapsed();

                assert_eq!(stream.peer_addr().expect("peer addr"), live_addr);
                assert!(
                    elapsed < Duration::from_secs(1),
                    "expected immediate failover past stalled IP, took {elapsed:?}"
                );
                let (_accepted, _) = accept_task
                    .await
                    .expect("accept task joined")
                    .expect("listener accepted");
            })
            .await;
    }

    fn test_tls_identity() -> TlsIdentity {
        let certified =
            rcgen::generate_simple_self_signed(vec!["lan-mouse-clipboard.invalid".to_string()])
                .expect("generate self-signed cert");
        TlsIdentity::new(
            vec![certified.cert.der().clone()],
            certified.key_pair.serialize_der(),
        )
        .expect("build tls identity")
    }

    #[tokio::test]
    async fn outbound_and_inbound_clipboard_streams_enable_tcp_nodelay() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // Direct PeerEndpoint::connect check.
                let raw_listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind raw listener");
                let raw_addr = raw_listener.local_addr().expect("raw addr");
                let raw_accept =
                    tokio::task::spawn_local(async move { raw_listener.accept().await });
                let outbound = PeerEndpoint::Ip(raw_addr)
                    .connect()
                    .await
                    .expect("connect raw endpoint");
                assert!(outbound.nodelay().expect("outbound nodelay"));
                drop(outbound);
                let _ = raw_accept.await;

                // Full connect_peer + run_listener_on TLS handshake check.
                let client_identity = test_tls_identity();
                let server_identity = test_tls_identity();
                let server_host = HostId::from("left");
                let client_host = HostId::from("right");
                let server_session = ProcessSessionId::new(10);
                let client_session = ProcessSessionId::new(20);

                let authorized =
                    AuthorizedPeers::new([(client_identity.fingerprint(), client_host.clone())]);
                let server_cfg =
                    server_config(&server_identity, authorized.clone()).expect("server config");
                let client_cfg = client_config(&client_identity, server_identity.fingerprint())
                    .expect("client config");

                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind tls listener");
                let live_addr = listener.local_addr().expect("live addr");
                let (manager_tx, mut manager_rx) = mpsc::channel(4);
                let listener_cancel = CancellationToken::new();

                let listener_task = tokio::task::spawn_local(run_listener_on(
                    listener,
                    server_cfg,
                    authorized,
                    server_host.clone(),
                    server_session,
                    CLIPBOARD_TEXT_V1,
                    64 * 1024,
                    manager_tx,
                    listener_cancel.clone(),
                ));

                let peer = ClipboardPeerConfig {
                    host_id: server_host.clone(),
                    fingerprint: server_identity.fingerprint(),
                    endpoints: vec![PeerEndpoint::Ip(live_addr)],
                };
                let client_cancel = CancellationToken::new();
                let (_auth_peer, _hello, client_stream) = connect_peer(
                    &peer,
                    client_cfg,
                    client_host.clone(),
                    client_session,
                    CLIPBOARD_TEXT_V1,
                    64 * 1024,
                    &client_cancel,
                )
                .await
                .expect("connect_peer should succeed");
                assert!(client_stream.get_ref().0.nodelay().expect("client nodelay"));

                let event = tokio::time::timeout(Duration::from_secs(2), manager_rx.recv())
                    .await
                    .expect("timed out waiting for inbound connection")
                    .expect("manager channel closed");
                let ManagerEvent::Connection(raw_conn) = event else {
                    panic!("expected ManagerEvent::Connection");
                };
                assert!(
                    raw_conn
                        .stream
                        .get_ref()
                        .0
                        .nodelay()
                        .expect("inbound nodelay")
                );

                listener_cancel.cancel();
                listener_task.await.expect("listener task finished");
            })
            .await;
    }

    #[tokio::test]
    async fn loopback_tls_multi_frame_handoff_has_no_nagle_stalls() {
        use lan_mouse_clipboard::{
            ApplyResult, AuthorityState, ClipboardData, ClipboardPayload, HandoffEnvelope,
            HandoffEpoch, HandoffId, NativeGeneration, OperationResult, OwnershipEpoch,
            OwnershipToken, SnapshotId, SnapshotSequence,
        };

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let client_identity = test_tls_identity();
                let server_identity = test_tls_identity();
                let server_host = HostId::from("left");
                let client_host = HostId::from("right");
                let server_session = ProcessSessionId::new(101);
                let client_session = ProcessSessionId::new(202);
                let max_bytes = 64 * 1024;

                let authorized =
                    AuthorizedPeers::new([(client_identity.fingerprint(), client_host.clone())]);
                let server_cfg =
                    server_config(&server_identity, authorized.clone()).expect("server config");
                let client_cfg = client_config(&client_identity, server_identity.fingerprint())
                    .expect("client config");

                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind handoff listener");
                let live_addr = listener.local_addr().expect("live addr");
                let (manager_tx, mut manager_rx) = mpsc::channel(4);
                let listener_cancel = CancellationToken::new();

                let listener_task = tokio::task::spawn_local(run_listener_on(
                    listener,
                    server_cfg,
                    authorized,
                    server_host.clone(),
                    server_session,
                    CLIPBOARD_TEXT_V1,
                    max_bytes,
                    manager_tx,
                    listener_cancel.clone(),
                ));

                let peer = ClipboardPeerConfig {
                    host_id: server_host.clone(),
                    fingerprint: server_identity.fingerprint(),
                    endpoints: vec![PeerEndpoint::Ip(live_addr)],
                };
                let cancel = CancellationToken::new();
                let (_auth_peer, _hello, mut client_stream) = connect_peer(
                    &peer,
                    client_cfg,
                    client_host.clone(),
                    client_session,
                    CLIPBOARD_TEXT_V1,
                    max_bytes,
                    &cancel,
                )
                .await
                .expect("connect_peer");

                let ManagerEvent::Connection(raw_conn) =
                    tokio::time::timeout(Duration::from_secs(2), manager_rx.recv())
                        .await
                        .expect("wait inbound")
                        .expect("inbound event")
                else {
                    panic!("expected ManagerEvent::Connection");
                };
                let mut server_stream = raw_conn.stream;

                let make_handoff_frames = |epoch: u64| {
                    let auth = AuthoritySessionId::new(9);
                    let source_token = OwnershipToken {
                        authority_session_id: auth,
                        ownership_epoch: OwnershipEpoch::new(epoch),
                        owner_host_id: client_host.clone(),
                    };
                    let target_token = OwnershipToken {
                        authority_session_id: auth,
                        ownership_epoch: OwnershipEpoch::new(epoch + 1),
                        owner_host_id: server_host.clone(),
                    };
                    let handoff_id = HandoffId {
                        authority_session_id: auth,
                        handoff_epoch: HandoffEpoch::new(epoch),
                    };
                    let envelope = HandoffEnvelope {
                        handoff_id,
                        source_token: source_token.clone(),
                        source_process_session_id: client_session,
                        target_token: target_token.clone(),
                        target_process_session_id: server_session,
                    };
                    let snapshot_id = SnapshotId {
                        source_process_session_id: client_session,
                        sequence: SnapshotSequence::new(epoch),
                    };
                    let payload = ClipboardPayload {
                        handoff: envelope.clone(),
                        snapshot_id,
                        data: ClipboardData::from_string("copied text across hosts".to_owned()),
                    };
                    vec![
                        WireMessage::PrepareTarget(envelope.clone()),
                        WireMessage::PrepareResult(lan_mouse_clipboard::PrepareResult {
                            handoff_id,
                            target_token: target_token.clone(),
                            target_process_session_id: server_session,
                            baseline_generation: Some(NativeGeneration::new(epoch)),
                            result: OperationResult::Completed,
                        }),
                        WireMessage::AuthorityState(AuthorityState {
                            authority_process_session_id: server_session,
                            current_token: source_token,
                            active_handoff: Some(envelope.clone()),
                        }),
                        WireMessage::SnapshotOffer(payload.clone()),
                        WireMessage::SnapshotDeliver(payload),
                        WireMessage::OwnershipActivated(envelope),
                        WireMessage::ApplyResult(ApplyResult {
                            handoff_id,
                            target_token,
                            target_process_session_id: server_session,
                            snapshot_id,
                            post_write_generation: Some(NativeGeneration::new(epoch + 1)),
                            result: OperationResult::Completed,
                        }),
                    ]
                };

                let iterations = 10_u64;
                let server_cancel = cancel.clone();
                let server_loop = tokio::task::spawn_local(async move {
                    for _ in 0..iterations {
                        for _ in 0..7 {
                            let msg = read_frame(
                                &mut server_stream,
                                max_bytes,
                                TRANSFER_BUDGET,
                                &server_cancel,
                            )
                            .await
                            .expect("server read_frame");
                            let reply = encode_message(&msg, max_bytes).expect("encode echo");
                            write_frame(
                                &mut server_stream,
                                &reply,
                                TRANSFER_BUDGET,
                                &server_cancel,
                            )
                            .await
                            .expect("server write_frame");
                        }
                    }
                });

                let mut latencies = Vec::with_capacity(iterations as usize);
                for epoch in 1..=iterations {
                    let frames = make_handoff_frames(epoch);
                    let started = tokio::time::Instant::now();
                    for msg in frames {
                        let encoded = encode_message(&msg, max_bytes).expect("encode frame");
                        write_frame(&mut client_stream, &encoded, TRANSFER_BUDGET, &cancel)
                            .await
                            .expect("client write_frame");
                        let echoed =
                            read_frame(&mut client_stream, max_bytes, TRANSFER_BUDGET, &cancel)
                                .await
                                .expect("client read_frame");
                        assert_eq!(echoed, msg);
                    }
                    latencies.push(started.elapsed());
                }

                server_loop.await.expect("server loop finished");
                listener_cancel.cancel();
                listener_task.await.expect("listener task finished");

                latencies.sort();
                let p50 = latencies[latencies.len() / 2];
                let p95 = latencies[(latencies.len() * 95) / 100];
                // A single Linux Delayed ACK stall is ~40ms; a 7-frame handoff round-trip
                // with coalesced writes and TCP_NODELAY should finish well under 40ms.
                assert!(
                    p95 < Duration::from_millis(40),
                    "expected no Nagle stalls (p50={p50:?}, p95={p95:?}, all={latencies:?})"
                );
            })
            .await;
    }

    #[tokio::test]
    #[ignore = "before-and-after latency benchmark; run with -- --ignored --nocapture"]
    async fn benchmark_loopback_tls_handoff_before_vs_after() {
        use lan_mouse_clipboard::{
            ApplyResult, AuthorityState, ClipboardData, ClipboardPayload, HandoffEnvelope,
            HandoffEpoch, HandoffId, NativeGeneration, OperationResult, OwnershipEpoch,
            OwnershipToken, SnapshotId, SnapshotSequence,
        };
        use tokio::io::AsyncWriteExt;

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let client_identity = test_tls_identity();
                let server_identity = test_tls_identity();
                let server_host = HostId::from("left");
                let client_host = HostId::from("right");
                let server_session = ProcessSessionId::new(101);
                let client_session = ProcessSessionId::new(202);
                let max_bytes = 64 * 1024;

                let authorized =
                    AuthorizedPeers::new([(client_identity.fingerprint(), client_host.clone())]);
                let server_cfg =
                    server_config(&server_identity, authorized.clone()).expect("server config");
                let client_cfg = client_config(&client_identity, server_identity.fingerprint())
                    .expect("client config");

                let make_handoff_frames = |epoch: u64| {
                    let auth = AuthoritySessionId::new(9);
                    let source_token = OwnershipToken {
                        authority_session_id: auth,
                        ownership_epoch: OwnershipEpoch::new(epoch),
                        owner_host_id: client_host.clone(),
                    };
                    let target_token = OwnershipToken {
                        authority_session_id: auth,
                        ownership_epoch: OwnershipEpoch::new(epoch + 1),
                        owner_host_id: server_host.clone(),
                    };
                    let handoff_id = HandoffId {
                        authority_session_id: auth,
                        handoff_epoch: HandoffEpoch::new(epoch),
                    };
                    let envelope = HandoffEnvelope {
                        handoff_id,
                        source_token: source_token.clone(),
                        source_process_session_id: client_session,
                        target_token: target_token.clone(),
                        target_process_session_id: server_session,
                    };
                    let snapshot_id = SnapshotId {
                        source_process_session_id: client_session,
                        sequence: SnapshotSequence::new(epoch),
                    };
                    let payload = ClipboardPayload {
                        handoff: envelope.clone(),
                        snapshot_id,
                        data: ClipboardData::from_string("copied text across hosts".to_owned()),
                    };
                    vec![
                        WireMessage::PrepareTarget(envelope.clone()),
                        WireMessage::PrepareResult(lan_mouse_clipboard::PrepareResult {
                            handoff_id,
                            target_token: target_token.clone(),
                            target_process_session_id: server_session,
                            baseline_generation: Some(NativeGeneration::new(epoch)),
                            result: OperationResult::Completed,
                        }),
                        WireMessage::AuthorityState(AuthorityState {
                            authority_process_session_id: server_session,
                            current_token: source_token,
                            active_handoff: Some(envelope.clone()),
                        }),
                        WireMessage::SnapshotOffer(payload.clone()),
                        WireMessage::SnapshotDeliver(payload),
                        WireMessage::OwnershipActivated(envelope),
                        WireMessage::ApplyResult(ApplyResult {
                            handoff_id,
                            target_token,
                            target_process_session_id: server_session,
                            snapshot_id,
                            post_write_generation: Some(NativeGeneration::new(epoch + 1)),
                            result: OperationResult::Completed,
                        }),
                    ]
                };

                // Helper simulating legacy split writes (24-byte prefix, header, optional payload).
                async fn write_frame_legacy<W: tokio::io::AsyncWrite + Unpin>(
                    writer: &mut W,
                    msg: &WireMessage,
                    max_bytes: usize,
                ) {
                    let encoded = encode_message(msg, max_bytes).expect("encode");
                    let mut all = Vec::with_capacity(encoded.encoded_len());
                    write_frame(&mut all, &encoded, TRANSFER_BUDGET, &CancellationToken::new())
                        .await
                        .expect("encode to vec");
                    let header_len =
                        u32::from_be_bytes(all[12..16].try_into().unwrap()) as usize;
                    let prefix_end = 24;
                    let header_end = prefix_end + header_len;
                    writer.write_all(&all[..prefix_end]).await.expect("prefix");
                    writer
                        .write_all(&all[prefix_end..header_end])
                        .await
                        .expect("header");
                    if header_end < all.len() {
                        writer.write_all(&all[header_end..]).await.expect("payload");
                    }
                }

                let iterations = 5_u64;

                // Measure BEFORE: nodelay(false) + split writes.
                let before_latencies = {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let addr = listener.local_addr().unwrap();
                    let server_cfg = server_cfg.clone();
                    let server_task = tokio::task::spawn_local(async move {
                        let (tcp, _) = listener.accept().await.unwrap();
                        tcp.set_nodelay(false).unwrap();
                        let mut tls = TlsStream::Server(
                            TlsAcceptor::from(server_cfg).accept(tcp).await.unwrap(),
                        );
                        let cancel = CancellationToken::new();
                        for _ in 0..iterations {
                            for _ in 0..7 {
                                let msg =
                                    read_frame(&mut tls, max_bytes, TRANSFER_BUDGET, &cancel)
                                        .await
                                        .unwrap();
                                write_frame_legacy(&mut tls, &msg, max_bytes).await;
                            }
                        }
                    });

                    let tcp = TcpStream::connect(addr).await.unwrap();
                    tcp.set_nodelay(false).unwrap();
                    let mut tls = TlsStream::Client(
                        TlsConnector::from(client_cfg.clone())
                            .connect(clipboard_server_name(), tcp)
                            .await
                            .unwrap(),
                    );
                    let cancel = CancellationToken::new();
                    let mut latencies = Vec::with_capacity(iterations as usize);
                    for epoch in 1..=iterations {
                        let started = tokio::time::Instant::now();
                        for msg in make_handoff_frames(epoch) {
                            write_frame_legacy(&mut tls, &msg, max_bytes).await;
                            let echoed =
                                read_frame(&mut tls, max_bytes, TRANSFER_BUDGET, &cancel)
                                    .await
                                    .unwrap();
                            assert_eq!(echoed, msg);
                        }
                        latencies.push(started.elapsed());
                    }
                    server_task.await.unwrap();
                    latencies.sort();
                    latencies
                };

                // Measure AFTER: run_listener_on + connect_peer (nodelay=true) + coalesced write_frame.
                let after_latencies = {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let addr = listener.local_addr().unwrap();
                    let (manager_tx, mut manager_rx) = mpsc::channel(4);
                    let listener_cancel = CancellationToken::new();
                    let listener_task = tokio::task::spawn_local(run_listener_on(
                        listener,
                        server_cfg,
                        authorized,
                        server_host.clone(),
                        server_session,
                        CLIPBOARD_TEXT_V1,
                        max_bytes,
                        manager_tx,
                        listener_cancel.clone(),
                    ));
                    let peer = ClipboardPeerConfig {
                        host_id: server_host.clone(),
                        fingerprint: server_identity.fingerprint(),
                        endpoints: vec![PeerEndpoint::Ip(addr)],
                    };
                    let cancel = CancellationToken::new();
                    let (_auth, _hello, mut client_stream) = connect_peer(
                        &peer,
                        client_cfg,
                        client_host.clone(),
                        client_session,
                        CLIPBOARD_TEXT_V1,
                        max_bytes,
                        &cancel,
                    )
                    .await
                    .unwrap();
                    let ManagerEvent::Connection(raw_conn) = manager_rx.recv().await.unwrap()
                    else {
                        panic!("expected Connection");
                    };
                    let mut server_stream = raw_conn.stream;
                    let server_cancel = cancel.clone();
                    let server_loop = tokio::task::spawn_local(async move {
                        for _ in 0..iterations {
                            for _ in 0..7 {
                                let msg = read_frame(
                                    &mut server_stream,
                                    max_bytes,
                                    TRANSFER_BUDGET,
                                    &server_cancel,
                                )
                                .await
                                .unwrap();
                                let reply = encode_message(&msg, max_bytes).unwrap();
                                write_frame(
                                    &mut server_stream,
                                    &reply,
                                    TRANSFER_BUDGET,
                                    &server_cancel,
                                )
                                .await
                                .unwrap();
                            }
                        }
                    });

                    let mut latencies = Vec::with_capacity(iterations as usize);
                    for epoch in 1..=iterations {
                        let started = tokio::time::Instant::now();
                        for msg in make_handoff_frames(epoch) {
                            let encoded = encode_message(&msg, max_bytes).unwrap();
                            write_frame(&mut client_stream, &encoded, TRANSFER_BUDGET, &cancel)
                                .await
                                .unwrap();
                            let echoed = read_frame(
                                &mut client_stream,
                                max_bytes,
                                TRANSFER_BUDGET,
                                &cancel,
                            )
                            .await
                            .unwrap();
                            assert_eq!(echoed, msg);
                        }
                        latencies.push(started.elapsed());
                    }
                    server_loop.await.unwrap();
                    listener_cancel.cancel();
                    listener_task.await.unwrap();
                    latencies.sort();
                    latencies
                };

                let before_p50 = before_latencies[before_latencies.len() / 2];
                let before_p95 = before_latencies[(before_latencies.len() * 95) / 100];
                let after_p50 = after_latencies[after_latencies.len() / 2];
                let after_p95 = after_latencies[(after_latencies.len() * 95) / 100];
                eprintln!(
                    "7-frame loopback TLS handoff: BEFORE p50={before_p50:?} p95={before_p95:?} | AFTER p50={after_p50:?} p95={after_p95:?}"
                );
                assert!(
                    after_p50 < before_p50 && after_p95 < before_p95,
                    "expected after ({after_p50:?}/{after_p95:?}) < before ({before_p50:?}/{before_p95:?})"
                );
            })
            .await;
    }
}
