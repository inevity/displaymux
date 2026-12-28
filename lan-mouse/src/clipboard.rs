use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{Arc, RwLock},
    thread,
    time::Duration,
};

use lan_mouse_clipboard::{
    ActorCommand, ActorEvent, ActorHandle, ActorPayload, AuthoritySessionId, AuthorityState,
    ClipboardPayload, ClipboardReason, Coordinator, CoordinatorCommand, CoordinatorError,
    HandoffEnvelope, HandoffId, HostId, NativeGeneration, NegotiatedPeer, OperationResult,
    OwnershipToken, PeerCommand, PeerCoordinator, ProcessSessionId, SnapshotId, SnapshotMetadata,
    SpawnedActor, StagedSnapshot, TlsIdentity, TransportHandle, WireMessage, spawn_native_actor,
};
use lan_mouse_ipc::SwitchHost;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    clipboard_transport::{
        ClipboardTransport, ClipboardTransportConfig, ClipboardTransportEvent,
        ClipboardTransportRole, configured_peers, host_id, text_v1_capability,
    },
    config::{ClipboardConfig, ConfigClient},
    notification::SwitchNotifier,
};

// The service loop can have one pending notice from each transition class:
// begin, provisional capture, activation, targeted cancel, global cancel, and
// shutdown.
const SERVICE_HOOK_CLASS_COUNT: usize = 6;
const ACTOR_COMPLETION_CLASS_COUNT: usize = 10;
// Native session endpoints can disappear during compositor or login-session replacement. A fixed
// two-second retry bounds idle probe load to 0.5 Hz without exposing another timing knob.
const NATIVE_ACTOR_RETRY_DELAY: Duration = Duration::from_secs(2);
type NativeActorRetry = Pin<Box<tokio::time::Sleep>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardTransitionId {
    Outgoing { lease_epoch: u64 },
    Fallback { release_epoch: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ServiceHook {
    Begin {
        transition: ClipboardTransitionId,
        target: HostId,
    },
    CaptureProvisional,
    Activate {
        transition: ClipboardTransitionId,
    },
    Cancel {
        transition: ClipboardTransitionId,
        reason: ClipboardReason,
    },
    CancelCurrent {
        reason: ClipboardReason,
    },
    Shutdown,
}

#[derive(Clone)]
pub(crate) struct ClipboardHandle {
    hook_tx: mpsc::Sender<ServiceHook>,
}

impl ClipboardHandle {
    pub(crate) fn begin_remote(&self, lease_epoch: u64, target: SwitchHost) -> bool {
        self.try_send(ServiceHook::Begin {
            transition: ClipboardTransitionId::Outgoing { lease_epoch },
            target: host_id(target),
        })
    }

    pub(crate) fn capture_provisional(&self) -> bool {
        self.try_send(ServiceHook::CaptureProvisional)
    }

    pub(crate) fn begin_fallback(&self, release_epoch: u64, server_host: SwitchHost) -> bool {
        self.try_send(ServiceHook::Begin {
            transition: ClipboardTransitionId::Fallback { release_epoch },
            target: host_id(server_host),
        })
    }

    pub(crate) fn activate(&self, transition: ClipboardTransitionId) -> bool {
        self.try_send(ServiceHook::Activate { transition })
    }

    pub(crate) fn cancel(&self, transition: ClipboardTransitionId, reason: ClipboardReason) {
        let _ = self.try_send(ServiceHook::Cancel { transition, reason });
    }

    pub(crate) fn cancel_current(&self, reason: ClipboardReason) {
        let _ = self.try_send(ServiceHook::CancelCurrent { reason });
    }

    fn try_send(&self, hook: ServiceHook) -> bool {
        match self.hook_tx.try_send(hook) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!(
                    event = "clipboard_snapshot_skipped",
                    reason = ClipboardReason::QueueFull.code(),
                    "clipboard service hook queue is full"
                );
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!(
                    event = "clipboard_backend_unavailable",
                    reason = ClipboardReason::ChannelUnavailable.code(),
                    "clipboard runtime hook channel is closed"
                );
                false
            }
        }
    }
}

pub(crate) struct ClipboardRuntime {
    handle: ClipboardHandle,
    task: Option<JoinHandle<()>>,
}

impl ClipboardRuntime {
    pub(crate) fn start<N: SwitchNotifier>(
        config: ClipboardConfig,
        local_host: Option<SwitchHost>,
        server_host: Option<SwitchHost>,
        port: u16,
        identity: Option<TlsIdentity>,
        clients: Vec<ConfigClient>,
        authorized_fingerprints: HashMap<String, String>,
        system_notifier: N,
    ) -> Self {
        let (hook_tx, hook_rx) = mpsc::channel(SERVICE_HOOK_CLASS_COUNT);
        let handle = ClipboardHandle { hook_tx };
        let process_session_id = ProcessSessionId::new(rand::random());
        let authority_session_id = AuthoritySessionId::new(rand::random());
        let authority_session = Arc::new(RwLock::new(None));
        let mut core = match (local_host, server_host) {
            (Some(local), Some(server)) if local == server => RuntimeCore::authority(
                config,
                host_id(server),
                process_session_id,
                authority_session_id,
            ),
            (Some(local), Some(server)) => RuntimeCore::peer(
                config,
                host_id(local),
                host_id(server),
                process_session_id,
                authority_session.clone(),
            ),
            _ => RuntimeCore::unavailable(process_session_id),
        };
        let (actor_completion_tx, actor_completion_rx) =
            mpsc::channel(ACTOR_COMPLETION_CLASS_COUNT);
        core.actor_completion_tx = Some(actor_completion_tx);
        let actor_init = core.start_native_actor();
        let transport_config = match (identity, local_host, server_host) {
            (Some(identity), Some(local), Some(server)) => {
                let (peers, authorized_peers) = configured_peers(clients, &authorized_fingerprints);
                let role = if local == server {
                    ClipboardTransportRole::Authority {
                        authority_session_id,
                    }
                } else {
                    ClipboardTransportRole::Peer {
                        authority_session_id: authority_session,
                    }
                };
                Some(ClipboardTransportConfig {
                    enabled: config.enabled,
                    local_host: host_id(local),
                    process_session_id,
                    max_bytes: config.max_bytes,
                    capabilities: text_v1_capability(config.enabled),
                    port,
                    identity,
                    peers,
                    authorized_peers,
                    role,
                })
            }
            _ => None,
        };
        let task = tokio::task::spawn_local(run(
            core,
            hook_rx,
            transport_config,
            actor_init,
            actor_completion_rx,
            system_notifier,
        ));
        Self {
            handle,
            task: Some(task),
        }
    }

    pub(crate) fn handle(&self) -> &ClipboardHandle {
        &self.handle
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        let (hook_tx, _hook_rx) = mpsc::channel(SERVICE_HOOK_CLASS_COUNT);
        Self {
            handle: ClipboardHandle { hook_tx },
            task: None,
        }
    }

    pub(crate) fn shutdown(&mut self) {
        let _ = self.handle.try_send(ServiceHook::Shutdown);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for ClipboardRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn run<N: SwitchNotifier>(
    mut core: RuntimeCore,
    mut hook_rx: mpsc::Receiver<ServiceHook>,
    transport_config: Option<ClipboardTransportConfig>,
    mut actor_init: Option<oneshot::Receiver<Result<SpawnedActor, ClipboardReason>>>,
    mut actor_completion_rx: mpsc::Receiver<(ActorCommand, ActorEvent)>,
    system_notifier: N,
) {
    let mut transport = transport_config.map(ClipboardTransport::start);
    let mut actor = None;
    let mut actor_retry = None;
    let mut actor_unavailable_reason: Option<ClipboardReason> = None;
    loop {
        tokio::select! {
            hook = hook_rx.recv() => {
                let Some(hook) = hook else { break };
                let shutdown = matches!(hook, ServiceHook::Shutdown);
                core.handle(hook);
                if shutdown {
                    break;
                }
            }
            event = wait_for_transport_event(&mut transport) => {
                match event {
                    Some(event) => core.handle_transport_event(event),
                    None => transport = None,
                }
            }
            initialized = wait_for_actor_init(&mut actor_init) => {
                actor_init = None;
                match initialized {
                    Ok(spawned) => {
                        if let Some(previous_reason) = actor_unavailable_reason.take() {
                            tracing::info!(
                                event = "clipboard_backend_ready",
                                reason = previous_reason.code(),
                                "native clipboard actor recovered"
                            );
                        }
                        core.install_actor(spawned.handle.clone());
                        core.synchronize_actor();
                        actor = Some(spawned);
                    }
                    Err(reason) => record_backend_unavailable(
                        &mut actor_unavailable_reason,
                        &system_notifier,
                        reason,
                    ),
                }
                if actor.is_none() {
                    actor_retry = Some(Box::pin(tokio::time::sleep(NATIVE_ACTOR_RETRY_DELAY)));
                }
            }
            payload = wait_for_actor_payload(&mut actor) => {
                match payload {
                    Some(payload) => core.handle_actor_payload(payload),
                    None => {
                        actor = None;
                        core.uninstall_actor();
                        actor_retry = Some(Box::pin(tokio::time::sleep(NATIVE_ACTOR_RETRY_DELAY)));
                    }
                }
            }
            () = wait_for_actor_retry(&mut actor_retry) => {
                actor_retry = None;
                actor_init = core.start_native_actor();
            }
            completion = actor_completion_rx.recv() => {
                if let Some((command, event)) = completion {
                    if let ActorEvent::BackendUnavailable { reason, .. } = &event {
                        record_backend_unavailable(
                            &mut actor_unavailable_reason,
                            &system_notifier,
                            *reason,
                        );
                    }
                    core.handle_actor_event(command, event);
                }
            }
        }
    }
    if let Some(mut transport) = transport {
        transport.shutdown();
    }
}

fn record_backend_unavailable<N: SwitchNotifier>(
    current_reason: &mut Option<ClipboardReason>,
    system_notifier: &N,
    reason: ClipboardReason,
) {
    if *current_reason == Some(reason) {
        tracing::debug!(
            event = "clipboard_backend_unavailable",
            reason = reason.code(),
            "native clipboard actor remains unavailable; input remains available"
        );
        return;
    }
    *current_reason = Some(reason);
    tracing::warn!(
        event = "clipboard_backend_unavailable",
        reason = reason.code(),
        "native clipboard actor is unavailable; input remains available"
    );
    if reason == ClipboardReason::PermissionDenied {
        system_notifier.clipboard_permission_denied();
    }
}

fn initialize_native_actor(
    process_session_id: ProcessSessionId,
    local_host: HostId,
    initial_token: OwnershipToken,
) -> oneshot::Receiver<Result<SpawnedActor, ClipboardReason>> {
    let (completion, receiver) = oneshot::channel();
    let _ = thread::Builder::new()
        .name("lan-mouse-clipboard-init".to_string())
        .spawn(move || {
            let actor = spawn_native_actor(
                "lan-mouse-clipboard",
                process_session_id,
                local_host,
                initial_token,
            )
            .inspect(|_| {
                tracing::info!(event = "clipboard_backend_ready");
            });
            let _ = completion.send(actor);
        });
    receiver
}

async fn wait_for_transport_event(
    transport: &mut Option<ClipboardTransport>,
) -> Option<ClipboardTransportEvent> {
    match transport {
        Some(transport) => transport.event().await,
        None => futures::future::pending().await,
    }
}

async fn wait_for_actor_init(
    actor_init: &mut Option<oneshot::Receiver<Result<SpawnedActor, ClipboardReason>>>,
) -> Result<SpawnedActor, ClipboardReason> {
    match actor_init {
        Some(receiver) => receiver
            .await
            .unwrap_or(Err(ClipboardReason::BackendUnavailable)),
        None => futures::future::pending().await,
    }
}

async fn wait_for_actor_payload(actor: &mut Option<SpawnedActor>) -> Option<ActorPayload> {
    match actor {
        Some(actor) => actor.payload_rx.recv().await,
        None => futures::future::pending().await,
    }
}

async fn wait_for_actor_retry(retry: &mut Option<NativeActorRetry>) {
    match retry {
        Some(retry) => retry.as_mut().await,
        None => futures::future::pending().await,
    }
}

#[derive(Debug)]
struct PendingTransition {
    id: ClipboardTransitionId,
    handoff_id: HandoffId,
    target_token: OwnershipToken,
    target_process_session_id: ProcessSessionId,
    activated: bool,
}

#[derive(Debug)]
enum RuntimeRole {
    Authority(Coordinator),
    Peer(PeerCoordinator),
    Unavailable,
}

struct RuntimeCore {
    local_host: Option<HostId>,
    process_session_id: ProcessSessionId,
    actor_enabled: bool,
    role: RuntimeRole,
    pending: Option<PendingTransition>,
    actor: Option<ActorHandle>,
    actor_completion_tx: Option<mpsc::Sender<(ActorCommand, ActorEvent)>>,
    pending_payload: Option<ClipboardPayload>,
    network_peers: HashMap<HostId, (NegotiatedPeer, TransportHandle)>,
}

impl RuntimeCore {
    fn authority(
        config: ClipboardConfig,
        server_host: HostId,
        process_session_id: ProcessSessionId,
        authority_session_id: AuthoritySessionId,
    ) -> Self {
        Self {
            local_host: Some(server_host.clone()),
            process_session_id,
            actor_enabled: config.enabled,
            role: RuntimeRole::Authority(Coordinator::new(
                config.enabled,
                authority_session_id,
                server_host,
                process_session_id,
                config.max_bytes,
            )),
            pending: None,
            actor: None,
            actor_completion_tx: None,
            pending_payload: None,
            network_peers: HashMap::new(),
        }
    }

    fn peer(
        config: ClipboardConfig,
        local_host: HostId,
        server_host: HostId,
        process_session_id: ProcessSessionId,
        _authority_session_id: Arc<RwLock<Option<AuthoritySessionId>>>,
    ) -> Self {
        Self {
            local_host: Some(local_host.clone()),
            process_session_id,
            actor_enabled: config.enabled,
            role: RuntimeRole::Peer(PeerCoordinator::new(
                local_host,
                server_host,
                process_session_id,
                config.max_bytes,
            )),
            pending: None,
            actor: None,
            actor_completion_tx: None,
            pending_payload: None,
            network_peers: HashMap::new(),
        }
    }

    fn unavailable(process_session_id: ProcessSessionId) -> Self {
        Self {
            local_host: None,
            process_session_id,
            actor_enabled: false,
            role: RuntimeRole::Unavailable,
            pending: None,
            actor: None,
            actor_completion_tx: None,
            pending_payload: None,
            network_peers: HashMap::new(),
        }
    }

    fn actor_initial_token(&self) -> Option<OwnershipToken> {
        match &self.role {
            RuntimeRole::Authority(coordinator) => Some(coordinator.current_token().clone()),
            RuntimeRole::Peer(peer) => Some(peer.actor_initial_token()),
            RuntimeRole::Unavailable => None,
        }
    }

    fn start_native_actor(
        &self,
    ) -> Option<oneshot::Receiver<Result<SpawnedActor, ClipboardReason>>> {
        if !self.actor_enabled {
            return None;
        }
        let initial_token = self.actor_initial_token()?;
        let local_host = self.local_host.clone()?;
        Some(initialize_native_actor(
            self.process_session_id,
            local_host,
            initial_token,
        ))
    }

    fn install_actor(&mut self, actor: ActorHandle) {
        self.actor = Some(actor);
    }

    fn synchronize_actor(&self) {
        if let Some(current_token) = self.actor_initial_token() {
            let _ = self.queue_actor(ActorCommand::SynchronizeAuthority { current_token });
        }
    }

    fn uninstall_actor(&mut self) {
        self.actor = None;
        self.pending_payload = None;
        match &mut self.role {
            RuntimeRole::Authority(coordinator) => {
                if let Some(handoff_id) = coordinator.active().map(|handoff| handoff.id) {
                    let _ = coordinator.skip(handoff_id, ClipboardReason::BackendUnavailable);
                }
            }
            RuntimeRole::Peer(peer) => peer.on_actor_unavailable(),
            RuntimeRole::Unavailable => {}
        }
    }

    fn queue_actor(&self, command: ActorCommand) -> Result<(), ClipboardReason> {
        let Some(actor) = self.actor.as_ref() else {
            return Err(ClipboardReason::BackendUnavailable);
        };
        let completion = actor.try_request(command.clone())?;
        let completion_tx = self
            .actor_completion_tx
            .as_ref()
            .ok_or(ClipboardReason::ChannelUnavailable)?
            .clone();
        tokio::task::spawn_local(forward_actor_completion(command, completion, completion_tx));
        Ok(())
    }

    fn handle(&mut self, hook: ServiceHook) {
        match hook {
            ServiceHook::Begin { transition, target } => self.begin(transition, target),
            ServiceHook::Activate { transition } => self.activate(transition),
            ServiceHook::Cancel { transition, reason } => self.cancel(transition, reason),
            ServiceHook::CancelCurrent { reason } => self.cancel_current(reason),
            ServiceHook::CaptureProvisional => {
                let result = match &self.role {
                    RuntimeRole::Peer(peer) => Some((
                        peer.local_host().clone(),
                        peer.server_host().clone(),
                        peer.capture_provisional(),
                    )),
                    _ => None,
                };
                match result {
                    Some((_, _, Ok(commands))) => self.dispatch_peer(commands),
                    Some((local_host, server_host, Err(reason))) => {
                        tracing::debug!(
                            event = "clipboard_snapshot_skipped",
                            source_host = %local_host,
                            target_host = %server_host,
                            reason = reason.code(),
                            "clipboard provisional capture has no current local owner token"
                        );
                    }
                    None => {}
                }
            }
            ServiceHook::Shutdown => self.cancel_current(ClipboardReason::Canceled),
        }
    }

    fn handle_transport_event(&mut self, event: ClipboardTransportEvent) {
        match event {
            ClipboardTransportEvent::Connected { peer, outbound } => {
                let capability_ready = peer.effective_max_bytes.is_some();
                tracing::info!(
                    event = "clipboard_peer_connected",
                    host = %peer.host_id,
                    capability_ready,
                    "clipboard peer transport connected"
                );
                if capability_ready {
                    self.peer_session_changed(peer.host_id.clone(), peer.process_session_id);
                }
                self.network_peers
                    .insert(peer.host_id.clone(), (peer.clone(), outbound));
                self.publish_authority_state(&peer.host_id);
            }
            ClipboardTransportEvent::Disconnected {
                host_id,
                process_session_id,
                connection_id,
            } => {
                let current = self.network_peers.get(&host_id).is_some_and(|(peer, _)| {
                    peer.connection_id == connection_id
                        && peer.process_session_id == process_session_id
                });
                if !current {
                    return;
                }
                tracing::info!(
                    event = "clipboard_peer_disconnected",
                    host = %host_id,
                    reason = ClipboardReason::ChannelUnavailable.code(),
                    "clipboard peer transport disconnected"
                );
                self.network_peers.remove(&host_id);
                match &mut self.role {
                    RuntimeRole::Authority(coordinator) => {
                        let commands = coordinator.remove_process_session(&host_id);
                        self.dispatch(commands);
                    }
                    RuntimeRole::Peer(peer) => {
                        let commands = peer.server_disconnected(&host_id);
                        self.dispatch_peer(commands);
                    }
                    RuntimeRole::Unavailable => {}
                }
            }
            ClipboardTransportEvent::Message {
                host_id,
                process_session_id,
                connection_id,
                message,
            } => {
                if self.network_peers.get(&host_id).is_none_or(|(peer, _)| {
                    peer.connection_id != connection_id
                        || peer.process_session_id != process_session_id
                }) {
                    return;
                }
                self.handle_wire_message(host_id, message);
            }
        }
    }

    fn handle_wire_message(&mut self, host_id: HostId, message: WireMessage) {
        match message {
            WireMessage::AuthorityState(_)
            | WireMessage::PrepareTarget(_)
            | WireMessage::OwnershipActivated(_)
            | WireMessage::SnapshotDeliver(_)
            | WireMessage::CancelHandoff(_) => {
                if let RuntimeRole::Peer(peer) = &mut self.role {
                    let commands = peer.handle_wire_message(message);
                    self.dispatch_peer(commands);
                }
            }
            WireMessage::PrepareResult(result) => match result.result {
                OperationResult::Completed => {
                    if let Some(generation) = result.baseline_generation {
                        let _ = self.target_prepared(
                            result.handoff_id,
                            &result.target_token,
                            result.target_process_session_id,
                            generation,
                        );
                    }
                }
                OperationResult::Skipped(reason) => self.skip(result.handoff_id, reason),
            },
            WireMessage::SnapshotOffer(payload) => self.accept_snapshot_offer(host_id, payload),
            WireMessage::ApplyResult(result) => match result.result {
                OperationResult::Completed => {
                    if let RuntimeRole::Authority(coordinator) = &mut self.role {
                        let _ = coordinator.applied(result.handoff_id, result.snapshot_id);
                    }
                }
                OperationResult::Skipped(reason) => self.skip(result.handoff_id, reason),
            },
            WireMessage::ProtocolError(reason) => tracing::debug!(
                event = "clipboard_transfer_rejected",
                host = %host_id,
                reason = reason.code(),
                "clipboard peer reported protocol error"
            ),
            WireMessage::ClipboardHello(_) => {}
        }
    }

    fn accept_snapshot_offer(&mut self, host_id: HostId, payload: ClipboardPayload) {
        if !matches!(self.role, RuntimeRole::Authority(_))
            || payload.handoff.source_token.owner_host_id != host_id
            || self.active_envelope(payload.handoff.handoff_id) != Some(payload.handoff.clone())
        {
            return;
        }
        let Ok(kind) = payload.data.kind() else {
            return;
        };
        let metadata = SnapshotMetadata {
            snapshot_id: payload.snapshot_id,
            kind,
            bytes: payload.data.len(),
        };
        self.pending_payload = Some(payload.clone());
        if self
            .source_captured(
                payload.handoff.handoff_id,
                &payload.handoff.source_token,
                payload.handoff.source_process_session_id,
                metadata,
            )
            .is_err()
        {
            self.pending_payload = None;
        }
    }

    fn publish_authority_state(&self, host: &HostId) {
        let RuntimeRole::Authority(coordinator) = &self.role else {
            return;
        };
        let Some((_, outbound)) = self.network_peers.get(host) else {
            return;
        };
        let active_handoff = coordinator.active().map(|handoff| HandoffEnvelope {
            handoff_id: handoff.id,
            source_token: handoff.source_token.clone(),
            source_process_session_id: handoff.source_process_session_id,
            target_token: handoff.target_token.clone(),
            target_process_session_id: handoff.target_process_session_id,
        });
        let _ = outbound.try_send_control(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: self.process_session_id,
            current_token: coordinator.current_token().clone(),
            active_handoff,
        }));
    }

    fn publish_authority_state_all(&self) {
        for host in self.network_peers.keys() {
            self.publish_authority_state(host);
        }
    }

    fn begin(&mut self, transition: ClipboardTransitionId, target: HostId) {
        let result = match &mut self.role {
            RuntimeRole::Authority(coordinator) => coordinator.begin_handoff(target),
            _ => return,
        };
        match result {
            Ok(begin) => {
                let transfer_ready = self.coordinator().and_then(Coordinator::active).is_some();
                tracing::info!(
                    event = "clipboard_handoff_started",
                    source_host = %begin.source_token.owner_host_id,
                    target_host = %begin.target_token.owner_host_id,
                    handoff_epoch = begin.handoff_id.handoff_epoch.get(),
                    ownership_epoch = begin.target_token.ownership_epoch.get(),
                    transfer_ready,
                    "clipboard handoff started"
                );
                let target_process_session_id = self
                    .coordinator()
                    .and_then(Coordinator::active)
                    .map_or(ProcessSessionId::new(0), |handoff| {
                        handoff.target_process_session_id
                    });
                let commands = begin.commands;
                self.pending = Some(PendingTransition {
                    id: transition,
                    handoff_id: begin.handoff_id,
                    target_token: begin.target_token,
                    target_process_session_id,
                    activated: false,
                });
                self.dispatch(commands);
            }
            Err(error) => self.log_reducer_error(error),
        }
    }

    fn activate(&mut self, transition: ClipboardTransitionId) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.id != transition {
            return;
        }
        let handoff_id = pending.handoff_id;
        let target_token = pending.target_token.clone();
        let target_process_session_id = pending.target_process_session_id;
        let RuntimeRole::Authority(coordinator) = &mut self.role else {
            return;
        };
        match coordinator.ownership_activated(handoff_id, &target_token, target_process_session_id)
        {
            Ok(commands) => {
                if coordinator.active().is_some() {
                    self.pending.as_mut().expect("transition remains").activated = true;
                } else {
                    self.pending = None;
                }
                self.dispatch(commands);
                self.publish_authority_state_all();
            }
            Err(error) => self.log_reducer_error(error),
        }
    }

    fn cancel(&mut self, transition: ClipboardTransitionId, reason: ClipboardReason) {
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.id != transition)
        {
            return;
        }
        self.cancel_current(reason);
    }

    fn cancel_current(&mut self, reason: ClipboardReason) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if let RuntimeRole::Authority(coordinator) = &mut self.role {
            match coordinator.abort(pending.handoff_id) {
                Ok(commands) => self.dispatch(commands),
                Err(error) => self.log_reducer_error(error),
            }
        }
        tracing::debug!(
            event = "clipboard_handoff_canceled",
            handoff_epoch = pending.handoff_id.handoff_epoch.get(),
            reason = reason.code(),
            "clipboard handoff canceled"
        );
    }

    fn peer_session_changed(&mut self, host: HostId, process_session_id: ProcessSessionId) {
        let commands = match &mut self.role {
            RuntimeRole::Authority(coordinator) => {
                coordinator.set_process_session(host, process_session_id)
            }
            _ => Vec::new(),
        };
        self.dispatch(commands);
    }

    fn target_prepared(
        &mut self,
        handoff_id: HandoffId,
        target_token: &OwnershipToken,
        target_process_session_id: ProcessSessionId,
        baseline_generation: NativeGeneration,
    ) -> Result<(), CoordinatorError> {
        let RuntimeRole::Authority(coordinator) = &mut self.role else {
            return Err(CoordinatorError::StaleHandoff);
        };
        let commands = coordinator.target_prepared(
            handoff_id,
            target_token,
            target_process_session_id,
            baseline_generation,
        )?;
        self.dispatch(commands);
        Ok(())
    }

    fn source_captured(
        &mut self,
        handoff_id: HandoffId,
        source_token: &OwnershipToken,
        source_process_session_id: ProcessSessionId,
        snapshot: SnapshotMetadata,
    ) -> Result<(), CoordinatorError> {
        let RuntimeRole::Authority(coordinator) = &mut self.role else {
            return Err(CoordinatorError::StaleHandoff);
        };
        let commands = coordinator.source_captured(
            handoff_id,
            source_token,
            source_process_session_id,
            snapshot,
        )?;
        self.dispatch(commands);
        Ok(())
    }

    fn skip(&mut self, handoff_id: HandoffId, reason: ClipboardReason) {
        if let RuntimeRole::Authority(coordinator) = &mut self.role {
            if coordinator.skip(handoff_id, reason).is_ok() {
                self.pending_payload = None;
            }
        }
    }

    fn coordinator(&self) -> Option<&Coordinator> {
        match &self.role {
            RuntimeRole::Authority(coordinator) => Some(coordinator),
            _ => None,
        }
    }

    fn active_envelope(&self, handoff_id: HandoffId) -> Option<HandoffEnvelope> {
        let handoff = self.coordinator()?.active()?;
        (handoff.id == handoff_id).then(|| HandoffEnvelope {
            handoff_id: handoff.id,
            source_token: handoff.source_token.clone(),
            source_process_session_id: handoff.source_process_session_id,
            target_token: handoff.target_token.clone(),
            target_process_session_id: handoff.target_process_session_id,
        })
    }

    fn dispatch(&mut self, commands: Vec<CoordinatorCommand>) {
        for command in commands {
            match command {
                CoordinatorCommand::PrepareTarget {
                    handoff_id,
                    target_token,
                    target_process_session_id,
                } => {
                    if self.local_host.as_ref() == Some(&target_token.owner_host_id) {
                        if let Err(reason) = self.queue_actor(ActorCommand::PrepareTarget {
                            handoff_id,
                            target_token,
                        }) {
                            self.skip(handoff_id, reason);
                        }
                        continue;
                    }
                    let Some(envelope) = self.active_envelope(handoff_id) else {
                        continue;
                    };
                    if let Err(reason) = self.try_send_control(
                        &target_token.owner_host_id,
                        target_process_session_id,
                        WireMessage::PrepareTarget(envelope),
                    ) {
                        self.skip(handoff_id, reason);
                    }
                }
                CoordinatorCommand::CaptureSource {
                    handoff_id,
                    source_token,
                    source_process_session_id,
                    max_bytes,
                } => {
                    if self.local_host.as_ref() == Some(&source_token.owner_host_id) {
                        if let Err(reason) = self.queue_actor(ActorCommand::CaptureSource {
                            handoff_id,
                            source_token,
                            max_bytes,
                        }) {
                            self.skip(handoff_id, reason);
                        }
                    } else {
                        self.publish_authority_state(&source_token.owner_host_id);
                        if self
                            .network_peers
                            .get(&source_token.owner_host_id)
                            .is_none_or(|(peer, _)| {
                                peer.process_session_id != source_process_session_id
                            })
                        {
                            tracing::debug!(
                                event = "clipboard_snapshot_skipped",
                                handoff_epoch = handoff_id.handoff_epoch.get(),
                                reason = ClipboardReason::StalePeerSession.code(),
                                "clipboard source peer session is unavailable"
                            );
                        }
                    }
                }
                CoordinatorCommand::PublishSnapshot {
                    handoff_id,
                    snapshot_id,
                } => {
                    let source_is_local = self
                        .active_envelope(handoff_id)
                        .and_then(|handoff| {
                            self.local_host
                                .as_ref()
                                .map(|local| handoff.source_token.owner_host_id == *local)
                        })
                        .unwrap_or(false);
                    if source_is_local {
                        if let Err(reason) = self.queue_actor(ActorCommand::PublishSnapshot {
                            handoff_id,
                            snapshot_id,
                        }) {
                            self.skip(handoff_id, reason);
                        }
                    } else {
                        self.publish_pending_payload(handoff_id, snapshot_id);
                    }
                }
                CoordinatorCommand::ActivateTarget {
                    handoff_id,
                    target_token,
                    target_process_session_id,
                } => {
                    if self.local_host.as_ref() == Some(&target_token.owner_host_id) {
                        if let Err(reason) = self.queue_actor(ActorCommand::ActivateTarget {
                            handoff_id,
                            target_token,
                        }) {
                            self.skip(handoff_id, reason);
                        }
                        continue;
                    }
                    let Some(envelope) = self.active_envelope(handoff_id) else {
                        continue;
                    };
                    if let Err(reason) = self.try_send_control(
                        &target_token.owner_host_id,
                        target_process_session_id,
                        WireMessage::OwnershipActivated(envelope),
                    ) {
                        self.skip(handoff_id, reason);
                    }
                }
                CoordinatorCommand::CancelHandoff { handoff_id } => {
                    self.pending_payload = None;
                    let _ = self.queue_actor(ActorCommand::CancelHandoff { handoff_id });
                    for (_, outbound) in self.network_peers.values() {
                        outbound.cancel_handoff(handoff_id);
                        let _ = outbound.try_send_control(WireMessage::CancelHandoff(handoff_id));
                    }
                }
            }
        }
    }

    fn dispatch_peer(&mut self, commands: Vec<PeerCommand>) {
        let mut queue = VecDeque::from(commands);
        while let Some(command) = queue.pop_front() {
            match command {
                PeerCommand::Actor(actor_command) => {
                    if let Err(reason) = self.queue_actor(actor_command.clone()) {
                        if let RuntimeRole::Peer(peer) = &mut self.role {
                            queue.extend(peer.actor_command_failed(&actor_command, reason));
                        }
                    }
                }
                PeerCommand::SendControl(message) => self.send_to_server_control(message),
                PeerCommand::SendPayload(message) => self.send_to_server_payload(message),
            }
        }
    }

    fn handle_actor_event(&mut self, command: ActorCommand, event: ActorEvent) {
        match &event {
            ActorEvent::Prepared {
                handoff_id,
                target_token,
                ..
            } => {
                tracing::info!(
                    event = "clipboard_target_prepared",
                    target_host = %target_token.owner_host_id,
                    handoff_epoch = handoff_id.handoff_epoch.get(),
                    ownership_epoch = target_token.ownership_epoch.get(),
                    "clipboard target baseline prepared"
                );
            }
            ActorEvent::Captured {
                handoff_id,
                source_token,
                snapshot_id,
                bytes,
                ..
            } => {
                tracing::info!(
                    event = "clipboard_snapshot_captured",
                    source_host = %source_token.owner_host_id,
                    handoff_epoch = handoff_id.handoff_epoch.get(),
                    snapshot_sequence = snapshot_id.sequence.get(),
                    bytes,
                    "clipboard snapshot captured"
                );
            }
            ActorEvent::Skipped { handoff_id, reason }
            | ActorEvent::BackendUnavailable { handoff_id, reason } => {
                trace_actor_skip(&command, *handoff_id, *reason);
            }
            _ => {}
        }

        if let RuntimeRole::Peer(peer) = &mut self.role {
            let commands = peer.handle_actor_event(&command, event);
            self.dispatch_peer(commands);
            return;
        }

        match event {
            ActorEvent::Prepared {
                handoff_id,
                target_token,
                process_session_id,
                baseline_generation,
            } => {
                let _ = self.target_prepared(
                    handoff_id,
                    &target_token,
                    process_session_id,
                    baseline_generation,
                );
            }
            ActorEvent::Captured {
                handoff_id,
                source_token,
                snapshot_id,
                kind,
                bytes,
            } => {
                let _ = self.source_captured(
                    handoff_id,
                    &source_token,
                    self.process_session_id,
                    SnapshotMetadata {
                        snapshot_id,
                        kind,
                        bytes,
                    },
                );
            }
            ActorEvent::Staged { handoff_id, .. } => {
                if let RuntimeRole::Authority(coordinator) = &mut self.role {
                    let _ = coordinator.snapshot_staged(handoff_id);
                }
            }
            ActorEvent::Applied(identity) => {
                if let RuntimeRole::Authority(coordinator) = &mut self.role {
                    let _ = coordinator.applied(identity.handoff_id, identity.snapshot_id);
                }
            }
            ActorEvent::Skipped { handoff_id, reason }
            | ActorEvent::BackendUnavailable { handoff_id, reason } => {
                if let Some(handoff_id) = handoff_id {
                    self.skip(handoff_id, reason);
                }
            }
            ActorEvent::AuthoritySynchronized { .. }
            | ActorEvent::Generation(_)
            | ActorEvent::ProvisionalCaptured { .. }
            | ActorEvent::Activated { .. }
            | ActorEvent::Published { .. }
            | ActorEvent::Canceled { .. }
            | ActorEvent::Shutdown => {}
        }
    }

    fn handle_actor_payload(&mut self, payload: ActorPayload) {
        if let Some(handoff) = self.active_envelope(payload.handoff_id) {
            if handoff.source_token == payload.source_token
                && handoff.source_process_session_id == self.process_session_id
                && payload.snapshot_id.source_process_session_id == self.process_session_id
            {
                self.publish_payload(ClipboardPayload {
                    handoff,
                    snapshot_id: payload.snapshot_id,
                    data: payload.data,
                });
            }
            return;
        }
        if let RuntimeRole::Peer(peer) = &self.role {
            let commands = peer.handle_actor_payload(payload);
            self.dispatch_peer(commands);
        }
    }

    fn publish_pending_payload(&mut self, handoff_id: HandoffId, snapshot_id: SnapshotId) {
        let Some(payload) = self.pending_payload.take() else {
            return;
        };
        if payload.handoff.handoff_id != handoff_id || payload.snapshot_id != snapshot_id {
            return;
        }
        self.publish_payload(payload);
    }

    fn publish_payload(&mut self, payload: ClipboardPayload) {
        let Some(active) = self.coordinator().and_then(Coordinator::active) else {
            return;
        };
        if active.id != payload.handoff.handoff_id
            || active.source_token != payload.handoff.source_token
            || active.target_token != payload.handoff.target_token
        {
            return;
        }
        if self.local_host.as_ref() == Some(&active.target_host) {
            let Some(preparation) = active.target_preparation else {
                return;
            };
            let command = ActorCommand::StageSnapshot(StagedSnapshot {
                handoff_id: payload.handoff.handoff_id,
                snapshot_id: payload.snapshot_id,
                target_token: payload.handoff.target_token,
                target_process_session_id: payload.handoff.target_process_session_id,
                baseline_generation: preparation.baseline_generation,
                data: payload.data,
            });
            if let Err(reason) = self.queue_actor(command) {
                self.skip(payload.handoff.handoff_id, reason);
            }
            return;
        }
        let handoff_id = payload.handoff.handoff_id;
        let target_host = payload.handoff.target_token.owner_host_id.clone();
        let target_session = payload.handoff.target_process_session_id;
        let Some((peer, outbound)) = self.network_peers.get(&target_host) else {
            self.skip(handoff_id, ClipboardReason::ChannelUnavailable);
            return;
        };
        if peer.process_session_id != target_session
            || outbound
                .try_send_payload(WireMessage::SnapshotDeliver(payload))
                .is_err()
        {
            self.skip(handoff_id, ClipboardReason::ChannelUnavailable);
        }
    }

    fn send_to_server_control(&self, message: WireMessage) {
        let RuntimeRole::Peer(peer) = &self.role else {
            return;
        };
        let server_host = peer.server_host();
        if let Some((_, outbound)) = self.network_peers.get(server_host) {
            if let Err(error) = outbound.try_send_control(message) {
                tracing::debug!(
                    event = "clipboard_transfer_rejected",
                    host = %server_host,
                    reason = error.reason().code(),
                    "clipboard response could not be queued"
                );
                outbound.shutdown();
            }
        }
    }

    fn send_to_server_payload(&self, message: WireMessage) {
        let RuntimeRole::Peer(peer) = &self.role else {
            return;
        };
        let server_host = peer.server_host();
        if let Some((_, outbound)) = self.network_peers.get(server_host) {
            if let Err(error) = outbound.try_send_payload(message) {
                tracing::debug!(
                    event = "clipboard_transfer_rejected",
                    host = %server_host,
                    reason = error.reason().code(),
                    "clipboard snapshot offer could not be queued"
                );
                outbound.shutdown();
            }
        }
    }

    fn try_send_control(
        &self,
        host: &HostId,
        process_session_id: ProcessSessionId,
        message: WireMessage,
    ) -> Result<(), ClipboardReason> {
        let Some((peer, outbound)) = self.network_peers.get(host) else {
            return Err(ClipboardReason::ChannelUnavailable);
        };
        if peer.process_session_id != process_session_id {
            return Err(ClipboardReason::StalePeerSession);
        }
        if let Err(error) = outbound.try_send_control(message) {
            let reason = error.reason();
            tracing::debug!(
                event = "clipboard_transfer_rejected",
                host = %host,
                reason = reason.code(),
                "clipboard control message could not be queued"
            );
            outbound.shutdown();
            return Err(reason);
        }
        Ok(())
    }

    fn log_reducer_error(&self, error: CoordinatorError) {
        tracing::debug!(
            event = "clipboard_snapshot_skipped",
            reason = error.reason().code(),
            "clipboard coordinator rejected stale or unavailable work"
        );
    }
}

fn trace_actor_skip(
    command: &ActorCommand,
    handoff_id: Option<HandoffId>,
    reason: ClipboardReason,
) {
    match command {
        ActorCommand::StageSnapshot(stage) => tracing::info!(
            event = "clipboard_apply_skipped",
            handoff_epoch = stage.handoff_id.handoff_epoch.get(),
            snapshot_sequence = stage.snapshot_id.sequence.get(),
            reason = reason.code(),
            "clipboard snapshot apply skipped"
        ),
        ActorCommand::PublishSnapshot {
            handoff_id,
            snapshot_id,
        } => tracing::info!(
            event = "clipboard_snapshot_skipped",
            handoff_epoch = handoff_id.handoff_epoch.get(),
            snapshot_sequence = snapshot_id.sequence.get(),
            reason = reason.code(),
            "clipboard snapshot publication skipped"
        ),
        _ => {
            if let Some(handoff_id) = handoff_id {
                tracing::info!(
                    event = "clipboard_snapshot_skipped",
                    handoff_epoch = handoff_id.handoff_epoch.get(),
                    reason = reason.code(),
                    "clipboard actor work skipped"
                );
            } else {
                tracing::info!(
                    event = "clipboard_snapshot_skipped",
                    reason = reason.code(),
                    "clipboard actor work skipped"
                );
            }
        }
    }
}

async fn forward_actor_completion(
    command: ActorCommand,
    completion: oneshot::Receiver<ActorEvent>,
    completion_tx: mpsc::Sender<(ActorCommand, ActorEvent)>,
) {
    let Ok(event) = completion.await else {
        return;
    };
    if completion_tx.send((command, event)).await.is_err() {
        tracing::debug!(
            event = "clipboard_snapshot_skipped",
            reason = ClipboardReason::ChannelUnavailable.code(),
            "clipboard actor completion receiver is closed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_clipboard::{
        AuthenticatedPeer, AuthorizedPeers, CLIPBOARD_TEXT_V1, CertificateFingerprint,
        ClipboardBackend, ClipboardData, ClipboardHello, ClipboardKind, HandoffEpoch,
        OwnershipEpoch, PeerRegistry, RegistrationOutcome, SnapshotId, SnapshotSequence,
        authenticate_hello, read_frame, run_writer, spawn_actor, transport_queues,
    };
    use std::{net::SocketAddr, time::Duration};
    use tokio_util::sync::CancellationToken;

    use crate::clipboard_transport::{ClipboardPeerConfig, PeerEndpoint};
    use crate::notification::SystemNotifier;

    struct MemoryBackend {
        generation: u64,
        data: ClipboardData,
    }

    impl MemoryBackend {
        fn new(text: &str) -> Self {
            Self {
                generation: 1,
                data: ClipboardData::text(text.as_bytes()).unwrap(),
            }
        }
    }

    impl ClipboardBackend for MemoryBackend {
        fn generation(&mut self) -> Result<NativeGeneration, ClipboardReason> {
            Ok(NativeGeneration::new(self.generation))
        }

        fn capture(&mut self, _max_bytes: usize) -> Result<ClipboardData, ClipboardReason> {
            Ok(self.data.clone())
        }

        fn apply(
            &mut self,
            expected_generation: NativeGeneration,
            data: &ClipboardData,
        ) -> Result<NativeGeneration, ClipboardReason> {
            if NativeGeneration::new(self.generation) != expected_generation {
                return Err(ClipboardReason::DestinationChanged);
            }
            self.data = data.clone();
            self.generation += 1;
            Ok(NativeGeneration::new(self.generation))
        }
    }

    fn config(enabled: bool) -> ClipboardConfig {
        ClipboardConfig {
            enabled,
            max_bytes: 1024,
        }
    }

    fn authority() -> RuntimeCore {
        RuntimeCore::authority(
            config(true),
            HostId::from("linux"),
            ProcessSessionId::new(10),
            AuthoritySessionId::new(20),
        )
    }

    fn attach_memory_actor(
        core: &mut RuntimeCore,
        text: &str,
    ) -> (SpawnedActor, mpsc::Receiver<(ActorCommand, ActorEvent)>) {
        let (completion_tx, completion_rx) = mpsc::channel(ACTOR_COMPLETION_CLASS_COUNT);
        core.actor_completion_tx = Some(completion_tx);
        let spawned = spawn_actor(
            "test-clipboard-actor",
            MemoryBackend::new(text),
            core.process_session_id,
            core.local_host.clone().expect("local host"),
            core.actor_initial_token().expect("initial token"),
        )
        .expect("spawn memory actor");
        core.install_actor(spawned.handle.clone());
        (spawned, completion_rx)
    }

    fn negotiated_peer(host: &str, process_session_id: ProcessSessionId) -> NegotiatedPeer {
        let host_id = HostId::from(host);
        let authenticated = AuthenticatedPeer {
            host_id: host_id.clone(),
            fingerprint: CertificateFingerprint::from_certificate(host.as_bytes()),
        };
        let hello = ClipboardHello {
            host_id,
            process_session_id,
            offered_capabilities: CLIPBOARD_TEXT_V1,
            max_receive_bytes: 1024,
        };
        let authenticated_hello = authenticate_hello(authenticated, hello).unwrap();
        match PeerRegistry::default()
            .register(&authenticated_hello, 1024)
            .unwrap()
        {
            RegistrationOutcome::Accepted(peer) => peer,
            _ => unreachable!(),
        }
    }

    async fn read_next_frames(
        receiver: &mut lan_mouse_clipboard::TransportReceiver,
        count: usize,
    ) -> Vec<WireMessage> {
        let cancellation = CancellationToken::new();
        let (mut reader, mut writer) = tokio::io::duplex(8192);
        tokio::select! {
            result = async {
                let mut messages = Vec::with_capacity(count);
                for _ in 0..count {
                    messages.push(
                        read_frame(&mut reader, 1024, Duration::from_secs(1), &cancellation)
                            .await?,
                    );
                }
                Ok::<_, lan_mouse_clipboard::FrameError>(messages)
            } => result.unwrap(),
            result = run_writer(&mut writer, receiver, 1024, Duration::from_secs(1)) => {
                panic!("transport writer ended before {count} frames: {result:?}")
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn server_to_remote_orders_begin_before_activation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut core = authority();
                let (mut actor, mut completions) = attach_memory_actor(&mut core, "hello");
                let remote_process = ProcessSessionId::new(30);
                let (outbound, mut receiver) = transport_queues();
                core.network_peers.insert(
                    HostId::from("windows"),
                    (negotiated_peer("windows", remote_process), outbound),
                );
                core.peer_session_changed(HostId::from("windows"), remote_process);
                let transition = ClipboardTransitionId::Outgoing { lease_epoch: 7 };

                core.handle(ServiceHook::Begin {
                    transition,
                    target: HostId::from("windows"),
                });
                let pending = core.pending.as_ref().unwrap();
                let handoff_id = pending.handoff_id;
                let target_token = pending.target_token.clone();

                let frames = read_next_frames(&mut receiver, 1).await;
                assert!(matches!(frames[0], WireMessage::PrepareTarget(_)));

                let (cmd, event) = completions.recv().await.unwrap();
                assert!(matches!(event, ActorEvent::Captured { .. }));
                core.handle_actor_event(cmd, event);

                core.target_prepared(
                    handoff_id,
                    &target_token,
                    remote_process,
                    NativeGeneration::new(4),
                )
                .unwrap();

                let payload = actor.payload_rx.recv().await.unwrap();
                core.handle_actor_payload(payload);
                core.handle(ServiceHook::Activate { transition });

                let frames = read_next_frames(&mut receiver, 2).await;
                assert!(matches!(frames[0], WireMessage::SnapshotDeliver(_)));
                assert!(matches!(frames[1], WireMessage::OwnershipActivated(_)));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn framed_handoff_prepares_and_delivers_before_remote_activation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut core = authority();
                let (_actor, _completions) = attach_memory_actor(&mut core, "hello");
                let remote_process = ProcessSessionId::new(30);
                let remote_host = HostId::from("windows");
                core.peer_session_changed(remote_host.clone(), remote_process);
                let (outbound, mut receiver) = transport_queues();
                core.network_peers.insert(
                    remote_host.clone(),
                    (negotiated_peer("windows", remote_process), outbound),
                );
                let transition = ClipboardTransitionId::Outgoing { lease_epoch: 11 };
                core.handle(ServiceHook::Begin {
                    transition,
                    target: remote_host,
                });
                let handoff = core.coordinator().unwrap().active().unwrap().clone();
                let first = read_next_frames(&mut receiver, 1).await;
                assert!(matches!(first[0], WireMessage::PrepareTarget(_)));

                core.target_prepared(
                    handoff.id,
                    &handoff.target_token,
                    remote_process,
                    NativeGeneration::new(7),
                )
                .unwrap();
                let snapshot_id = SnapshotId {
                    source_process_session_id: ProcessSessionId::new(10),
                    sequence: SnapshotSequence::new(1),
                };
                core.handle_actor_event(
                    ActorCommand::CaptureSource {
                        handoff_id: handoff.id,
                        source_token: handoff.source_token.clone(),
                        max_bytes: 1024,
                    },
                    ActorEvent::Captured {
                        handoff_id: handoff.id,
                        source_token: handoff.source_token.clone(),
                        snapshot_id,
                        kind: ClipboardKind::Text,
                        bytes: 5,
                    },
                );
                core.handle_actor_payload(ActorPayload {
                    handoff_id: handoff.id,
                    snapshot_id,
                    source_token: handoff.source_token,
                    data: ClipboardData::text(b"hello".to_vec()).unwrap(),
                });
                core.handle(ServiceHook::Activate { transition });

                let messages = read_next_frames(&mut receiver, 2).await;
                assert!(matches!(messages[0], WireMessage::SnapshotDeliver(_)));
                assert!(matches!(messages[1], WireMessage::OwnershipActivated(_)));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn framed_handoff_accepts_prepare_ack_after_remote_activation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut core = authority();
                let (_actor, _completions) = attach_memory_actor(&mut core, "late");
                let remote_process = ProcessSessionId::new(30);
                let remote_host = HostId::from("windows");
                core.peer_session_changed(remote_host.clone(), remote_process);
                let (outbound, mut receiver) = transport_queues();
                core.network_peers.insert(
                    remote_host.clone(),
                    (negotiated_peer("windows", remote_process), outbound),
                );
                let transition = ClipboardTransitionId::Outgoing { lease_epoch: 12 };
                core.handle(ServiceHook::Begin {
                    transition,
                    target: remote_host,
                });
                let handoff = core.coordinator().unwrap().active().unwrap().clone();
                core.handle(ServiceHook::Activate { transition });

                let first = read_next_frames(&mut receiver, 2).await;
                assert!(matches!(first[0], WireMessage::PrepareTarget(_)));
                assert!(matches!(first[1], WireMessage::OwnershipActivated(_)));

                core.target_prepared(
                    handoff.id,
                    &handoff.target_token,
                    remote_process,
                    NativeGeneration::new(8),
                )
                .unwrap();

                let snapshot_id = SnapshotId {
                    source_process_session_id: ProcessSessionId::new(10),
                    sequence: SnapshotSequence::new(2),
                };
                core.handle_actor_event(
                    ActorCommand::CaptureSource {
                        handoff_id: handoff.id,
                        source_token: handoff.source_token.clone(),
                        max_bytes: 1024,
                    },
                    ActorEvent::Captured {
                        handoff_id: handoff.id,
                        source_token: handoff.source_token.clone(),
                        snapshot_id,
                        kind: ClipboardKind::Text,
                        bytes: 4,
                    },
                );
                core.handle_actor_payload(ActorPayload {
                    handoff_id: handoff.id,
                    snapshot_id,
                    source_token: handoff.source_token,
                    data: ClipboardData::text(b"late".to_vec()).unwrap(),
                });

                let delivered = read_next_frames(&mut receiver, 1).await;
                assert!(matches!(delivered[0], WireMessage::SnapshotDeliver(_)));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn peer_prepare_completion_does_not_wait_for_authority_state_snapshot() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let local_process = ProcessSessionId::new(40);
                let server_process = ProcessSessionId::new(10);
                let server_host = HostId::from("linux");
                let mut core = RuntimeCore::peer(
                    config(true),
                    HostId::from("mac"),
                    server_host.clone(),
                    local_process,
                    Arc::new(RwLock::new(None)),
                );
                let (_actor, _completions) = attach_memory_actor(&mut core, "initial");
                let (outbound, mut receiver) = transport_queues();
                core.network_peers.insert(
                    server_host,
                    (negotiated_peer("linux", server_process), outbound),
                );
                let handoff = HandoffEnvelope {
                    handoff_id: HandoffId {
                        authority_session_id: AuthoritySessionId::new(20),
                        handoff_epoch: HandoffEpoch::new(1),
                    },
                    source_token: OwnershipToken {
                        authority_session_id: AuthoritySessionId::new(20),
                        ownership_epoch: OwnershipEpoch::new(0),
                        owner_host_id: HostId::from("linux"),
                    },
                    source_process_session_id: server_process,
                    target_token: OwnershipToken {
                        authority_session_id: AuthoritySessionId::new(20),
                        ownership_epoch: OwnershipEpoch::new(1),
                        owner_host_id: HostId::from("mac"),
                    },
                    target_process_session_id: local_process,
                };

                core.handle_wire_message(
                    HostId::from("linux"),
                    WireMessage::PrepareTarget(handoff.clone()),
                );
                let RuntimeRole::Peer(peer) = &core.role else {
                    unreachable!();
                };
                assert!(peer.authority_state().is_none());
                core.handle_actor_event(
                    ActorCommand::PrepareTarget {
                        handoff_id: handoff.handoff_id,
                        target_token: handoff.target_token.clone(),
                    },
                    ActorEvent::Prepared {
                        handoff_id: handoff.handoff_id,
                        target_token: handoff.target_token.clone(),
                        process_session_id: local_process,
                        baseline_generation: NativeGeneration::new(7),
                    },
                );

                let frames = read_next_frames(&mut receiver, 1).await;
                let WireMessage::PrepareResult(result) = &frames[0] else {
                    panic!("expected prepare result");
                };
                assert_eq!(result.handoff_id, handoff.handoff_id);
                assert_eq!(result.target_token, handoff.target_token);
                assert_eq!(result.target_process_session_id, local_process);
                assert_eq!(result.baseline_generation, Some(NativeGeneration::new(7)));
                assert_eq!(result.result, OperationResult::Completed);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn activation_before_prepare_ack_retains_clipboard_handoff() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut core = authority();
                let (_actor, _completions) = attach_memory_actor(&mut core, "data");
                let remote_process = ProcessSessionId::new(40);
                let (outbound, mut receiver) = transport_queues();
                core.network_peers.insert(
                    HostId::from("mac"),
                    (negotiated_peer("mac", remote_process), outbound),
                );
                core.peer_session_changed(HostId::from("mac"), remote_process);
                let transition = ClipboardTransitionId::Outgoing { lease_epoch: 8 };
                core.handle(ServiceHook::Begin {
                    transition,
                    target: HostId::from("mac"),
                });
                let target_token = core.pending.as_ref().unwrap().target_token.clone();

                core.handle(ServiceHook::Activate { transition });

                assert!(core.pending.as_ref().unwrap().activated);
                let RuntimeRole::Authority(coordinator) = &core.role else {
                    unreachable!();
                };
                assert_eq!(coordinator.current_token(), &target_token);
                assert!(coordinator.active().is_some());
                assert!(coordinator.last_terminal().is_none());

                let frames = read_next_frames(&mut receiver, 2).await;
                assert!(matches!(frames[0], WireMessage::PrepareTarget(_)));
                assert!(matches!(frames[1], WireMessage::OwnershipActivated(_)));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_cancel_does_not_cancel_newer_handoff() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut core = authority();
                let (_actor, _completions) = attach_memory_actor(&mut core, "data");
                let windows_process = ProcessSessionId::new(30);
                let mac_process = ProcessSessionId::new(40);
                let (windows_outbound, _windows_receiver) = transport_queues();
                let (mac_outbound, _mac_receiver) = transport_queues();
                core.network_peers.insert(
                    HostId::from("windows"),
                    (
                        negotiated_peer("windows", windows_process),
                        windows_outbound,
                    ),
                );
                core.network_peers.insert(
                    HostId::from("mac"),
                    (negotiated_peer("mac", mac_process), mac_outbound),
                );
                core.peer_session_changed(HostId::from("windows"), windows_process);
                core.peer_session_changed(HostId::from("mac"), mac_process);
                let old = ClipboardTransitionId::Outgoing { lease_epoch: 1 };
                let new = ClipboardTransitionId::Outgoing { lease_epoch: 2 };
                core.handle(ServiceHook::Begin {
                    transition: old,
                    target: HostId::from("windows"),
                });
                core.handle(ServiceHook::Begin {
                    transition: new,
                    target: HostId::from("mac"),
                });
                let new_handoff = core.pending.as_ref().unwrap().handoff_id;

                core.handle(ServiceHook::Cancel {
                    transition: old,
                    reason: ClipboardReason::Canceled,
                });

                assert_eq!(core.pending.as_ref().unwrap().handoff_id, new_handoff);
            })
            .await;
    }

    #[test]
    fn disabled_runtime_tracks_owner_without_clipboard_effects() {
        let mut core = RuntimeCore::authority(
            config(false),
            HostId::from("linux"),
            ProcessSessionId::new(10),
            AuthoritySessionId::new(20),
        );
        let transition = ClipboardTransitionId::Outgoing { lease_epoch: 9 };
        core.handle(ServiceHook::Begin {
            transition,
            target: HostId::from("windows"),
        });
        let target_token = core.pending.as_ref().unwrap().target_token.clone();

        core.handle(ServiceHook::Activate { transition });

        let RuntimeRole::Authority(coordinator) = &core.role else {
            unreachable!();
        };
        assert!(coordinator.active().is_none());
        assert_eq!(coordinator.current_token(), &target_token);
    }

    #[test]
    fn queue_actor_returns_backend_unavailable_when_actor_is_missing() {
        let core = authority();
        assert_eq!(
            core.queue_actor(ActorCommand::ObserveGeneration),
            Err(ClipboardReason::BackendUnavailable)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_local_actor_skips_handoff_with_backend_unavailable() {
        // Authority skips when its local actor is unavailable.
        let mut core = authority();
        let remote_process = ProcessSessionId::new(30);
        let (outbound, _receiver) = transport_queues();
        core.network_peers.insert(
            HostId::from("windows"),
            (negotiated_peer("windows", remote_process), outbound),
        );
        core.peer_session_changed(HostId::from("windows"), remote_process);
        core.handle(ServiceHook::Begin {
            transition: ClipboardTransitionId::Outgoing { lease_epoch: 1 },
            target: HostId::from("windows"),
        });
        let coordinator = core.coordinator().unwrap();
        assert!(coordinator.active().is_none());
        assert_eq!(
            coordinator.last_terminal().map(|(_, result)| result),
            Some(&Err(ClipboardReason::BackendUnavailable))
        );

        // Peer responds with PrepareResult(Skipped(BackendUnavailable)) when its local actor is missing.
        let local_process = ProcessSessionId::new(40);
        let server_process = ProcessSessionId::new(10);
        let server_host = HostId::from("linux");
        let mut peer_core = RuntimeCore::peer(
            config(true),
            HostId::from("mac"),
            server_host.clone(),
            local_process,
            Arc::new(RwLock::new(None)),
        );
        let (peer_outbound, mut peer_receiver) = transport_queues();
        peer_core.network_peers.insert(
            server_host,
            (negotiated_peer("linux", server_process), peer_outbound),
        );
        let handoff = HandoffEnvelope {
            handoff_id: HandoffId {
                authority_session_id: AuthoritySessionId::new(20),
                handoff_epoch: HandoffEpoch::new(1),
            },
            source_token: OwnershipToken {
                authority_session_id: AuthoritySessionId::new(20),
                ownership_epoch: OwnershipEpoch::new(0),
                owner_host_id: HostId::from("linux"),
            },
            source_process_session_id: server_process,
            target_token: OwnershipToken {
                authority_session_id: AuthoritySessionId::new(20),
                ownership_epoch: OwnershipEpoch::new(1),
                owner_host_id: HostId::from("mac"),
            },
            target_process_session_id: local_process,
        };
        peer_core.handle_wire_message(HostId::from("linux"), WireMessage::PrepareTarget(handoff));
        let frames = read_next_frames(&mut peer_receiver, 1).await;
        let WireMessage::PrepareResult(result) = &frames[0] else {
            panic!("expected prepare result skip");
        };
        assert_eq!(
            result.result,
            OperationResult::Skipped(ClipboardReason::BackendUnavailable)
        );
    }

    fn test_tls_identity(name: &str) -> TlsIdentity {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed([name.to_string()]).unwrap();
        TlsIdentity::new(
            vec![cert.der().to_owned()],
            Arc::<[u8]>::from(key_pair.serialize_der()),
        )
        .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_exit_keeps_clipboard_transport_connection_open() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let authority_identity = test_tls_identity("linux");
                let peer_identity = test_tls_identity("mac");
                let authority_fp = authority_identity.fingerprint();
                let peer_fp = peer_identity.fingerprint();

                // Reserve an ephemeral port for the peer's TLS listener.
                let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = probe.local_addr().unwrap().port();
                drop(probe);

                let authority_session_id = AuthoritySessionId::new(99);
                let peer_session_id = ProcessSessionId::new(200);
                let authority_process_id = ProcessSessionId::new(100);

                let peer_transport_config = ClipboardTransportConfig {
                    enabled: true,
                    local_host: HostId::from("mac"),
                    process_session_id: peer_session_id,
                    max_bytes: 1024,
                    capabilities: text_v1_capability(true),
                    port,
                    identity: peer_identity,
                    peers: Vec::new(),
                    authorized_peers: AuthorizedPeers::new([(authority_fp, HostId::from("linux"))]),
                    role: ClipboardTransportRole::Peer {
                        authority_session_id: Arc::new(RwLock::new(None)),
                    },
                };
                let mut peer_transport = ClipboardTransport::start(peer_transport_config);

                let authority_transport_config = ClipboardTransportConfig {
                    enabled: true,
                    local_host: HostId::from("linux"),
                    process_session_id: authority_process_id,
                    max_bytes: 1024,
                    capabilities: text_v1_capability(true),
                    port: 0,
                    identity: authority_identity,
                    peers: vec![ClipboardPeerConfig {
                        host_id: HostId::from("mac"),
                        fingerprint: peer_fp,
                        endpoints: vec![PeerEndpoint::Ip(SocketAddr::from(([127, 0, 0, 1], port)))],
                    }],
                    authorized_peers: AuthorizedPeers::new([(peer_fp, HostId::from("mac"))]),
                    role: ClipboardTransportRole::Authority {
                        authority_session_id,
                    },
                };

                let mut core = RuntimeCore::authority(
                    config(true),
                    HostId::from("linux"),
                    authority_process_id,
                    authority_session_id,
                );
                let (completion_tx, completion_rx) = mpsc::channel(ACTOR_COMPLETION_CLASS_COUNT);
                core.actor_completion_tx = Some(completion_tx);
                let (hook_tx, hook_rx) = mpsc::channel(SERVICE_HOOK_CLASS_COUNT);
                let (actor_init_tx, actor_init_rx) = oneshot::channel();

                let spawned = spawn_actor(
                    "test-lifecycle-actor",
                    MemoryBackend::new("hello"),
                    authority_process_id,
                    HostId::from("linux"),
                    core.actor_initial_token().unwrap(),
                )
                .unwrap();
                let actor_handle = spawned.handle.clone();

                let runtime_task = tokio::task::spawn_local(run(
                    core,
                    hook_rx,
                    Some(authority_transport_config),
                    Some(actor_init_rx),
                    completion_rx,
                    SystemNotifier::disabled(),
                ));

                // Wait for peer to connect and receive initial AuthorityState BEFORE actor is ready.
                let connected = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match peer_transport.event().await {
                            Some(ClipboardTransportEvent::Connected { peer, .. }) => break peer,
                            Some(_) => continue,
                            None => panic!("peer transport ended unexpectedly"),
                        }
                    }
                })
                .await
                .expect("peer connected before actor startup");
                assert_eq!(connected.effective_max_bytes, Some(1024));

                // Deliver actor startup and verify no disconnect occurs.
                assert!(actor_init_tx.send(Ok(spawned)).is_ok());
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Trigger actor exit (simulating compositor/backend restart) and verify connection stays open.
                let _ = actor_handle.try_request(ActorCommand::Shutdown);
                let disconnect_check = tokio::time::timeout(Duration::from_millis(150), async {
                    loop {
                        match peer_transport.event().await {
                            Some(ClipboardTransportEvent::Disconnected { .. }) => return true,
                            Some(_) => continue,
                            None => return true,
                        }
                    }
                })
                .await;
                assert!(
                    disconnect_check.is_err(),
                    "peer transport must not disconnect when local actor starts or exits"
                );

                let _ = hook_tx.send(ServiceHook::Shutdown).await;
                let _ = runtime_task.await;
                peer_transport.shutdown();
            })
            .await;
    }

    #[test]
    fn full_or_closed_hook_queue_never_blocks_input_caller() {
        let (hook_tx, _hook_rx) = mpsc::channel(1);
        let handle = ClipboardHandle { hook_tx };
        assert!(handle.capture_provisional());
        assert!(!handle.capture_provisional());

        let (hook_tx, hook_rx) = mpsc::channel(1);
        drop(hook_rx);
        let handle = ClipboardHandle { hook_tx };
        assert!(!handle.capture_provisional());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_actor_completion_queue_backpressures_without_dropping_result() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (completion_tx, mut completion_rx) = mpsc::channel(1);
                completion_tx
                    .send((ActorCommand::Shutdown, ActorEvent::Shutdown))
                    .await
                    .unwrap();
                let handoff_id = HandoffId {
                    authority_session_id: AuthoritySessionId::new(20),
                    handoff_epoch: HandoffEpoch::new(3),
                };
                let (actor_tx, actor_rx) = oneshot::channel();
                let task = tokio::task::spawn_local(forward_actor_completion(
                    ActorCommand::CancelHandoff { handoff_id },
                    actor_rx,
                    completion_tx,
                ));
                actor_tx.send(ActorEvent::Canceled { handoff_id }).unwrap();
                tokio::task::yield_now().await;
                assert!(!task.is_finished());

                assert!(matches!(
                    completion_rx.recv().await,
                    Some((ActorCommand::Shutdown, ActorEvent::Shutdown))
                ));
                assert!(matches!(
                    completion_rx.recv().await,
                    Some((
                        ActorCommand::CancelHandoff { handoff_id: delivered_command },
                        ActorEvent::Canceled { handoff_id: delivered_event },
                    )) if delivered_command == handoff_id && delivered_event == handoff_id
                ));
                task.await.unwrap();
            })
            .await;
    }

    #[test]
    fn fallback_transition_has_distinct_identity_class() {
        assert_ne!(
            ClipboardTransitionId::Fallback { release_epoch: 3 },
            ClipboardTransitionId::Outgoing { lease_epoch: 3 }
        );
        assert_eq!(
            HandoffId {
                authority_session_id: AuthoritySessionId::new(1),
                handoff_epoch: HandoffEpoch::new(1),
            }
            .handoff_epoch
            .get(),
            1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn remote_fallback_publishes_provisional_handoff_before_activation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut core = authority();
                let (_actor, _completions) = attach_memory_actor(&mut core, "initial");
                let remote_session = ProcessSessionId::new(30);
                let (outbound, _outgoing_receiver) = transport_queues();
                core.network_peers.insert(
                    HostId::from("windows"),
                    (negotiated_peer("windows", remote_session), outbound),
                );
                core.peer_session_changed(HostId::from("windows"), remote_session);

                let outgoing = ClipboardTransitionId::Outgoing { lease_epoch: 1 };
                core.handle(ServiceHook::Begin {
                    transition: outgoing,
                    target: HostId::from("windows"),
                });
                let outgoing_pending = core.pending.as_ref().unwrap();
                core.target_prepared(
                    outgoing_pending.handoff_id,
                    &outgoing_pending.target_token.clone(),
                    remote_session,
                    NativeGeneration::new(1),
                )
                .unwrap();
                core.handle(ServiceHook::Activate {
                    transition: outgoing,
                });

                let (outbound, mut receiver) = transport_queues();
                core.network_peers.insert(
                    HostId::from("windows"),
                    (negotiated_peer("windows", remote_session), outbound),
                );
                core.handle(ServiceHook::Begin {
                    transition: ClipboardTransitionId::Fallback { release_epoch: 4 },
                    target: HostId::from("linux"),
                });

                let messages = read_next_frames(&mut receiver, 2).await;
                assert!(matches!(messages[0], WireMessage::CancelHandoff(_)));
                let WireMessage::AuthorityState(state) = &messages[1] else {
                    panic!("expected authority state before fallback activation");
                };
                let handoff = state.active_handoff.as_ref().expect("fallback handoff");
                assert_eq!(handoff.source_token.owner_host_id, HostId::from("windows"));
                assert_eq!(handoff.target_token.owner_host_id, HostId::from("linux"));
                assert_eq!(
                    core.coordinator().unwrap().current_token().owner_host_id,
                    HostId::from("windows")
                );
            })
            .await;
    }
}
