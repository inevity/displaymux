use crate::{
    capture::{Capture, CaptureType, ICaptureEvent},
    client::ClientManager,
    clipboard::{ClipboardRuntime, ClipboardTransitionId},
    config::{Config, ConfigClient},
    connect::LanMouseConnection,
    crypto,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent},
    listen::{LanMouseListener, ListenerCreationError},
    notification::{SwitchFailureReason, SwitchNotifier, SystemNotifier},
    switch::{
        BundleLeaseManager, EdgeIntentDecision, EdgeIntentGate, EdgeIntentKey, GateContext,
        GateError, GrantIdentity, PeerBundleReadiness, PeerTransportDecision,
        PeerTransportRecovery, PreparedGrant, SwitchClientError, SwitchController, SwitchGateway,
    },
};
use futures::StreamExt;
use lan_mouse_clipboard::{ClipboardReason, TlsIdentity};
use lan_mouse_ipc::{
    AsyncFrontendListener, ClientHandle, FrontendEvent, FrontendRequest, IpcError,
    IpcListenerCreationError, Position, Status, SwitchHost,
};
use lan_mouse_proto::{Ownership, ProtoEvent};
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    signal,
    sync::{Notify, mpsc},
    task::{JoinHandle, spawn_local},
    time::Sleep,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
    #[error("failed to initialize switch controller: `{0}`")]
    SwitchController(String),
}

async fn wait_for_switch_deadline(deadline: &mut Option<Pin<Box<Sleep>>>) {
    match deadline {
        Some(deadline) => deadline.as_mut().await,
        None => futures::future::pending().await,
    }
}

async fn wait_for_peer_transport_deadline(deadline: &mut Option<Pin<Box<Sleep>>>) {
    match deadline {
        Some(deadline) => deadline.as_mut().await,
        None => futures::future::pending().await,
    }
}

fn switch_edge_intent_gate<G: SwitchGateway>(controller: Option<&G>) -> Option<EdgeIntentGate> {
    controller.map(|controller| EdgeIntentGate::new(controller.edge_double_tap_timeout()))
}

fn capture_reconcile_interval<G: SwitchGateway>(
    controller: Option<&G>,
) -> Option<tokio::time::Interval> {
    controller
        .filter(|controller| controller.local_host() == controller.server_host())
        .map(|controller| {
            let mut interval = tokio::time::interval(controller.renew_interval());
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval
        })
}

async fn next_frontend_request(
    listener: &mut Option<AsyncFrontendListener>,
) -> Option<Result<FrontendRequest, IpcError>> {
    match listener {
        Some(listener) => listener.next().await,
        None => futures::future::pending().await,
    }
}

async fn wait_for_capture_reconcile(interval: &mut Option<tokio::time::Interval>) {
    match interval {
        Some(interval) => {
            interval.tick().await;
        }
        None => futures::future::pending().await,
    }
}

pub struct Service<G = SwitchController, N = SystemNotifier> {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    /// outgoing peer connection
    conn: LanMouseConnection,
    /// input emulation
    emulation: Emulation,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: Option<AsyncFrontendListener>,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    bundle_lease: BundleLeaseManager,
    edge_intent_gate: Option<EdgeIntentGate>,
    edge_context_epoch: u64,
    switch_capture_context: Option<u64>,
    switch_controller: Option<G>,
    capture_reconcile_interval: Option<tokio::time::Interval>,
    capture_reconcile_task_epoch: Option<u64>,
    system_notifier: N,
    switch_deadline: Option<Pin<Box<Sleep>>>,
    peer_transport_recovery: PeerTransportRecovery,
    peer_transport_deadline: Option<Pin<Box<Sleep>>>,
    switch_event_rx: mpsc::Receiver<SwitchTaskEvent>,
    switch_event_tx: mpsc::Sender<SwitchTaskEvent>,
    switch_task: Option<SwitchTask>,
    next_switch_task_epoch: u64,
    active_switch_capture: Option<(ClientHandle, u64)>,
    pending_switch_cleanup: Option<(GateContext, SwitchFailureReason)>,
    next_release_epoch: u64,
    clipboard: ClipboardRuntime,
    clipboard_tls_identity: Option<TlsIdentity>,
    pending_clipboard_fallback: Option<(ClientHandle, u64)>,
}

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
    ownership: Ownership,
}

struct SwitchTask {
    epoch: u64,
    cancellation: CancellationToken,
    task: JoinHandle<()>,
}

enum SwitchTaskEvent {
    LocalCaptureConfirmed {
        task_epoch: u64,
        result: Result<(), SwitchClientError>,
    },
    Prepared {
        task_epoch: u64,
        context: GateContext,
        result: Result<PreparedGrant, SwitchClientError>,
    },
    Committed {
        task_epoch: u64,
        context: GateContext,
        grant: GrantIdentity,
        result: Result<u64, SwitchClientError>,
    },
    Renewed {
        task_epoch: u64,
        context: GateContext,
        result: Result<u64, SwitchClientError>,
    },
    CleanupFinished {
        task_epoch: u64,
        request_id: String,
        result: Result<(), SwitchClientError>,
    },
    ManualRecoveryArmed {
        task_epoch: u64,
        target: SwitchHost,
        reason: SwitchFailureReason,
        detail: String,
        result: Result<(), SwitchClientError>,
    },
}

impl Service {
    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let switch_controller = config
            .switch_controller()
            .map(|config| {
                SwitchController::new(config)
                    .map_err(|error| ServiceError::SwitchController(error.to_string()))
            })
            .transpose()?;
        let system_notifier = switch_controller
            .as_ref()
            .map(|controller| {
                SystemNotifier::new(controller.local_host(), controller.server_host())
            })
            .unwrap_or_else(SystemNotifier::disabled);
        let edge_intent_gate = switch_edge_intent_gate(switch_controller.as_ref());
        let capture_reconcile_interval = capture_reconcile_interval(switch_controller.as_ref());
        let (switch_event_tx, switch_event_rx) = mpsc::channel(1);
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);
        let clipboard_tls_identity = match crypto::clipboard_tls_identity(&cert) {
            Ok(identity) => Some(identity),
            Err(error) => {
                tracing::warn!(
                    event = "clipboard_backend_unavailable",
                    error = %error,
                    "clipboard TLS identity conversion failed; input remains available"
                );
                None
            }
        };
        let clipboard = ClipboardRuntime::start(
            config.clipboard(),
            switch_controller.as_ref().map(SwitchController::local_host),
            switch_controller
                .as_ref()
                .map(SwitchController::server_host),
            config.port(),
            clipboard_tls_identity.clone(),
            config.clients(),
            config.authorized_fingerprints(),
            system_notifier.clone(),
        );

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // listener + connection
        let listener =
            LanMouseListener::new(config.port(), cert.clone(), authorized_keys.clone()).await?;
        let conn = LanMouseConnection::new(
            cert.clone(),
            client_manager.clone(),
            authorized_keys.clone(),
        );

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture = Capture::new(capture_backend, conn.sender(), config.release_bind());
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let emulation = Emulation::new(emulation_backend, config.emulation_display(), listener);

        // create dns resolver
        let resolver = DnsResolver::new()?;

        let port = config.port();
        let service = Self {
            config,
            capture,
            conn,
            emulation,
            frontend_listener: Some(frontend_listener),
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            bundle_lease: Default::default(),
            edge_intent_gate,
            edge_context_epoch: 0,
            switch_capture_context: None,
            switch_controller,
            capture_reconcile_interval,
            capture_reconcile_task_epoch: None,
            system_notifier,
            switch_deadline: None,
            peer_transport_recovery: PeerTransportRecovery::default(),
            peer_transport_deadline: None,
            switch_event_rx,
            switch_event_tx,
            switch_task: None,
            next_switch_task_epoch: 0,
            active_switch_capture: None,
            pending_switch_cleanup: None,
            next_release_epoch: 0,
            clipboard,
            clipboard_tls_identity,
            pending_clipboard_fallback: None,
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        loop {
            tokio::select! {
                request = next_frontend_request(&mut self.frontend_listener) => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event),
                event = self.capture.event() => self.handle_capture_event(event),
                (handle, event) = self.conn.recv() => self.handle_connection_event(handle, event),
                event = self.resolver.event() => self.handle_resolver_event(event),
                event = self.switch_event_rx.recv() => {
                    self.handle_switch_task_event(event.expect("switch event channel closed"));
                }
                _ = wait_for_switch_deadline(&mut self.switch_deadline) => {
                    self.handle_switch_deadline();
                }
                _ = wait_for_peer_transport_deadline(&mut self.peer_transport_deadline) => {
                    self.handle_peer_transport_deadline();
                }
                _ = wait_for_capture_reconcile(&mut self.capture_reconcile_interval) => {
                    self.start_capture_reconcile();
                }
                res = self.config.changed() => match res {
                    Ok(()) => self.handle_config_change(),
                    Err(e) => log::warn!("error watching config file: {e}"),
                },
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
            }
        }

        log::info!("terminating service ...");
        self.clipboard
            .handle()
            .cancel_current(ClipboardReason::Canceled);
        self.clipboard.shutdown();
        let switch_context = self.bundle_lease.invalidate();
        self.capture.release();
        self.cancel_switch_task();
        self.switch_deadline = None;
        self.clear_peer_transport_recovery();
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        self.active_switch_capture = None;
        if let (Some(controller), Some(context)) = (&self.switch_controller, switch_context) {
            let cancellation = CancellationToken::new();
            if let Err(error) = controller
                .cancel(&context, "service_shutdown", &cancellation)
                .await
            {
                log::warn!("failed to notify controller during shutdown: {error}");
            }
        }
        if let Some(controller) = &self.switch_controller {
            let cancellation = CancellationToken::new();
            if let Err(error) = controller
                .confirm_local_capture(&self.capture.release_handle(), true, &cancellation)
                .await
            {
                tracing::warn!(%error, "Native capture release could not be confirmed during shutdown");
            }
        }
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;
        log::debug!("flushing pending config writes ...");
        self.config.shutdown().await;

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.update_pos(handle, pos);
                self.save_config();
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateSwitchTarget(handle, switch_target) => {
                self.update_switch_target(handle, switch_target);
                self.save_config();
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: s.active,
                switch_target: c.switch_target,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        self.fail_gate(SwitchFailureReason::ConfigChanged);
        self.switch_controller = match self
            .config
            .switch_controller()
            .map(SwitchController::new)
            .transpose()
        {
            Ok(controller) => controller,
            Err(error) => {
                log::error!("failed to apply switch controller config: {error}");
                None
            }
        };
        self.edge_intent_gate = switch_edge_intent_gate(self.switch_controller.as_ref());
        self.capture_reconcile_interval =
            capture_reconcile_interval(self.switch_controller.as_ref());
        self.system_notifier = self
            .switch_controller
            .as_ref()
            .map(|controller| {
                SystemNotifier::new(controller.local_host(), controller.server_host())
            })
            .unwrap_or_else(SystemNotifier::disabled);
        self.restart_clipboard();
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        let authorized_keys = self.config.authorized_fingerprints();
        self.authorized_keys
            .write()
            .unwrap()
            .clone_from(&authorized_keys);
        self.sync_frontend();
    }
}

#[allow(private_bounds)]
impl<G: SwitchGateway, N: SwitchNotifier> Service<G, N> {
    #[cfg(test)]
    pub(crate) fn with_adapters(switch_controller: Option<G>, system_notifier: N) -> Self {
        let edge_intent_gate = switch_edge_intent_gate(switch_controller.as_ref());
        let capture_reconcile_interval = capture_reconcile_interval(switch_controller.as_ref());
        let (switch_event_tx, switch_event_rx) = mpsc::channel(8);
        let client_manager = ClientManager::default();
        let authorized_keys: Arc<RwLock<HashMap<String, String>>> = Default::default();
        let cert = webrtc_dtls::crypto::Certificate::generate_self_signed(["ignored".to_owned()])
            .expect("test dtls cert");
        let conn = LanMouseConnection::new(cert, client_manager.clone(), authorized_keys.clone());
        let capture = Capture::for_test();
        let emulation = Emulation::new(
            Some(input_emulation::Backend::Dummy),
            None,
            LanMouseListener::new_for_test(),
        );
        let resolver = DnsResolver::new().expect("test dns resolver");
        Self {
            config: Config::for_test(),
            capture,
            conn,
            emulation,
            frontend_listener: None,
            resolver,
            authorized_keys,
            public_key_fingerprint: String::new(),
            client_manager,
            frontend_event_pending: Default::default(),
            port: lan_mouse_ipc::DEFAULT_PORT,
            pending_frontend_events: Default::default(),
            capture_status: Status::Enabled,
            emulation_status: Status::Enabled,
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            bundle_lease: Default::default(),
            edge_intent_gate,
            edge_context_epoch: 0,
            switch_capture_context: None,
            switch_controller,
            capture_reconcile_interval,
            capture_reconcile_task_epoch: None,
            system_notifier,
            switch_deadline: None,
            peer_transport_recovery: PeerTransportRecovery::default(),
            peer_transport_deadline: None,
            switch_event_rx,
            switch_event_tx,
            switch_task: None,
            next_switch_task_epoch: 0,
            active_switch_capture: None,
            pending_switch_cleanup: None,
            next_release_epoch: 0,
            clipboard: ClipboardRuntime::for_test(),
            clipboard_tls_identity: None,
            pending_clipboard_fallback: None,
        }
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            if let Some(listener) = self.frontend_listener.as_mut() {
                listener.broadcast(event).await;
            }
        }
    }

    fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
                ownership,
            } => {
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone(), ownership);
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint, ownership);
                }
            }
            EmulationEvent::Left { addr, ownership } => {
                if !self
                    .incoming_conn_info
                    .values()
                    .any(|incoming| incoming.addr == addr && incoming.ownership == ownership)
                {
                    return;
                }
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::Disconnected { addr } => {
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.clear_peer_readiness(handle);
                    self.broadcast_client(handle);
                    self.handle_peer_readiness_change(handle);
                }
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    if self.port != port {
                        self.port = port;
                        self.restart_clipboard();
                    }
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled { .. } => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled { .. } => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseCapture { completion } => {
                self.capture.release_with_completion(completion)
            }
            EmulationEvent::Connected { addr, fingerprint } => {
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit. Skip if we don't have an
                // outgoing client configured for this peer (incoming-
                // only setup) — there's nowhere to display the version
                // in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    if self.client_manager.set_peer_commit(handle, Some(commit)) {
                        if !self.client_manager.peer_protocol_compatible(handle) {
                            log::warn!(
                                "peer {addr} build does not match; input bundle remains local"
                            );
                        }
                        self.broadcast_client(handle);
                        self.handle_peer_readiness_change(handle);
                    }
                }
            }
            EmulationEvent::ReleaseAcknowledged {
                addr,
                ownership,
                release_epoch,
            } => {
                tracing::info!(%addr, ?ownership, release_epoch, "Peer acknowledged capture release");
            }
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        self.synchronize_capture_context();
        match event {
            ICaptureEvent::ContextInvalidated => {}
            ICaptureEvent::CaptureBegin(handle, context_epoch) => {
                if !self.capture.context_is_current(context_epoch) {
                    return;
                }
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    if let (Some(gate), Some(controller)) = (
                        self.edge_intent_gate.as_mut(),
                        self.switch_controller.as_ref(),
                    ) {
                        // Each successful incoming ownership episode gets a fresh handle.
                        // Its intent must not be inherited by the next visit on this transport.
                        let key = EdgeIntentKey {
                            handle,
                            target: controller.server_host(),
                            peer_session_epoch: incoming.ownership.receiver_epoch,
                        };
                        match gate.candidate(key, Instant::now()) {
                            EdgeIntentDecision::Primed => {
                                tracing::info!(
                                    handle,
                                    "return edge intent primed; move away and cross again"
                                );
                                return;
                            }
                            EdgeIntentDecision::AwaitingRetreat => return,
                            EdgeIntentDecision::Confirmed => {
                                tracing::info!(handle, "return edge intent confirmed");
                            }
                        }
                    }
                    let _ = self.clipboard.handle().capture_provisional();
                    self.next_release_epoch = self
                        .next_release_epoch
                        .checked_add(1)
                        .expect("release epoch exhausted");
                    self.emulation.request_capture_release(
                        incoming.addr,
                        incoming.ownership,
                        self.next_release_epoch,
                    );
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.clipboard
                    .handle()
                    .cancel_current(ClipboardReason::BackendUnavailable);
                self.pending_clipboard_fallback = None;
                self.capture_status = Status::Disabled;
                if let Some(gate) = self.edge_intent_gate.as_mut() {
                    gate.clear();
                }
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
                self.active_switch_capture = None;
                if self.pending_switch_cleanup.is_some() {
                    self.complete_pending_switch_cleanup();
                } else {
                    self.release_gate_after_capture(Some(
                        SwitchFailureReason::CaptureBackendDisabled,
                    ));
                }
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureCandidate(handle, context_epoch) => {
                if !self.capture.context_is_current(context_epoch) {
                    return;
                }
                self.handle_capture_candidate(handle, context_epoch);
            }
            ICaptureEvent::EdgeRetreated(handle, context_epoch) => {
                if !self.capture.context_is_current(context_epoch) {
                    return;
                }
                if self
                    .edge_intent_gate
                    .as_mut()
                    .is_some_and(|gate| gate.retreat(handle, Instant::now()))
                {
                    log::debug!("edge intent rearmed for client {handle}");
                }
            }
            ICaptureEvent::CommitRequested {
                handle,
                lease_epoch,
                peer_session_epoch,
                context_epoch,
                decision,
            } => {
                let authorized = self.capture.context_is_current(context_epoch)
                    && self.switch_capture_context == Some(context_epoch)
                    && self.authorize_client_enter(handle, lease_epoch, peer_session_epoch);
                if authorized {
                    self.active_switch_capture = Some((handle, lease_epoch));
                }
                if decision.send(authorized).is_err() && authorized {
                    if let Some(context) = self.bundle_lease.context().cloned() {
                        self.fail_context(
                            context,
                            SwitchFailureReason::CaptureCommitDecisionDropped,
                        );
                    }
                }
            }
            ICaptureEvent::CommitDeniedReleased {
                handle,
                lease_epoch,
            } => {
                if self.active_switch_capture == Some((handle, lease_epoch)) {
                    self.active_switch_capture = None;
                }
                if self.pending_switch_cleanup.is_some() {
                    self.complete_pending_switch_cleanup();
                } else if self.bundle_lease.context().is_some_and(|context| {
                    context.handle == handle && context.lease.lease_epoch == lease_epoch
                }) {
                    self.release_gate_after_capture(Some(
                        SwitchFailureReason::CaptureCommitNotAuthorized,
                    ));
                }
            }
            ICaptureEvent::ClientReleased { handle, reason } => {
                log::info!("released client {handle} capture");
                if reason == crate::capture::CaptureReleaseReason::PeerReleaseRequested {
                    if let Some((pending_handle, release_epoch)) =
                        self.pending_clipboard_fallback.take()
                    {
                        if pending_handle == handle {
                            let _ = self
                                .clipboard
                                .handle()
                                .activate(ClipboardTransitionId::Fallback { release_epoch });
                        }
                    }
                } else {
                    self.pending_clipboard_fallback = None;
                }
                self.active_switch_capture = None;
                if self.pending_switch_cleanup.is_some() {
                    self.complete_pending_switch_cleanup();
                } else {
                    self.release_gate_after_capture(reason.failure_reason());
                }
            }
            ICaptureEvent::PeerTransportFailed(handle) => {
                self.handle_peer_transport_loss(handle);
            }
            ICaptureEvent::PeerReleaseStarted {
                handle,
                release_epoch,
            } => {
                let Some(server_host) = self.switch_controller.as_ref().map(G::server_host) else {
                    return;
                };
                if self
                    .clipboard
                    .handle()
                    .begin_fallback(release_epoch, server_host)
                {
                    self.pending_clipboard_fallback = Some((handle, release_epoch));
                }
            }
        }
    }

    fn handle_connection_event(&mut self, handle: ClientHandle, event: ProtoEvent) {
        match event {
            ProtoEvent::Readiness {
                keyboard_ready,
                pointer_ready,
                session_epoch,
            } => {
                self.broadcast_client(handle);
                self.handle_peer_readiness_change(handle);
                self.capture
                    .peer_readiness(handle, keyboard_ready, pointer_ready, session_epoch);
            }
            ProtoEvent::Hello { .. } => {
                self.broadcast_client(handle);
                self.handle_peer_readiness_change(handle);
            }
            ProtoEvent::Ack { ownership } => {
                self.capture.peer_ack(handle, ownership);
            }
            ProtoEvent::Leave { ownership } => {
                self.capture.peer_leave(handle, ownership);
            }
            ProtoEvent::ReleaseRequest {
                ownership,
                release_epoch,
            } => {
                self.capture
                    .peer_release_request(handle, ownership, release_epoch);
            }
            _ => {}
        }
    }

    fn restart_clipboard(&mut self) {
        self.clipboard
            .handle()
            .cancel_current(ClipboardReason::Canceled);
        self.clipboard.shutdown();
        self.pending_clipboard_fallback = None;
        self.clipboard = ClipboardRuntime::start(
            self.config.clipboard(),
            self.switch_controller.as_ref().map(G::local_host),
            self.switch_controller.as_ref().map(G::server_host),
            self.port,
            self.clipboard_tls_identity.clone(),
            self.config.clients(),
            self.config.authorized_fingerprints(),
            self.system_notifier.clone(),
        );
    }

    fn peer_readiness(&self, handle: ClientHandle) -> Option<PeerBundleReadiness> {
        self.client_manager.peer_input_readiness(handle).map(
            |(online, keyboard_ready, pointer_ready, session_epoch)| PeerBundleReadiness {
                online,
                keyboard_ready,
                pointer_ready,
                session_epoch,
            },
        )
    }

    fn peer_failure_detail(
        &self,
        handle: ClientHandle,
        readiness: &PeerBundleReadiness,
    ) -> (SwitchFailureReason, String) {
        if !readiness.online {
            return (
                SwitchFailureReason::PeerOffline,
                SwitchFailureReason::PeerOffline.description().to_string(),
            );
        }
        if !self.client_manager.peer_protocol_compatible(handle) {
            return (
                SwitchFailureReason::PeerRevisionMismatch,
                SwitchFailureReason::PeerRevisionMismatch
                    .description()
                    .to_string(),
            );
        }
        if readiness.session_epoch == 0 {
            return (
                SwitchFailureReason::PeerReadinessHandshakeMissing,
                SwitchFailureReason::PeerReadinessHandshakeMissing
                    .description()
                    .to_string(),
            );
        }
        match (readiness.keyboard_ready, readiness.pointer_ready) {
            (false, false) => (
                SwitchFailureReason::PeerInputUnavailable,
                SwitchFailureReason::PeerInputUnavailable
                    .description()
                    .to_string(),
            ),
            (false, true) => (
                SwitchFailureReason::PeerKeyboardUnavailable,
                SwitchFailureReason::PeerKeyboardUnavailable
                    .description()
                    .to_string(),
            ),
            (true, false) => (
                SwitchFailureReason::PeerPointerUnavailable,
                SwitchFailureReason::PeerPointerUnavailable
                    .description()
                    .to_string(),
            ),
            (true, true) => (
                SwitchFailureReason::PeerBundleNotReady,
                "The target input bundle changed during reservation".to_string(),
            ),
        }
    }

    fn synchronize_capture_context(&mut self) {
        let epoch = self.capture.context_epoch();
        if self.edge_context_epoch != epoch {
            self.edge_context_epoch = epoch;
            if let Some(gate) = self.edge_intent_gate.as_mut() {
                gate.clear();
            }
        }
        if self
            .switch_capture_context
            .is_some_and(|previous| previous != epoch)
        {
            self.switch_capture_context = None;
            if self.bundle_lease.context().is_some() {
                self.fail_gate(SwitchFailureReason::CaptureContextChanged);
            }
        }
    }

    fn handle_capture_candidate(&mut self, handle: ClientHandle, context_epoch: u64) {
        if self.capture_reconcile_task_epoch.is_some()
            && self.capture_reconcile_task_epoch == self.switch_task.as_ref().map(|task| task.epoch)
        {
            self.cancel_switch_task();
        }
        let Some(target) = self.client_manager.switch_target(handle) else {
            log::warn!("capture candidate {handle} rejected: switch target is not configured");
            self.system_notifier
                .switch_failed(None, SwitchFailureReason::SwitchTargetNotConfigured);
            return;
        };
        if self
            .switch_controller
            .as_ref()
            .is_some_and(|controller| target == controller.server_host())
        {
            log::info!(
                "server-host capture candidate {handle} stays local; hub release drives fallback"
            );
            return;
        }
        let Some(controller) = self.switch_controller.clone() else {
            log::warn!("capture candidate {handle} rejected: switch controller is not configured");
            self.system_notifier.switch_failed(
                Some(target),
                SwitchFailureReason::SwitchControllerNotConfigured,
            );
            return;
        };
        if self.switch_task.is_some() {
            log::debug!("capture candidate {handle} rejected: controller operation is active");
            return;
        }
        let readiness = self.peer_readiness(handle);
        if let Some(gate) = self.edge_intent_gate.as_mut() {
            let key = EdgeIntentKey {
                handle,
                target,
                peer_session_epoch: readiness.map_or(0, |readiness| readiness.session_epoch),
            };
            match gate.candidate(key, Instant::now()) {
                EdgeIntentDecision::Primed => {
                    log::info!(
                        "edge intent primed for client {handle} target {target}; move away and cross again"
                    );
                    return;
                }
                EdgeIntentDecision::AwaitingRetreat => {
                    log::debug!(
                        "edge intent for client {handle} ignored until native retreat evidence"
                    );
                    return;
                }
                EdgeIntentDecision::Confirmed => {
                    log::info!("edge intent confirmed for client {handle} target {target}");
                }
            }
        }
        let Some(readiness) = readiness else {
            log::warn!("capture candidate {handle} rejected: client does not exist");
            self.arm_manual_recovery_then_notify(
                target,
                SwitchFailureReason::PeerMissing,
                SwitchFailureReason::PeerMissing.description().to_string(),
            );
            return;
        };
        let bundle_ready = readiness.online
            && readiness.keyboard_ready
            && readiness.pointer_ready
            && readiness.session_epoch != 0;
        let request_id = format!("request-{:032x}", rand::random::<u128>());
        let lease_id = format!("lease-{:032x}", rand::random::<u128>());
        let context = match self.bundle_lease.reserve(
            handle,
            target,
            request_id,
            lease_id,
            readiness.session_epoch,
            bundle_ready,
            controller.now_ms(),
            controller.lease_ttl_ms(),
        ) {
            Ok(context) => context,
            Err(error) => {
                log::warn!("capture candidate {handle} rejected: {error}");
                let (reason, detail) = match error {
                    GateError::PeerNotReady => self.peer_failure_detail(handle, &readiness),
                    GateError::Busy => (
                        SwitchFailureReason::ControllerBusy,
                        SwitchFailureReason::ControllerBusy
                            .description()
                            .to_string(),
                    ),
                    GateError::Expired => (
                        SwitchFailureReason::LocalLeaseExpired,
                        "The local keyboard and pointer lease expired".to_string(),
                    ),
                    GateError::InvalidIdentity
                    | GateError::StaleIdentity
                    | GateError::InvalidState => (
                        SwitchFailureReason::LocalGateRace,
                        format!(
                            "A stale or conflicting local gate transition was rejected: {error}"
                        ),
                    ),
                };
                if error == GateError::PeerNotReady {
                    self.arm_manual_recovery_then_notify(target, reason, detail);
                } else {
                    self.system_notifier
                        .switch_failed_with_detail(Some(target), reason, detail);
                }
                return;
            }
        };
        self.switch_capture_context = Some(context_epoch);
        let clipboard_queued = self
            .clipboard
            .handle()
            .begin_remote(context.lease.lease_epoch, context.target);
        tracing::info!(
            event = "clipboard_handoff_requested",
            target_host = %context.target,
            lease_epoch = context.lease.lease_epoch,
            queued = clipboard_queued,
            "clipboard handoff request emitted before switch preparation"
        );
        self.reset_switch_deadline();
        if !self.start_prepare_task(context.clone(), readiness) {
            self.fail_context(context, SwitchFailureReason::ControllerBusy);
        }
    }

    fn start_prepare_task(&mut self, context: GateContext, readiness: PeerBundleReadiness) -> bool {
        let Some(controller) = self.switch_controller.clone() else {
            return false;
        };
        let Some((task_epoch, cancellation)) = self.begin_switch_task() else {
            return false;
        };
        let task_cancellation = cancellation.clone();
        let event_tx = self.switch_event_tx.clone();
        let task_context = context.clone();
        let release = self.capture.release_handle();
        let task = spawn_local(async move {
            let result = controller
                .prepare_with_local_capture(
                    &task_context,
                    readiness,
                    &release,
                    true,
                    &task_cancellation,
                )
                .await;
            let _ = event_tx
                .send(SwitchTaskEvent::Prepared {
                    task_epoch,
                    context: task_context,
                    result,
                })
                .await;
        });
        self.switch_task = Some(SwitchTask {
            epoch: task_epoch,
            cancellation,
            task,
        });
        log::info!(
            "preparing switch request {} lease {} epoch {} target {}",
            context.lease.request_id,
            context.lease.lease_id,
            context.lease.lease_epoch,
            context.target
        );
        true
    }

    fn start_commit_task(&mut self, context: GateContext, grant: GrantIdentity) -> bool {
        let Some(controller) = self.switch_controller.clone() else {
            return false;
        };
        let Some((task_epoch, cancellation)) = self.begin_switch_task() else {
            return false;
        };
        let task_cancellation = cancellation.clone();
        let event_tx = self.switch_event_tx.clone();
        let task_context = context.clone();
        let task_grant = grant.clone();
        let task = spawn_local(async move {
            let result = controller
                .commit(&task_context, &task_grant, &task_cancellation)
                .await;
            let _ = event_tx
                .send(SwitchTaskEvent::Committed {
                    task_epoch,
                    context: task_context,
                    grant: task_grant,
                    result,
                })
                .await;
        });
        self.switch_task = Some(SwitchTask {
            epoch: task_epoch,
            cancellation,
            task,
        });
        true
    }

    fn begin_switch_task(&mut self) -> Option<(u64, CancellationToken)> {
        if self.switch_task.is_some() {
            return None;
        }
        self.next_switch_task_epoch = self
            .next_switch_task_epoch
            .checked_add(1)
            .expect("switch task epoch exhausted");
        Some((self.next_switch_task_epoch, CancellationToken::new()))
    }

    fn start_renewal_task(&mut self, context: GateContext) -> bool {
        let Some(controller) = self.switch_controller.clone() else {
            return false;
        };
        let Some((task_epoch, cancellation)) = self.begin_switch_task() else {
            return false;
        };
        let task_cancellation = cancellation.clone();
        let event_tx = self.switch_event_tx.clone();
        let task_context = context.clone();
        let renew_interval = controller.renew_interval();
        let task = spawn_local(async move {
            loop {
                tokio::select! {
                    _ = task_cancellation.cancelled() => break,
                    _ = tokio::time::sleep(renew_interval) => {}
                }
                let result = controller.renew(&task_context, &task_cancellation).await;
                let failed = result.is_err();
                if event_tx
                    .send(SwitchTaskEvent::Renewed {
                        task_epoch,
                        context: task_context.clone(),
                        result,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                if failed {
                    break;
                }
            }
        });
        self.switch_task = Some(SwitchTask {
            epoch: task_epoch,
            cancellation,
            task,
        });
        true
    }

    fn start_cleanup_task(&mut self, context: GateContext, reason: &'static str) {
        let Some(controller) = self.switch_controller.clone() else {
            return;
        };
        let Some((task_epoch, cancellation)) = self.begin_switch_task() else {
            return;
        };
        let readiness = self.peer_readiness(context.handle);
        let task_cancellation = cancellation.clone();
        let event_tx = self.switch_event_tx.clone();
        let request_id = context.lease.request_id.clone();
        self.capture.release();
        let release = self.capture.release_handle();
        let task = spawn_local(async move {
            let result = controller
                .cleanup(&context, readiness, reason, &release, &task_cancellation)
                .await;
            let _ = event_tx
                .send(SwitchTaskEvent::CleanupFinished {
                    task_epoch,
                    request_id,
                    result,
                })
                .await;
        });
        self.switch_task = Some(SwitchTask {
            epoch: task_epoch,
            cancellation,
            task,
        });
    }

    fn start_capture_reconcile(&mut self) {
        if self.capture_status != Status::Enabled
            || self.bundle_lease.context().is_some()
            || self.active_switch_capture.is_some()
            || self.switch_task.is_some()
        {
            return;
        }
        let Some(controller) = self.switch_controller.clone() else {
            return;
        };
        if controller.local_host() != controller.server_host() {
            return;
        }
        let Some((task_epoch, cancellation)) = self.begin_switch_task() else {
            return;
        };
        let task_cancellation = cancellation.clone();
        let event_tx = self.switch_event_tx.clone();
        let release = self.capture.release_handle();
        let task = spawn_local(async move {
            let result = controller
                .confirm_local_capture(&release, false, &task_cancellation)
                .await;
            let _ = event_tx
                .send(SwitchTaskEvent::LocalCaptureConfirmed { task_epoch, result })
                .await;
        });
        self.capture_reconcile_task_epoch = Some(task_epoch);
        self.switch_task = Some(SwitchTask {
            epoch: task_epoch,
            cancellation,
            task,
        });
    }

    fn arm_manual_recovery_then_notify(
        &mut self,
        target: SwitchHost,
        reason: SwitchFailureReason,
        detail: String,
    ) {
        let Some(controller) = self.switch_controller.clone() else {
            self.system_notifier
                .switch_failed_with_detail(Some(target), reason, detail);
            return;
        };
        let Some((task_epoch, cancellation)) = self.begin_switch_task() else {
            tracing::warn!(
                event = "manual_recovery_arm_skipped",
                target_host = %target,
                reason = reason.as_str(),
                "controller operation became active before manual recovery could be armed"
            );
            self.system_notifier
                .switch_failed_with_detail(Some(target), reason, detail);
            return;
        };
        let task_cancellation = cancellation.clone();
        let event_tx = self.switch_event_tx.clone();
        let task = spawn_local(async move {
            let result = controller
                .arm_manual_recovery(target, &task_cancellation)
                .await;
            let _ = event_tx
                .send(SwitchTaskEvent::ManualRecoveryArmed {
                    task_epoch,
                    target,
                    reason,
                    detail,
                    result,
                })
                .await;
        });
        self.switch_task = Some(SwitchTask {
            epoch: task_epoch,
            cancellation,
            task,
        });
    }

    fn handle_switch_task_event(&mut self, event: SwitchTaskEvent) {
        match event {
            SwitchTaskEvent::LocalCaptureConfirmed { task_epoch, result } => {
                if !self.finish_switch_task(task_epoch) {
                    return;
                }
                if let Err(error) = result {
                    tracing::warn!(%error, "Native capture confirmation remains pending");
                }
            }
            SwitchTaskEvent::Prepared {
                task_epoch,
                context,
                result,
            } => {
                if !self.finish_switch_task(task_epoch) {
                    return;
                }
                self.handle_prepared(context, result);
            }
            SwitchTaskEvent::Committed {
                task_epoch,
                context,
                grant,
                result,
            } => {
                if !self.finish_switch_task(task_epoch) {
                    return;
                }
                self.handle_committed(context, grant, result);
            }
            SwitchTaskEvent::Renewed {
                task_epoch,
                context,
                result,
            } => {
                if self.switch_task.as_ref().map(|task| task.epoch) != Some(task_epoch) {
                    return;
                }
                self.handle_renewed(task_epoch, context, result);
            }
            SwitchTaskEvent::CleanupFinished {
                task_epoch,
                request_id,
                result,
            } => {
                if !self.finish_switch_task(task_epoch) {
                    return;
                }
                match result {
                    Ok(()) => log::info!("controller cleanup completed for {request_id}"),
                    Err(error) => {
                        log::warn!("controller cleanup failed for {request_id}: {error}")
                    }
                }
            }
            SwitchTaskEvent::ManualRecoveryArmed {
                task_epoch,
                target,
                reason,
                detail,
                result,
            } => {
                if !self.finish_switch_task(task_epoch) {
                    return;
                }
                let detail = match result {
                    Ok(()) => {
                        tracing::info!(
                            event = "manual_recovery_armed",
                            target_host = %target,
                            reason = reason.as_str(),
                            "manual OLED recovery authorized after local switch denial"
                        );
                        detail
                    }
                    Err(error) => {
                        tracing::warn!(
                            event = "manual_recovery_arm_failed",
                            target_host = %target,
                            reason = reason.as_str(),
                            error = %error,
                            "manual OLED recovery could not be authorized"
                        );
                        format!("{detail}. Manual OLED recovery could not be authorized: {error}")
                    }
                };
                self.system_notifier
                    .switch_failed_with_detail(Some(target), reason, detail);
            }
        }
    }

    fn handle_prepared(
        &mut self,
        context: GateContext,
        result: Result<PreparedGrant, SwitchClientError>,
    ) {
        self.synchronize_capture_context();
        if !self
            .bundle_lease
            .context()
            .is_some_and(|current| current.same_identity(&context))
        {
            return;
        }
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                log::warn!(
                    "switch preparation failed for {}: {error}",
                    context.lease.request_id
                );
                let (reason, detail) = error.notification_detail("TV switch preparation failed");
                self.fail_gate_with_detail(reason, detail);
                return;
            }
        };
        let Some(readiness) = self.peer_readiness(context.handle) else {
            self.fail_context(context, SwitchFailureReason::PeerMissingBeforeGrant);
            return;
        };
        let bundle_ready = readiness.online && readiness.keyboard_ready && readiness.pointer_ready;
        let (context, grant) = match self.bundle_lease.arm_grant(
            &context,
            prepared.request_epoch,
            prepared.grant_epoch,
            prepared.lease_expires_at_ms,
            prepared.grant_expires_at_ms,
            bundle_ready,
            readiness.session_epoch,
            self.controller_now_ms(),
        ) {
            Ok(armed) => armed,
            Err(error) => {
                log::warn!("grant rejected locally: {error}");
                self.fail_context_with_detail(
                    context,
                    SwitchFailureReason::GrantRejectedLocally,
                    format!("A stale, conflicting, or expired TV grant was rejected: {error}"),
                );
                return;
            }
        };
        self.reset_switch_deadline();
        let Some(controller) = self.switch_controller.as_ref() else {
            self.fail_context(context, SwitchFailureReason::ControllerMissingAfterGrant);
            return;
        };
        if context.target == controller.server_host() {
            if !self.start_commit_task(context.clone(), grant) {
                self.fail_context(context, SwitchFailureReason::CommitTaskBusy);
            }
            return;
        }
        let now_ms = controller.now_ms();
        let Some(deadline_ms) = self.bundle_lease.deadline_ms() else {
            self.fail_context(context, SwitchFailureReason::GrantDeadlineMissing);
            return;
        };
        let Some(valid_for_ms) = deadline_ms.checked_sub(now_ms) else {
            self.fail_context(context, SwitchFailureReason::GrantExpiredBeforeArm);
            return;
        };
        if valid_for_ms == 0 {
            self.fail_context(context, SwitchFailureReason::GrantExpiredBeforeArm);
            return;
        }
        self.capture.arm(
            context.handle,
            context.lease.lease_epoch,
            context.lease.peer_session_epoch,
            self.switch_capture_context
                .expect("outgoing capture context"),
            Duration::from_millis(valid_for_ms),
        );
        log::info!(
            "armed switch request {} lease epoch {} for focused or next crossing",
            context.lease.request_id,
            context.lease.lease_epoch
        );
    }

    fn authorize_client_enter(
        &mut self,
        handle: ClientHandle,
        lease_epoch: u64,
        permit_peer_session_epoch: u64,
    ) -> bool {
        let Some(context) = self.bundle_lease.context().cloned() else {
            return false;
        };
        if context.handle != handle
            || context.lease.lease_epoch != lease_epoch
            || context.lease.peer_session_epoch != permit_peer_session_epoch
        {
            self.defer_failure_until_capture_release(
                context,
                SwitchFailureReason::CapturePermitStale,
            );
            return false;
        };
        let Some(readiness) = self.peer_readiness(handle) else {
            self.defer_failure_until_capture_release(
                context,
                SwitchFailureReason::PeerMissingBeforeCommit,
            );
            return false;
        };
        let bundle_ready = readiness.online && readiness.keyboard_ready && readiness.pointer_ready;
        match self.bundle_lease.commit(
            handle,
            lease_epoch,
            bundle_ready,
            readiness.session_epoch,
            self.controller_now_ms(),
        ) {
            Ok((context, grant)) => {
                let _ = self
                    .clipboard
                    .handle()
                    .activate(ClipboardTransitionId::Outgoing {
                        lease_epoch: context.lease.lease_epoch,
                    });
                self.reset_switch_deadline();
                if !self.start_commit_task(context.clone(), grant) {
                    self.defer_failure_until_capture_release(
                        context,
                        SwitchFailureReason::CommitTaskBusy,
                    );
                    return false;
                }
                true
            }
            Err(error) => {
                log::warn!("capture commit rejected locally: {error}");
                self.defer_failure_until_capture_release(
                    context,
                    SwitchFailureReason::CaptureCommitRejected,
                );
                false
            }
        }
    }

    fn handle_committed(
        &mut self,
        context: GateContext,
        _grant: GrantIdentity,
        result: Result<u64, SwitchClientError>,
    ) {
        if !self
            .bundle_lease
            .context()
            .is_some_and(|current| current.same_identity(&context))
        {
            return;
        }
        let renewed_until_ms = match result {
            Ok(deadline) => deadline,
            Err(error) => {
                log::warn!(
                    "controller commit failed for {}: {error}",
                    context.lease.request_id
                );
                let (reason, detail) = error.notification_detail("Input commit failed");
                self.fail_gate_with_detail(reason, detail);
                return;
            }
        };
        let Some(controller) = self.switch_controller.as_ref() else {
            self.fail_context(context, SwitchFailureReason::ControllerMissingAfterCommit);
            return;
        };
        let server_host = controller.server_host();
        let controller_now_ms = controller.now_ms();
        if context.target == server_host {
            self.bundle_lease.invalidate();
            self.switch_deadline = None;
            log::info!(
                "server-host switch {} committed; input remains local",
                context.lease.request_id
            );
            return;
        }
        let Some(readiness) = self.peer_readiness(context.handle) else {
            self.fail_context(context, SwitchFailureReason::PeerMissingAfterCommit);
            return;
        };
        let Some((bundle_ready, session_epoch)) =
            self.lease_readiness_after_observation(&context, readiness)
        else {
            return;
        };
        if let Err(error) = self.bundle_lease.renew(
            &context.lease.request_id,
            renewed_until_ms,
            bundle_ready,
            session_epoch,
            controller_now_ms,
        ) {
            log::warn!("committed lease acknowledgement rejected locally: {error}");
            self.fail_context(context, SwitchFailureReason::CommitAckRejected);
            return;
        }
        self.reset_switch_deadline();
        let context = self
            .bundle_lease
            .context()
            .cloned()
            .expect("renewed lease has context");
        if !self.start_renewal_task(context.clone()) {
            self.fail_context(context, SwitchFailureReason::RenewalTaskBusy);
        }
    }

    fn handle_renewed(
        &mut self,
        task_epoch: u64,
        context: GateContext,
        result: Result<u64, SwitchClientError>,
    ) {
        if !self
            .bundle_lease
            .context()
            .is_some_and(|current| current.same_identity(&context))
        {
            self.cancel_switch_task();
            return;
        }
        let renewed_until_ms = match result {
            Ok(deadline) => deadline,
            Err(error) => {
                log::warn!(
                    "lease renewal failed for {}: {error}",
                    context.lease.request_id
                );
                self.finish_switch_task(task_epoch);
                let (reason, detail) = error.notification_detail("Input lease renewal failed");
                self.fail_gate_with_detail(reason, detail);
                return;
            }
        };
        let Some(readiness) = self.peer_readiness(context.handle) else {
            self.finish_switch_task(task_epoch);
            self.fail_context(context, SwitchFailureReason::PeerMissingDuringRenewal);
            return;
        };
        let Some((bundle_ready, session_epoch)) =
            self.lease_readiness_after_observation(&context, readiness)
        else {
            return;
        };
        if let Err(error) = self.bundle_lease.renew(
            &context.lease.request_id,
            renewed_until_ms,
            bundle_ready,
            session_epoch,
            self.controller_now_ms(),
        ) {
            log::warn!("lease renewal acknowledgement rejected locally: {error}");
            self.finish_switch_task(task_epoch);
            self.fail_context(context, SwitchFailureReason::RenewalAckRejected);
            return;
        }
        self.reset_switch_deadline();
    }

    fn handle_peer_readiness_change(&mut self, handle: ClientHandle) {
        let Some(context) = self
            .bundle_lease
            .context()
            .filter(|context| context.handle == handle)
            .cloned()
        else {
            return;
        };
        let Some(readiness) = self.peer_readiness(handle) else {
            self.clear_peer_transport_recovery();
            self.fail_context(context, SwitchFailureReason::PeerRemoved);
            return;
        };
        self.handle_peer_readiness_observation(context, readiness);
    }

    fn handle_peer_transport_loss(&mut self, handle: ClientHandle) {
        let Some(context) = self
            .bundle_lease
            .context()
            .filter(|context| context.handle == handle)
            .cloned()
        else {
            return;
        };
        self.handle_peer_readiness_observation(
            context,
            PeerBundleReadiness {
                online: false,
                keyboard_ready: false,
                pointer_ready: false,
                session_epoch: 0,
            },
        );
    }

    fn handle_peer_readiness_observation(
        &mut self,
        context: GateContext,
        readiness: PeerBundleReadiness,
    ) {
        let bundle_ready = readiness.online
            && readiness.keyboard_ready
            && readiness.pointer_ready
            && readiness.session_epoch == context.lease.peer_session_epoch;
        if !self.bundle_lease.is_remote_owned() {
            if !bundle_ready {
                self.fail_context(context, SwitchFailureReason::PeerReadinessLost);
            }
            return;
        }

        let grace = self
            .switch_controller
            .as_ref()
            .map(G::renew_interval)
            .unwrap_or(Duration::ZERO);
        let recovery_was_pending = self.peer_transport_recovery.deadline().is_some();
        match self
            .peer_transport_recovery
            .observe(&context, readiness, Instant::now(), grace)
        {
            PeerTransportDecision::Stable => {
                self.peer_transport_deadline = None;
            }
            PeerTransportDecision::Suspect => {
                let deadline = self
                    .peer_transport_recovery
                    .deadline()
                    .expect("suspect transport recovery has a deadline");
                self.peer_transport_deadline = Some(Box::pin(tokio::time::sleep_until(
                    tokio::time::Instant::from_std(deadline),
                )));
                if !recovery_was_pending {
                    tracing::warn!(
                        event = "peer_transport_suspect",
                        target_host = %context.target,
                        lease_epoch = context.lease.lease_epoch,
                        recovery_grace_ms = grace.as_millis(),
                        "peer transport was lost; preserving the committed session while recovery is confirmed"
                    );
                }
            }
            PeerTransportDecision::Recovered => {
                self.peer_transport_deadline = None;
                tracing::info!(
                    event = "peer_transport_recovered",
                    target_host = %context.target,
                    lease_epoch = context.lease.lease_epoch,
                    peer_session_epoch = context.lease.peer_session_epoch,
                    "peer transport recovered with the committed session"
                );
            }
            PeerTransportDecision::BackendLost | PeerTransportDecision::SessionChanged => {
                self.peer_transport_deadline = None;
                self.fail_context(context, SwitchFailureReason::PeerReadinessLost);
            }
            PeerTransportDecision::TransportExpired => {
                self.peer_transport_deadline = None;
                self.fail_context(context, SwitchFailureReason::PeerOffline);
            }
        }
    }

    fn lease_readiness_after_observation(
        &mut self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
    ) -> Option<(bool, u64)> {
        self.handle_peer_readiness_observation(context.clone(), readiness);
        if !self
            .bundle_lease
            .context()
            .is_some_and(|current| current.same_identity(context))
        {
            return None;
        }
        if self.peer_transport_recovery.is_pending_for(context) {
            return Some((true, context.lease.peer_session_epoch));
        }
        Some((
            readiness.online && readiness.keyboard_ready && readiness.pointer_ready,
            readiness.session_epoch,
        ))
    }

    fn handle_peer_transport_deadline(&mut self) {
        self.peer_transport_deadline = None;
        let Some(context) = self.bundle_lease.context().cloned() else {
            self.peer_transport_recovery.clear();
            return;
        };
        match self
            .peer_transport_recovery
            .expire(&context, Instant::now())
        {
            PeerTransportDecision::Suspect => {
                let deadline = self
                    .peer_transport_recovery
                    .deadline()
                    .expect("suspect transport recovery has a deadline");
                self.peer_transport_deadline = Some(Box::pin(tokio::time::sleep_until(
                    tokio::time::Instant::from_std(deadline),
                )));
            }
            PeerTransportDecision::TransportExpired => {
                tracing::warn!(
                    event = "peer_transport_confirmed_lost",
                    target_host = %context.target,
                    lease_epoch = context.lease.lease_epoch,
                    "peer transport did not recover before the confirmation deadline"
                );
                self.fail_context(context, SwitchFailureReason::PeerOffline);
            }
            PeerTransportDecision::Stable
            | PeerTransportDecision::Recovered
            | PeerTransportDecision::BackendLost
            | PeerTransportDecision::SessionChanged => {}
        }
    }

    fn clear_peer_transport_recovery(&mut self) {
        self.peer_transport_recovery.clear();
        self.peer_transport_deadline = None;
    }

    fn controller_now_ms(&self) -> u64 {
        self.switch_controller
            .as_ref()
            .map(G::now_ms)
            .unwrap_or(u64::MAX)
    }

    fn reset_switch_deadline(&mut self) {
        let Some(deadline_ms) = self.bundle_lease.deadline_ms() else {
            self.switch_deadline = None;
            return;
        };
        let now_ms = self.controller_now_ms();
        self.switch_deadline = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
            deadline_ms.saturating_sub(now_ms),
        ))));
    }

    fn handle_switch_deadline(&mut self) {
        self.switch_deadline = None;
        let now_ms = self.controller_now_ms();
        if let Some(context) = self.bundle_lease.expire(now_ms) {
            self.fail_context(context, SwitchFailureReason::LocalLeaseExpired);
        } else {
            self.reset_switch_deadline();
        }
    }

    fn fail_gate(&mut self, reason: SwitchFailureReason) {
        if let Some(context) = self.bundle_lease.invalidate() {
            self.fail_context(context, reason);
        }
    }

    fn fail_gate_with_detail(&mut self, reason: SwitchFailureReason, detail: String) {
        if let Some(context) = self.bundle_lease.invalidate() {
            self.fail_context_with_detail(context, reason, detail);
        }
    }

    fn fail_context(&mut self, context: GateContext, reason: SwitchFailureReason) {
        self.fail_context_inner(context, reason, None);
    }

    fn fail_context_with_detail(
        &mut self,
        context: GateContext,
        reason: SwitchFailureReason,
        detail: String,
    ) {
        self.fail_context_inner(context, reason, Some(detail));
    }

    fn fail_context_inner(
        &mut self,
        context: GateContext,
        reason: SwitchFailureReason,
        detail: Option<String>,
    ) {
        self.clear_peer_transport_recovery();
        self.clipboard.handle().cancel(
            ClipboardTransitionId::Outgoing {
                lease_epoch: context.lease.lease_epoch,
            },
            ClipboardReason::Canceled,
        );
        if self
            .bundle_lease
            .context()
            .is_some_and(|current| current.same_identity(&context))
        {
            self.bundle_lease.invalidate();
        }
        self.capture.disarm(context.lease.lease_epoch);
        self.cancel_switch_task();
        self.switch_deadline = None;
        log::warn!(
            "switch request {} failed closed: {reason}",
            context.lease.request_id
        );
        if let Some(detail) = detail {
            self.system_notifier
                .switch_failed_with_detail(Some(context.target), reason, detail);
        } else {
            self.system_notifier
                .switch_failed(Some(context.target), reason);
        }
        if self.active_switch_capture == Some((context.handle, context.lease.lease_epoch)) {
            self.pending_switch_cleanup = Some((context, reason));
            self.capture.release();
        } else {
            self.start_cleanup_task(context, reason.as_str());
        }
    }

    fn defer_failure_until_capture_release(
        &mut self,
        context: GateContext,
        reason: SwitchFailureReason,
    ) {
        self.clear_peer_transport_recovery();
        self.clipboard.handle().cancel(
            ClipboardTransitionId::Outgoing {
                lease_epoch: context.lease.lease_epoch,
            },
            ClipboardReason::Canceled,
        );
        if self
            .bundle_lease
            .context()
            .is_some_and(|current| current.same_identity(&context))
        {
            self.bundle_lease.invalidate();
        }
        self.capture.disarm(context.lease.lease_epoch);
        self.cancel_switch_task();
        self.switch_deadline = None;
        self.pending_switch_cleanup = Some((context.clone(), reason));
        log::warn!(
            "switch request {} failed closed before capture authorization: {reason}",
            context.lease.request_id
        );
        self.system_notifier
            .switch_failed(Some(context.target), reason);
    }

    fn release_gate_after_capture(&mut self, failure_reason: Option<SwitchFailureReason>) {
        self.clear_peer_transport_recovery();
        let Some(context) = self.bundle_lease.invalidate() else {
            return;
        };
        self.clipboard.handle().cancel(
            ClipboardTransitionId::Outgoing {
                lease_epoch: context.lease.lease_epoch,
            },
            ClipboardReason::Canceled,
        );
        self.cancel_switch_task();
        self.switch_deadline = None;
        if let Some(reason) = failure_reason {
            self.system_notifier
                .switch_failed(Some(context.target), reason);
            self.start_cleanup_task(context, reason.as_str());
        } else {
            self.start_cleanup_task(context, "capture_released");
        }
    }

    fn complete_pending_switch_cleanup(&mut self) {
        if let Some((context, reason)) = self.pending_switch_cleanup.take() {
            self.start_cleanup_task(context, reason.as_str());
        }
    }

    fn finish_switch_task(&mut self, task_epoch: u64) -> bool {
        if self.switch_task.as_ref().map(|task| task.epoch) != Some(task_epoch) {
            return false;
        }
        self.switch_task.take();
        if self.capture_reconcile_task_epoch == Some(task_epoch) {
            self.capture_reconcile_task_epoch = None;
        }
        true
    }

    fn cancel_switch_task(&mut self) {
        self.capture_reconcile_task_epoch = None;
        if let Some(task) = self.switch_task.take() {
            task.cancellation.cancel();
            task.task.abort();
        }
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                if let Err(e) = &ips {
                    log::warn!("could not resolve {hostname}: {e}");
                }
                let ips = ips.unwrap_or_default();
                self.client_manager.set_dns_ips(handle, ips);
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn add_incoming(
        &mut self,
        addr: SocketAddr,
        pos: Position,
        fingerprint: String,
        ownership: Ownership,
    ) {
        let handle = Service::<SwitchController, SystemNotifier>::ENTER_HANDLE_BEGIN
            + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
                ownership,
            },
        );
    }

    fn update_incoming(
        &mut self,
        addr: SocketAddr,
        pos: Position,
        fingerprint: String,
        ownership: Ownership,
    ) {
        let incoming = self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
            .expect("no such client");
        let mut changed = false;
        if incoming.ownership != ownership {
            incoming.ownership = ownership;
            changed = true;
        }
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone(), ownership);
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        if let Some(gate) = self.edge_intent_gate.as_mut() {
            gate.remove(handle);
        }
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn remove_authorized_key(&mut self, fp: String) {
        self.authorized_keys.write().expect("lock").remove(&fp);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if let Some(gate) = self.edge_intent_gate.as_mut() {
            gate.remove(handle);
        }
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");
        }
    }

    fn change_port(&mut self, port: u16) {
        if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        if let Some(gate) = self.edge_intent_gate.as_mut() {
            gate.remove(handle);
        }
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        if let Some(gate) = self.edge_intent_gate.as_mut() {
            gate.remove(handle);
        }
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_switch_target(
        &mut self,
        handle: ClientHandle,
        switch_target: Option<lan_mouse_ipc::SwitchHost>,
    ) {
        if let Some(gate) = self.edge_intent_gate.as_mut() {
            gate.remove(handle);
        }
        self.client_manager.set_switch_target(handle, switch_target);
        self.broadcast_client(handle);
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SwitchControllerConfig;
    use tokio::task::LocalSet;

    static TEST_FRONTEND_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn make_test_service(disabled_capture: bool) -> (Service, std::path::PathBuf) {
        let unique = format!(
            "lan-mouse-service-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config::for_test_in_dir(&dir);
        let cert =
            webrtc_dtls::crypto::Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);
        let client_manager = ClientManager::default();
        let authorized_keys = Arc::new(RwLock::new(HashMap::new()));
        let listener = LanMouseListener::new(0, cert.clone(), authorized_keys.clone())
            .await
            .unwrap();
        let conn = LanMouseConnection::new(cert, client_manager.clone(), authorized_keys.clone());
        let capture = if disabled_capture {
            Capture::new_disabled_for_test(conn.sender(), Vec::new())
        } else {
            Capture::new(
                Some(input_capture::Backend::Dummy),
                conn.sender(),
                Vec::new(),
            )
        };
        let emulation = Emulation::new(Some(input_emulation::Backend::Dummy), None, listener);
        let resolver = DnsResolver::new().unwrap();
        #[cfg(unix)]
        let prev_xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        #[cfg(unix)]
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let frontend_listener = AsyncFrontendListener::new().await.unwrap();
        #[cfg(unix)]
        match prev_xdg_runtime_dir {
            Some(prev) => std::env::set_var("XDG_RUNTIME_DIR", prev),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        let (switch_event_tx, switch_event_rx) = mpsc::channel(1);
        let clipboard = ClipboardRuntime::start(
            config.clipboard(),
            None,
            None,
            0,
            None,
            Vec::new(),
            HashMap::new(),
            SystemNotifier::disabled(),
        );

        let service = Service {
            config,
            capture,
            conn,
            emulation,
            frontend_listener: Some(frontend_listener),
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            frontend_event_pending: Default::default(),
            port: 0,
            pending_frontend_events: Default::default(),
            capture_status: if disabled_capture {
                Status::Disabled
            } else {
                Status::Enabled
            },
            emulation_status: Status::Enabled,
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            bundle_lease: Default::default(),
            edge_intent_gate: None,
            edge_context_epoch: 0,
            switch_capture_context: None,
            switch_controller: None,
            capture_reconcile_interval: None,
            capture_reconcile_task_epoch: None,
            system_notifier: SystemNotifier::disabled(),
            switch_deadline: None,
            peer_transport_recovery: PeerTransportRecovery::default(),
            peer_transport_deadline: None,
            switch_event_rx,
            switch_event_tx,
            switch_task: None,
            next_switch_task_epoch: 0,
            active_switch_capture: None,
            pending_switch_cleanup: None,
            next_release_epoch: 0,
            clipboard,
            clipboard_tls_identity: None,
            pending_clipboard_fallback: None,
        };
        (service, dir)
    }

    async fn shutdown_test_service(mut service: Service, dir: std::path::PathBuf) {
        service.clipboard.shutdown();
        service.capture.terminate().await;
        service.emulation.terminate().await;
        service.resolver.terminate().await;
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn standby_peer_readiness_and_hello_are_processed_during_active_lease() {
        let _guard = TEST_FRONTEND_LOCK.lock().await;
        LocalSet::new()
            .run_until(async {
                let (mut service, dir) = make_test_service(false).await;

                let active_handle = service.client_manager.add_client();
                let standby_handle = service.client_manager.add_client();
                service.client_manager.set_alive(active_handle, true);
                service
                    .client_manager
                    .set_peer_readiness(active_handle, true, true, 10);

                // Establish an active remote-owned capture lease for active_handle.
                let reserved = service
                    .bundle_lease
                    .reserve(
                        active_handle,
                        SwitchHost::Left,
                        "req-1".to_owned(),
                        "lease-1".to_owned(),
                        10,
                        true,
                        1_000,
                        10_000,
                    )
                    .unwrap();
                let (armed, _) = service
                    .bundle_lease
                    .arm_grant(&reserved, 1, 1, 11_000, 11_000, true, 10, 1_000)
                    .unwrap();
                let (committed, _) = service
                    .bundle_lease
                    .commit(active_handle, armed.lease.lease_epoch, true, 10, 1_000)
                    .unwrap();
                service.active_switch_capture = Some((active_handle, committed.lease.lease_epoch));
                service.pending_frontend_events.clear();

                // Standby peer publishes Readiness while active_handle holds the capture lease.
                service.client_manager.set_alive(standby_handle, true);
                service
                    .client_manager
                    .set_peer_readiness(standby_handle, true, true, 5);
                service.conn.inject_event_for_test(
                    standby_handle,
                    ProtoEvent::Readiness {
                        keyboard_ready: true,
                        pointer_ready: true,
                        session_epoch: 5,
                    },
                );
                let (handle, event) = service.conn.recv().await;
                service.handle_connection_event(handle, event);

                assert!(matches!(
                    service.pending_frontend_events.pop_front(),
                    Some(FrontendEvent::State(h, _, state))
                        if h == standby_handle
                            && state.keyboard_ready
                            && state.pointer_ready
                            && state.peer_session_epoch == 5
                ));
                assert!(service.bundle_lease.is_remote_owned());

                // Standby peer publishes Hello while active_handle still holds the lease.
                let commit = [0xab; 8];
                service
                    .client_manager
                    .set_peer_commit(standby_handle, Some(commit));
                service
                    .conn
                    .inject_event_for_test(standby_handle, ProtoEvent::Hello { commit });
                let (handle, event) = service.conn.recv().await;
                service.handle_connection_event(handle, event);

                assert!(matches!(
                    service.pending_frontend_events.pop_front(),
                    Some(FrontendEvent::State(h, _, state))
                        if h == standby_handle && state.peer_commit == Some(commit)
                ));
                assert!(service.bundle_lease.is_remote_owned());

                // Active peer losing readiness triggers handle_peer_readiness_change and fails the lease.
                service
                    .client_manager
                    .set_peer_readiness(active_handle, false, true, 10);
                service.conn.inject_event_for_test(
                    active_handle,
                    ProtoEvent::Readiness {
                        keyboard_ready: false,
                        pointer_ready: true,
                        session_epoch: 10,
                    },
                );
                let (handle, event) = service.conn.recv().await;
                service.handle_connection_event(handle, event);

                assert!(matches!(
                    service.pending_frontend_events.pop_front(),
                    Some(FrontendEvent::State(h, _, state))
                        if h == active_handle && !state.keyboard_ready
                ));
                assert!(service.bundle_lease.context().is_none());

                shutdown_test_service(service, dir).await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn readiness_and_hello_are_processed_while_capture_task_is_disabled() {
        let _guard = TEST_FRONTEND_LOCK.lock().await;
        LocalSet::new()
            .run_until(async {
                let (mut service, dir) = make_test_service(true).await;
                let peer_handle = service.client_manager.add_client();
                service.pending_frontend_events.clear();

                // Yield once so CaptureTask is parked inside wait_while_disabled().
                tokio::task::yield_now().await;

                service.client_manager.set_alive(peer_handle, true);
                service
                    .client_manager
                    .set_peer_readiness(peer_handle, true, true, 9);
                service.conn.inject_event_for_test(
                    peer_handle,
                    ProtoEvent::Readiness {
                        keyboard_ready: true,
                        pointer_ready: true,
                        session_epoch: 9,
                    },
                );
                let (handle, event) = service.conn.recv().await;
                service.handle_connection_event(handle, event);

                assert!(matches!(
                    service.pending_frontend_events.pop_front(),
                    Some(FrontendEvent::State(h, _, state))
                        if h == peer_handle
                            && state.keyboard_ready
                            && state.pointer_ready
                            && state.peer_session_epoch == 9
                ));

                let commit = [0xcd; 8];
                service
                    .client_manager
                    .set_peer_commit(peer_handle, Some(commit));
                service
                    .conn
                    .inject_event_for_test(peer_handle, ProtoEvent::Hello { commit });
                let (handle, event) = service.conn.recv().await;
                service.handle_connection_event(handle, event);

                assert!(matches!(
                    service.pending_frontend_events.pop_front(),
                    Some(FrontendEvent::State(h, _, state))
                        if h == peer_handle && state.peer_commit == Some(commit)
                ));

                // Let CaptureTask drain forwarded requests while remaining in its disabled loop.
                tokio::task::yield_now().await;
                shutdown_test_service(service, dir).await;
            })
            .await;
    }

    #[tokio::test]
    async fn controller_and_both_remote_roles_require_two_distinct_edge_contacts() {
        for local_host in [SwitchHost::Controller, SwitchHost::Left, SwitchHost::Right] {
            let controller = SwitchController::new(SwitchControllerConfig {
                url: "http://127.0.0.1:4244".parse().unwrap(),
                token: "test-token".to_owned(),
                local_host,
                server_host: SwitchHost::Controller,
                http_timeout_ms: 1000,
                request_timeout_ms: 5000,
                poll_interval_ms: 100,
                edge_double_tap_ms: 3000,
                lease_ttl_ms: 10000,
                renew_interval_ms: 1000,
            })
            .unwrap();
            let mut gate = switch_edge_intent_gate(Some(&controller))
                .expect("every switching role needs the edge intent gate");
            let now = Instant::now();
            let key = EdgeIntentKey {
                handle: Service::ENTER_HANDLE_BEGIN,
                target: SwitchHost::Controller,
                peer_session_epoch: 0,
            };
            assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Primed);
            assert_eq!(
                gate.candidate(key, now),
                EdgeIntentDecision::AwaitingRetreat
            );
            assert!(gate.retreat(key.handle, now));
            assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Confirmed);

            assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Primed);
            assert!(gate.retreat(key.handle, now));
            gate.remove(key.handle);
            let next_visit = EdgeIntentKey {
                handle: key.handle + 1,
                ..key
            };
            assert_eq!(gate.candidate(next_visit, now), EdgeIntentDecision::Primed);
            assert!(!gate.retreat(key.handle, now));
            assert_eq!(
                gate.candidate(next_visit, now),
                EdgeIntentDecision::AwaitingRetreat
            );
        }
    }

    use crate::switch::{BundleGateState, CaptureReleaser};
    use std::cell::RefCell;
    use std::rc::Rc;

    type RecordedFailure = (Option<SwitchHost>, SwitchFailureReason, Option<String>);

    #[derive(Clone, Default)]
    struct FakeSwitchNotifier {
        failures: Rc<RefCell<Vec<RecordedFailure>>>,
        clipboard_denials: Rc<RefCell<usize>>,
    }

    impl FakeSwitchNotifier {
        fn failures(&self) -> Vec<RecordedFailure> {
            self.failures.borrow().clone()
        }
    }

    impl SwitchNotifier for FakeSwitchNotifier {
        fn switch_failed(&self, target: Option<SwitchHost>, reason: SwitchFailureReason) {
            self.failures.borrow_mut().push((target, reason, None));
        }

        fn switch_failed_with_detail(
            &self,
            target: Option<SwitchHost>,
            reason: SwitchFailureReason,
            detail: impl Into<String>,
        ) {
            self.failures
                .borrow_mut()
                .push((target, reason, Some(detail.into())));
        }

        fn clipboard_permission_denied(&self) {
            *self.clipboard_denials.borrow_mut() += 1;
        }
    }

    #[derive(Clone)]
    struct FakeSwitchGateway {
        local_host: SwitchHost,
        server_host: SwitchHost,
        now_ms: Rc<RefCell<u64>>,
        prepare_result: Rc<RefCell<Option<Result<PreparedGrant, SwitchClientError>>>>,
        commit_result: Rc<RefCell<Option<Result<u64, SwitchClientError>>>>,
        confirm_calls: Rc<RefCell<Vec<bool>>>,
        prepare_calls: Rc<RefCell<Vec<SwitchHost>>>,
        commit_calls: Rc<RefCell<Vec<String>>>,
        cancel_calls: Rc<RefCell<Vec<(String, String)>>>,
        manual_recovery_calls: Rc<RefCell<Vec<SwitchHost>>>,
    }

    impl FakeSwitchGateway {
        fn new(local_host: SwitchHost, server_host: SwitchHost) -> Self {
            Self {
                local_host,
                server_host,
                now_ms: Rc::new(RefCell::new(1_000)),
                prepare_result: Rc::new(RefCell::new(Some(Ok(PreparedGrant {
                    request_epoch: 7,
                    grant_epoch: 9,
                    lease_expires_at_ms: 6_000,
                    grant_expires_at_ms: 5_000,
                })))),
                commit_result: Rc::new(RefCell::new(Some(Ok(7_000)))),
                confirm_calls: Rc::new(RefCell::new(Vec::new())),
                prepare_calls: Rc::new(RefCell::new(Vec::new())),
                commit_calls: Rc::new(RefCell::new(Vec::new())),
                cancel_calls: Rc::new(RefCell::new(Vec::new())),
                manual_recovery_calls: Rc::new(RefCell::new(Vec::new())),
            }
        }

        fn set_prepare_error(&self, error: SwitchClientError) {
            *self.prepare_result.borrow_mut() = Some(Err(error));
        }
    }

    impl SwitchGateway for FakeSwitchGateway {
        fn server_host(&self) -> SwitchHost {
            self.server_host
        }

        fn local_host(&self) -> SwitchHost {
            self.local_host
        }

        fn lease_ttl_ms(&self) -> u64 {
            5_000
        }

        fn edge_double_tap_timeout(&self) -> Duration {
            Duration::from_secs(3)
        }

        fn renew_interval(&self) -> Duration {
            Duration::from_secs(1)
        }

        fn now_ms(&self) -> u64 {
            *self.now_ms.borrow()
        }

        async fn confirm_local_capture<R: CaptureReleaser>(
            &self,
            release: &R,
            force: bool,
            _cancellation: &CancellationToken,
        ) -> Result<(), SwitchClientError> {
            self.confirm_calls.borrow_mut().push(force);
            if force && !release.release().await {
                return Err(SwitchClientError::NativeCaptureRelease);
            }
            Ok(())
        }

        async fn prepare(
            &self,
            context: &GateContext,
            _readiness: PeerBundleReadiness,
            _cancellation: &CancellationToken,
        ) -> Result<PreparedGrant, SwitchClientError> {
            self.prepare_calls.borrow_mut().push(context.target);
            self.prepare_result
                .borrow_mut()
                .take()
                .unwrap_or(Err(SwitchClientError::Timeout))
        }

        async fn commit(
            &self,
            context: &GateContext,
            _grant: &GrantIdentity,
            _cancellation: &CancellationToken,
        ) -> Result<u64, SwitchClientError> {
            self.commit_calls
                .borrow_mut()
                .push(context.lease.request_id.clone());
            self.commit_result.borrow_mut().take().unwrap_or(Ok(7_000))
        }

        async fn renew(
            &self,
            _context: &GateContext,
            _cancellation: &CancellationToken,
        ) -> Result<u64, SwitchClientError> {
            Ok(8_000)
        }

        async fn cancel(
            &self,
            context: &GateContext,
            reason: &str,
            _cancellation: &CancellationToken,
        ) -> Result<(), SwitchClientError> {
            self.cancel_calls
                .borrow_mut()
                .push((context.lease.request_id.clone(), reason.to_string()));
            Ok(())
        }

        async fn publish_readiness(
            &self,
            _host: SwitchHost,
            _readiness: PeerBundleReadiness,
            _cancellation: &CancellationToken,
        ) -> Result<(), SwitchClientError> {
            Ok(())
        }

        async fn arm_manual_recovery(
            &self,
            target: SwitchHost,
            _cancellation: &CancellationToken,
        ) -> Result<(), SwitchClientError> {
            self.manual_recovery_calls.borrow_mut().push(target);
            Ok(())
        }
    }

    fn add_ready_client<G: SwitchGateway, N: SwitchNotifier>(
        service: &Service<G, N>,
        target: Option<SwitchHost>,
        session_epoch: u64,
    ) -> ClientHandle {
        let handle = service.client_manager.add_client();
        service.client_manager.set_switch_target(handle, target);
        service.client_manager.set_state(
            handle,
            lan_mouse_ipc::ClientState {
                alive: true,
                keyboard_ready: true,
                pointer_ready: true,
                peer_session_epoch: session_epoch,
                peer_commit: Some(crate::config::local_commit()),
                ..Default::default()
            },
        );
        handle
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_candidate_without_target_or_controller_emits_typed_failure() {
        LocalSet::new()
            .run_until(async {
                let notifier = FakeSwitchNotifier::default();
                let mut service: Service<FakeSwitchGateway, FakeSwitchNotifier> =
                    Service::with_adapters(None, notifier.clone());

                let context_epoch = service.capture.context_epoch();
                let unconfigured = add_ready_client(&service, None, 22);
                service.handle_capture_event(ICaptureEvent::CaptureCandidate(
                    unconfigured,
                    context_epoch,
                ));

                let configured = add_ready_client(&service, Some(SwitchHost::Left), 22);
                service.handle_capture_event(ICaptureEvent::CaptureCandidate(
                    configured,
                    context_epoch,
                ));

                assert_eq!(
                    notifier.failures(),
                    vec![
                        (None, SwitchFailureReason::SwitchTargetNotConfigured, None),
                        (
                            Some(SwitchHost::Left),
                            SwitchFailureReason::SwitchControllerNotConfigured,
                            None,
                        ),
                    ]
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_candidate_prepares_grant_arms_capture_and_commits_in_memory() {
        LocalSet::new()
            .run_until(async {
                let gateway =
                    FakeSwitchGateway::new(SwitchHost::Controller, SwitchHost::Controller);
                let notifier = FakeSwitchNotifier::default();
                let mut service = Service::with_adapters(Some(gateway.clone()), notifier.clone());
                let context_epoch = service.capture.context_epoch();
                let handle = add_ready_client(&service, Some(SwitchHost::Left), 22);

                // First contact primes edge intent, retreat rearms, second contact confirms and prepares.
                service
                    .handle_capture_event(ICaptureEvent::CaptureCandidate(handle, context_epoch));
                assert!(matches!(
                    service.bundle_lease.state(),
                    BundleGateState::Local
                ));
                service.handle_capture_event(ICaptureEvent::EdgeRetreated(handle, context_epoch));
                service
                    .handle_capture_event(ICaptureEvent::CaptureCandidate(handle, context_epoch));
                assert!(matches!(
                    service.bundle_lease.state(),
                    BundleGateState::Preparing(_)
                ));

                // Drive the spawned prepare task completion.
                let prepared_event = service.switch_event_rx.recv().await.unwrap();
                service.handle_switch_task_event(prepared_event);
                assert!(matches!(
                    service.bundle_lease.state(),
                    BundleGateState::GrantArmed { .. }
                ));
                assert_eq!(*gateway.confirm_calls.borrow(), vec![true]);
                assert_eq!(*gateway.prepare_calls.borrow(), vec![SwitchHost::Left]);

                // Commit authorization transitions to RemoteOwned and runs gateway.commit.
                let lease_epoch = service.bundle_lease.context().unwrap().lease.lease_epoch;
                let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
                service.handle_capture_event(ICaptureEvent::CommitRequested {
                    handle,
                    lease_epoch,
                    peer_session_epoch: 22,
                    context_epoch,
                    decision: decision_tx,
                });
                assert!(decision_rx.await.unwrap());
                assert!(matches!(
                    service.bundle_lease.state(),
                    BundleGateState::RemoteOwned { .. }
                ));

                let committed_event = service.switch_event_rx.recv().await.unwrap();
                service.handle_switch_task_event(committed_event);
                assert_eq!(gateway.commit_calls.borrow().len(), 1);
                assert!(notifier.failures().is_empty());

                service.cancel_switch_task();
                service.capture.terminate().await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_failure_notifies_typed_reason_and_cleans_up_without_sockets() {
        LocalSet::new()
            .run_until(async {
                let gateway =
                    FakeSwitchGateway::new(SwitchHost::Controller, SwitchHost::Controller);
                gateway.set_prepare_error(SwitchClientError::Timeout);
                let notifier = FakeSwitchNotifier::default();
                let mut service = Service::with_adapters(Some(gateway.clone()), notifier.clone());
                let context_epoch = service.capture.context_epoch();
                let handle = add_ready_client(&service, Some(SwitchHost::Left), 22);

                service
                    .handle_capture_event(ICaptureEvent::CaptureCandidate(handle, context_epoch));
                service.handle_capture_event(ICaptureEvent::EdgeRetreated(handle, context_epoch));
                service
                    .handle_capture_event(ICaptureEvent::CaptureCandidate(handle, context_epoch));

                let prepared_event = service.switch_event_rx.recv().await.unwrap();
                service.handle_switch_task_event(prepared_event);

                assert!(matches!(
                    service.bundle_lease.state(),
                    BundleGateState::Local
                ));
                let failures = notifier.failures();
                assert_eq!(failures.len(), 1);
                assert_eq!(failures[0].0, Some(SwitchHost::Left));
                assert_eq!(failures[0].1, SwitchFailureReason::ControllerTimeout);

                // Drive the spawned cleanup task and verify cancel reason.
                let cleanup_event = service.switch_event_rx.recv().await.unwrap();
                service.handle_switch_task_event(cleanup_event);
                assert_eq!(gateway.cancel_calls.borrow().len(), 1);
                assert_eq!(gateway.cancel_calls.borrow()[0].1, "controller_timeout");

                service.capture.terminate().await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_reconcile_confirms_local_capture_via_gateway() {
        LocalSet::new()
            .run_until(async {
                let gateway =
                    FakeSwitchGateway::new(SwitchHost::Controller, SwitchHost::Controller);
                let notifier = FakeSwitchNotifier::default();
                let mut service = Service::with_adapters(Some(gateway.clone()), notifier);

                service.start_capture_reconcile();
                assert!(service.capture_reconcile_task_epoch.is_some());

                let confirmed_event = service.switch_event_rx.recv().await.unwrap();
                service.handle_switch_task_event(confirmed_event);

                assert!(service.capture_reconcile_task_epoch.is_none());
                assert_eq!(*gateway.confirm_calls.borrow(), vec![false]);

                service.capture.terminate().await;
            })
            .await;
    }
}
