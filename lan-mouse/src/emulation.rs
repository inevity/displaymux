use crate::config::local_commit;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use futures::StreamExt;
use input_emulation::{EmulationHandle, InputEmulation, InputEmulationError};
use input_event::Event;
use lan_mouse_proto::{Ownership, Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    future,
    net::SocketAddr,
    pin::Pin,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    sync::oneshot,
    task::{JoinHandle, spawn_local},
    time::Sleep,
};

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: lan_mouse_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
        ownership: Ownership,
    },
    /// The peer ended its current input ownership without closing the transport.
    Left {
        addr: SocketAddr,
        ownership: Ownership,
    },
    /// connection closed
    Disconnected {
        addr: SocketAddr,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled {
        session_epoch: u64,
    },
    /// emulation was enabled
    EmulationEnabled {
        keyboard_ready: bool,
        pointer_ready: bool,
        session_epoch: u64,
    },
    /// Capture must be fully released before an incoming handoff can continue.
    ReleaseCapture {
        completion: oneshot::Sender<bool>,
    },
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
    },
    ReleaseAcknowledged {
        addr: SocketAddr,
        ownership: Ownership,
        release_epoch: u64,
    },
}

enum EmulationRequest {
    Reenable,
    Release {
        addr: SocketAddr,
        ownership: Ownership,
        release_epoch: u64,
    },
    ChangePort(u16),
    Terminate,
}

impl Emulation {
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        display_selector: Option<String>,
        listener: LanMouseListener,
    ) -> Self {
        let emulation_proxy = EmulationProxy::new(backend, display_selector);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn request_capture_release(
        &self,
        addr: SocketAddr,
        ownership: Ownership,
        release_epoch: u64,
    ) {
        self.request_tx
            .send(EmulationRequest::Release {
                addr,
                ownership,
                release_epoch,
            })
            .expect("channel closed");
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .expect("channel closed")
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .expect("channel closed");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

struct ListenTask {
    listener: LanMouseListener,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
}

#[derive(Default)]
struct PendingReleases {
    epochs: HashMap<SocketAddr, (Ownership, u64)>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct EmulationPeer {
    addr: SocketAddr,
    ownership: Ownership,
}

const ENTER_HANDOFF_TIMEOUT: Duration = Duration::from_secs(2);
const TRANSIENT_EMULATION_RETRY_DELAY: Duration = Duration::from_secs(1);
const REJECTED_CONNECTION_DEBOUNCE: Duration = Duration::from_secs(2);
const MAX_REJECTED_CONNECTIONS: usize = 256;

#[derive(Default)]
struct RejectedConnections {
    entries: HashMap<String, Instant>,
}

impl RejectedConnections {
    fn record(&mut self, fingerprint: &str, now: Instant) -> bool {
        if let Some(seen_at) = self.entries.get_mut(fingerprint) {
            let elapsed = now.saturating_duration_since(*seen_at);
            *seen_at = now;
            return elapsed >= REJECTED_CONNECTION_DEBOUNCE;
        }
        if self.entries.len() >= MAX_REJECTED_CONNECTIONS {
            self.prune_expired(now);
            if self.entries.len() >= MAX_REJECTED_CONNECTIONS {
                return false;
            }
        }
        self.entries.insert(fingerprint.to_owned(), now);
        true
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, seen_at| {
            now.saturating_duration_since(*seen_at) < REJECTED_CONNECTION_DEBOUNCE
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn contains(&self, fingerprint: &str) -> bool {
        self.entries.contains_key(fingerprint)
    }
}

enum PendingEnterStep {
    Releasing(oneshot::Receiver<bool>),
    Centering(oneshot::Receiver<bool>),
    Acknowledging(oneshot::Receiver<bool>),
}

struct PendingEnter {
    addr: SocketAddr,
    ownership: Ownership,
    connection_id: u64,
    pos: Position,
    fingerprint: String,
    step: PendingEnterStep,
    deadline: Pin<Box<Sleep>>,
}

impl PendingEnter {
    fn new(
        addr: SocketAddr,
        ownership: Ownership,
        connection_id: u64,
        pos: Position,
        fingerprint: String,
        release: oneshot::Receiver<bool>,
    ) -> Self {
        Self {
            addr,
            ownership,
            connection_id,
            pos,
            fingerprint,
            step: PendingEnterStep::Releasing(release),
            deadline: Box::pin(tokio::time::sleep(ENTER_HANDOFF_TIMEOUT)),
        }
    }

    fn step_name(&self) -> &'static str {
        match self.step {
            PendingEnterStep::Releasing(_) => "capture_release",
            PendingEnterStep::Centering(_) => "pointer_centering",
            PendingEnterStep::Acknowledging(_) => "enter_ack",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum PendingEnterProgress {
    Released(bool),
    Centered(bool),
    Acknowledged(bool),
    TimedOut,
}

#[derive(Debug, Eq, PartialEq)]
enum EnterDisposition {
    Start,
    WaitForPending,
    Acknowledge,
    RejectBusy,
    RejectStale,
}

fn stale_ownership(previous: Option<&Ownership>, ownership: Ownership) -> bool {
    previous.is_some_and(|previous| {
        previous.source_epoch != ownership.source_epoch
            || (previous.receiver_epoch == ownership.receiver_epoch
                && previous.lease_epoch > ownership.lease_epoch)
    })
}

fn enter_disposition(
    latest: &HashMap<SocketAddr, Ownership>,
    entered: &HashMap<SocketAddr, Ownership>,
    pending: Option<&PendingEnter>,
    addr: SocketAddr,
    ownership: Ownership,
) -> EnterDisposition {
    if stale_ownership(latest.get(&addr), ownership) {
        return EnterDisposition::RejectStale;
    }
    if entered.get(&addr) == Some(&ownership) {
        EnterDisposition::Acknowledge
    } else if pending.is_some_and(|pending| pending.addr == addr && pending.ownership == ownership)
    {
        EnterDisposition::WaitForPending
    } else if latest.get(&addr) == Some(&ownership) {
        // Leave, timeout, or cancellation ended this visit. Retain its tombstone.
        EnterDisposition::RejectStale
    } else if pending.is_some_and(|pending| pending.addr != addr)
        || entered.keys().any(|entered| *entered != addr)
    {
        EnterDisposition::RejectBusy
    } else {
        EnterDisposition::Start
    }
}

async fn wait_for_pending_enter(pending: &mut Option<PendingEnter>) -> PendingEnterProgress {
    let Some(pending) = pending.as_mut() else {
        return future::pending().await;
    };
    let PendingEnter { step, deadline, .. } = pending;
    match step {
        PendingEnterStep::Releasing(completion) => select! {
            result = completion => PendingEnterProgress::Released(result.unwrap_or(false)),
            _ = deadline.as_mut() => PendingEnterProgress::TimedOut,
        },
        PendingEnterStep::Centering(completion) => select! {
            result = completion => PendingEnterProgress::Centered(result.unwrap_or(false)),
            _ = deadline.as_mut() => PendingEnterProgress::TimedOut,
        },
        PendingEnterStep::Acknowledging(completion) => select! {
            result = completion => PendingEnterProgress::Acknowledged(result.unwrap_or(false)),
            _ = deadline.as_mut() => PendingEnterProgress::TimedOut,
        },
    }
}

impl PendingReleases {
    fn request(&mut self, addr: SocketAddr, ownership: Ownership, release_epoch: u64) {
        self.epochs.insert(addr, (ownership, release_epoch));
    }

    fn retry_epoch(&self, addr: SocketAddr) -> Option<(Ownership, u64)> {
        self.epochs.get(&addr).copied()
    }

    fn acknowledge(&mut self, addr: SocketAddr, ownership: Ownership, release_epoch: u64) -> bool {
        if self.epochs.get(&addr) != Some(&(ownership, release_epoch)) {
            return false;
        }
        self.epochs.remove(&addr);
        true
    }

    fn disconnected(&mut self, addr: SocketAddr) {
        self.epochs.remove(&addr);
    }
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut last_response = HashMap::new();
        let mut rejected_connections = RejectedConnections::default();
        let mut pending_releases = PendingReleases::default();
        let mut pending_enter = None;
        let mut entered_connections = HashMap::new();
        let mut latest_ownership = HashMap::new();
        let mut compatible_connections = HashSet::new();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr, connection_id }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        last_response.insert(addr, Instant::now());
                        match event {
                            ProtoEvent::Enter { position: pos, ownership } => {
                                if !compatible_connections.contains(&addr)
                                    || !self.emulation_proxy.control_ready()
                                    || self.emulation_proxy.session_epoch.get() != ownership.receiver_epoch {
                                    continue;
                                }
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    match enter_disposition(
                                        &latest_ownership,
                                        &entered_connections,
                                        pending_enter.as_ref(),
                                        addr,
                                        ownership,
                                    ) {
                                        EnterDisposition::Acknowledge => {
                                            self.listener.reply(addr, ProtoEvent::Ack { ownership });
                                            continue;
                                        }
                                        EnterDisposition::WaitForPending => {
                                            log::debug!("ignoring duplicate enter from {addr} while handoff is pending");
                                            continue;
                                        }
                                        EnterDisposition::RejectBusy => {
                                            log::warn!("not acknowledging enter from {addr}: another handoff is pending");
                                            continue;
                                        }
                                        EnterDisposition::RejectStale => continue,
                                        EnterDisposition::Start => {}
                                    }
                                    self.retire_peer(addr, &mut entered_connections, &mut pending_enter, &mut pending_releases);
                                    latest_ownership.insert(addr, ownership);
                                    self.emulation_proxy.activate(EmulationPeer { addr, ownership });
                                    log::info!("releasing capture: {addr} entered this device");
                                    let (completion_tx, completion_rx) = oneshot::channel();
                                    self.event_tx.send(EmulationEvent::ReleaseCapture {
                                        completion: completion_tx,
                                    }).expect("channel closed");
                                    pending_enter = Some(PendingEnter::new(
                                        addr,
                                        ownership,
                                        connection_id,
                                        pos,
                                        fingerprint,
                                        completion_rx,
                                    ));
                                }
                            }
                            ProtoEvent::Leave { ownership } => {
                                if self.emulation_proxy.session_epoch.get() != ownership.receiver_epoch
                                    || stale_ownership(latest_ownership.get(&addr), ownership) {
                                    continue;
                                }
                                // Leave can overtake Enter. Remember that ended visit
                                // even if no handoff is currently registered for it.
                                // A newer visit from the same source also supersedes
                                // an older visit whose Leave was lost.
                                latest_ownership.insert(addr, ownership);
                                self.retire_peer(addr, &mut entered_connections, &mut pending_enter, &mut pending_releases);
                            }
                            ProtoEvent::Input { event, ownership }
                                if entered_connections.get(&addr) == Some(&ownership) => {
                                self.emulation_proxy.consume(event, EmulationPeer { addr, ownership });
                            }
                            ProtoEvent::Ping => {
                                self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.control_ready()));
                                self.listener.reply(addr, self.emulation_proxy.readiness());
                                if let Some((ownership, release_epoch)) = pending_releases.retry_epoch(addr) {
                                    self.listener.reply(addr, ProtoEvent::ReleaseRequest { ownership, release_epoch });
                                }
                            }
                            // Peer's version handshake. Echo our own
                            // commit back so the peer's connect-side
                            // receive_loop populates its `peer_commit`,
                            // AND publish a PeerHello upward so our
                            // service can populate ours from the listen
                            // side too — the connect side is the primary
                            // path, but if the outbound direction is
                            // broken (one-way setup, NAT, peer's TCP
                            // listener down) the version display would
                            // otherwise silently say "unknown" while
                            // the peer is in fact happily talking to us.
                            ProtoEvent::Hello { commit } => {
                                if commit == local_commit() {
                                    compatible_connections.insert(addr);
                                } else {
                                    compatible_connections.remove(&addr);
                                    self.retire_peer(addr, &mut entered_connections, &mut pending_enter, &mut pending_releases);
                                }
                                self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() });
                                self.listener.reply(addr, self.emulation_proxy.readiness());
                                self.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            ProtoEvent::Readiness {
                                ..
                            } => {}
                            ProtoEvent::ReleaseAck { ownership, release_epoch }
                                if pending_releases.acknowledge(addr, ownership, release_epoch) => {
                                self.event_tx.send(EmulationEvent::ReleaseAcknowledged {
                                    addr,
                                    ownership,
                                    release_epoch,
                                }).expect("channel closed");
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, fingerprint, .. }) => {
                        self.retire_peer(addr, &mut entered_connections, &mut pending_enter, &mut pending_releases);
                        latest_ownership.remove(&addr);
                        compatible_connections.remove(&addr);
                        last_response.remove(&addr);
                        self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).expect("channel closed");
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.record(&fingerprint, Instant::now()) {
                            self.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }).expect("channel closed");
                        }
                    }
                    Some(ListenEvent::Disconnected { addr, .. }) => {
                        last_response.remove(&addr);
                        latest_ownership.remove(&addr);
                        compatible_connections.remove(&addr);
                        self.retire_peer(addr, &mut entered_connections, &mut pending_enter, &mut pending_releases);
                        self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                    }
                    None => break
                }}
                progress = wait_for_pending_enter(&mut pending_enter) => {
                    match progress {
                        PendingEnterProgress::Released(true) => {
                            let pending = pending_enter.as_mut().expect("pending enter");
                            pending.step = PendingEnterStep::Centering(
                                self.emulation_proxy.request_center_pointer(EmulationPeer { addr: pending.addr, ownership: pending.ownership }),
                            );
                        }
                        PendingEnterProgress::Centered(true) => {
                            let pending = pending_enter.as_mut().expect("pending enter");
                            let peer = EmulationPeer { addr: pending.addr, ownership: pending.ownership };
                            if !self.listener.is_current(pending.addr, pending.connection_id)
                                || !self.emulation_proxy.accepts(peer) {
                                let _ = pending_enter.take();
                                self.emulation_proxy.remove(peer);
                                continue;
                            }
                            let ack = self.listener.reply_with_ack(
                                pending.addr,
                                pending.connection_id,
                                ProtoEvent::Ack { ownership: pending.ownership },
                            );
                            pending.step = PendingEnterStep::Acknowledging(ack);
                        }
                        PendingEnterProgress::Acknowledged(true) => {
                            let completed = pending_enter.take().expect("pending enter");
                            let peer = EmulationPeer { addr: completed.addr, ownership: completed.ownership };
                            if self.listener.is_current(completed.addr, completed.connection_id)
                                && self.emulation_proxy.accepts(peer) {
                                entered_connections.insert(completed.addr, completed.ownership);
                                self.event_tx.send(EmulationEvent::Entered {
                                    addr: completed.addr,
                                    pos: to_ipc_pos(completed.pos),
                                    fingerprint: completed.fingerprint,
                                    ownership: completed.ownership,
                                }).expect("channel closed");
                            } else {
                                self.emulation_proxy.remove(peer);
                                self.listener.disconnect(completed.addr, completed.connection_id);
                            }
                        }
                        PendingEnterProgress::Released(false)
                        | PendingEnterProgress::Centered(false)
                        | PendingEnterProgress::Acknowledged(false) => {
                            let failed = pending_enter.take().expect("pending enter");
                            log::warn!(
                                "not acknowledging enter from {}: {} failed",
                                failed.addr,
                                failed.step_name(),
                            );
                            self.emulation_proxy.remove(EmulationPeer { addr: failed.addr, ownership: failed.ownership });
                            self.listener.disconnect(failed.addr, failed.connection_id);
                        }
                        PendingEnterProgress::TimedOut => {
                            let failed = pending_enter.take().expect("pending enter");
                            log::warn!(
                                "not acknowledging enter from {}: {} timed out",
                                failed.addr,
                                failed.step_name(),
                            );
                            self.emulation_proxy.remove(EmulationPeer { addr: failed.addr, ownership: failed.ownership });
                            self.listener.disconnect(failed.addr, failed.connection_id);
                        }
                    }
                }
                event = self.emulation_proxy.event() => {
                    if matches!(&event, EmulationEvent::EmulationEnabled { .. } | EmulationEvent::EmulationDisabled { .. }) {
                        let mut addresses = entered_connections.keys().copied().collect::<Vec<_>>();
                        if let Some(pending) = pending_enter.as_ref() {
                            addresses.push(pending.addr);
                        }
                        for addr in addresses {
                            self.retire_peer(addr, &mut entered_connections, &mut pending_enter, &mut pending_releases);
                        }
                        self.listener.broadcast(self.emulation_proxy.readiness());
                    }
                    self.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release { addr, ownership, release_epoch } => {
                        if entered_connections.get(&addr) == Some(&ownership) {
                            pending_releases.request(addr, ownership, release_epoch);
                            self.listener.reply(addr, ProtoEvent::ReleaseRequest { ownership, release_epoch });
                        }
                    }
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    rejected_connections.prune_expired(Instant::now());
                    last_response.retain(|&addr,instant| {
                        if instant.elapsed() > Duration::from_secs(1) {
                            log::warn!("releasing keys: {addr} not responding!");
                            if let Some(&ownership) = entered_connections.get(&addr) {
                                self.emulation_proxy.release_inputs(EmulationPeer { addr, ownership });
                            }
                            // Silence releases pressed keys, but does not close the transport.
                            // Keep the return barrier and any release retry until an actual
                            // disconnect; input can resume on this same connection without Enter.
                            false
                        } else {
                            true
                        }
                    });
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }

    fn retire_peer(
        &self,
        addr: SocketAddr,
        entered: &mut HashMap<SocketAddr, Ownership>,
        pending: &mut Option<PendingEnter>,
        releases: &mut PendingReleases,
    ) {
        releases.disconnected(addr);
        if pending.as_ref().is_some_and(|pending| pending.addr == addr) {
            let pending = pending.take().expect("matching pending enter");
            self.emulation_proxy.remove(EmulationPeer {
                addr,
                ownership: pending.ownership,
            });
        }
        if let Some(ownership) = entered.remove(&addr) {
            self.emulation_proxy
                .remove(EmulationPeer { addr, ownership });
            self.event_tx
                .send(EmulationEvent::Left { addr, ownership })
                .expect("channel closed");
        }
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    owner: Rc<Cell<Option<EmulationPeer>>>,
    keyboard_ready: Rc<Cell<bool>>,
    pointer_ready: Rc<Cell<bool>>,
    session_epoch: Rc<Cell<u64>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Input(Event, EmulationPeer),
    CenterPointer(EmulationPeer, oneshot::Sender<bool>),
    ReleaseInputs(EmulationPeer),
    Remove(EmulationPeer),
    Terminate,
    Reenable,
}

impl EmulationProxy {
    fn new(backend: Option<input_emulation::Backend>, display_selector: Option<String>) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let keyboard_ready = Rc::new(Cell::new(false));
        let pointer_ready = Rc::new(Cell::new(false));
        let session_epoch = Rc::new(Cell::new(0));
        let exit_requested = Rc::new(Cell::new(false));
        let owner = Rc::new(Cell::new(None));
        let emulation_task = EmulationTask {
            owner: owner.clone(),
            backend,
            display_selector,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            next_id: 0,
            next_session_epoch: (rand::random::<u64>() >> 1).max(1),
            pending_input_releases: Vec::new(),
        };
        let task = spawn_local(emulation_task.run());
        Self {
            owner,
            keyboard_ready,
            pointer_ready,
            session_epoch,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    async fn event(&mut self) -> EmulationEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        match &event {
            EmulationEvent::EmulationEnabled {
                keyboard_ready,
                pointer_ready,
                session_epoch,
            } => {
                self.session_epoch.set(*session_epoch);
                self.keyboard_ready.set(*keyboard_ready);
                self.pointer_ready.set(*pointer_ready);
            }
            EmulationEvent::EmulationDisabled { session_epoch } => {
                self.session_epoch.set(*session_epoch);
                self.keyboard_ready.set(false);
                self.pointer_ready.set(false);
            }
            _ => {}
        }
        event
    }

    fn readiness(&self) -> ProtoEvent {
        ProtoEvent::Readiness {
            keyboard_ready: self.keyboard_ready.get(),
            pointer_ready: self.pointer_ready.get(),
            session_epoch: self.session_epoch.get(),
        }
    }

    fn control_ready(&self) -> bool {
        self.keyboard_ready.get() && self.pointer_ready.get()
    }

    fn activate(&self, peer: EmulationPeer) {
        self.owner.set(Some(peer));
    }

    fn accepts(&self, peer: EmulationPeer) -> bool {
        self.control_ready()
            && self.session_epoch.get() == peer.ownership.receiver_epoch
            && self.owner.get() == Some(peer)
    }

    fn consume(&self, event: Event, peer: EmulationPeer) {
        // ignore events if emulation is currently disabled
        if self.accepts(peer) {
            self.request_tx
                .send(ProxyRequest::Input(event, peer))
                .expect("channel closed");
        }
    }

    fn request_center_pointer(&self, peer: EmulationPeer) -> oneshot::Receiver<bool> {
        let (result_tx, result_rx) = oneshot::channel();
        if !self.accepts(peer) {
            let _ = result_tx.send(false);
            return result_rx;
        }
        self.request_tx
            .send(ProxyRequest::CenterPointer(peer, result_tx))
            .expect("channel closed");
        result_rx
    }

    fn release_inputs(&self, peer: EmulationPeer) {
        self.request_tx
            .send(ProxyRequest::ReleaseInputs(peer))
            .expect("channel closed");
    }

    fn remove(&self, peer: EmulationPeer) {
        if self.owner.get() == Some(peer) {
            self.owner.set(None);
        }
        self.request_tx
            .send(ProxyRequest::Remove(peer))
            .expect("channel closed");
    }

    fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .expect("channel closed");
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .expect("channel closed");
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    owner: Rc<Cell<Option<EmulationPeer>>>,
    backend: Option<input_emulation::Backend>,
    display_selector: Option<String>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashMap<EmulationPeer, EmulationHandle>,
    next_id: EmulationHandle,
    next_session_epoch: u64,
    pending_input_releases: Vec<input_emulation::PendingInputRelease>,
}

impl EmulationTask {
    async fn run(mut self) {
        loop {
            let retry_automatically = match self.do_emulation().await {
                Ok(()) => false,
                Err(error) => {
                    let retry_automatically = error.is_transient_input_unavailable();
                    tracing::warn!(%error, retry_automatically, "input emulation exited");
                    retry_automatically
                }
            };
            if self.exit_requested.get() {
                break;
            }

            // Windows secure desktops temporarily reject SendInput. A fixed deadline avoids
            // a hot loop while restoring readiness promptly after the desktop becomes usable.
            let mut retry_deadline = retry_automatically
                .then(|| Box::pin(tokio::time::sleep(TRANSIENT_EMULATION_RETRY_DELAY)));
            loop {
                select! {
                    _ = wait_for_retry(&mut retry_deadline) => break,
                    request = self.request_rx.recv() => {
                        match request.expect("channel closed") {
                            ProxyRequest::Reenable => break,
                            ProxyRequest::Terminate => return,
                            ProxyRequest::Input(..) => { /* emulation inactive => ignore */ }
                            ProxyRequest::CenterPointer(_, result_tx) => {
                                let _ = result_tx.send(false);
                            }
                            ProxyRequest::Remove(..) | ProxyRequest::ReleaseInputs(..) => { /* emulation inactive => ignore */ }
                        }
                    }
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend, self.display_selector.clone()) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };
        let (keyboard_ready, pointer_ready) = backend_readiness(emulation.backend());
        if let Err(error) = emulation
            .recover_releases(&self.pending_input_releases)
            .await
        {
            let _ = emulation.terminate().await;
            self.pending_input_releases = emulation.pending_releases();
            return Err(error.into());
        }
        self.pending_input_releases.clear();

        let enabled_epoch = self.next_session_epoch;
        let disabled_epoch = enabled_epoch
            .checked_add(1)
            .expect("emulation session epoch exhausted");
        self.next_session_epoch = disabled_epoch
            .checked_add(1)
            .expect("emulation session epoch exhausted");

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled {
                keyboard_ready,
                pointer_ready,
                session_epoch: enabled_epoch,
            },
            EmulationEvent::EmulationDisabled {
                session_epoch: disabled_epoch,
            },
        );

        let res = self
            .do_emulation_session(&mut emulation, enabled_epoch)
            .await;
        // FIXME replace with async drop when stabilized
        let cleanup = emulation.terminate().await;
        self.pending_input_releases = emulation.pending_releases();
        self.owner.set(None);
        self.handles.clear();
        if let Err(error) = cleanup {
            tracing::error!(%error, pending_handles = self.pending_input_releases.len(), "Input release remains unresolved; re-entry stays disabled");
            return Err(error.into());
        }
        res
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
        enabled_epoch: u64,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                error = std::future::poll_fn(|cx| emulation.poll_error(cx)) => {
                    return Err(error.into());
                }
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    ProxyRequest::Input(event, peer) => {
                        if self.owner.get() != Some(peer) || peer.ownership.receiver_epoch != enabled_epoch {
                            continue;
                        }
                        let handle = self.handle_for_peer(emulation, peer).await;
                        emulation.consume(event, handle).await?;
                    },
                    ProxyRequest::CenterPointer(peer, result_tx) => {
                        if result_tx.is_closed() || self.owner.get() != Some(peer)
                            || peer.ownership.receiver_epoch != enabled_epoch {
                            let _ = result_tx.send(false);
                            continue;
                        }
                        let handle = self.handle_for_peer(emulation, peer).await;
                        if result_tx.is_closed() || self.owner.get() != Some(peer) {
                            let _ = result_tx.send(false);
                            continue;
                        }
                        match emulation.center_pointer(handle) {
                            Ok(()) => {
                                let _ = result_tx.send(true);
                            }
                            Err(error) => {
                                let _ = result_tx.send(false);
                                return Err(error.into());
                            }
                        }
                    }
                    ProxyRequest::ReleaseInputs(peer) => {
                        if self.owner.get() == Some(peer) {
                            if let Some(&handle) = self.handles.get(&peer) {
                                emulation.release_inputs(handle).await?;
                            }
                        }
                    }
                    ProxyRequest::Remove(peer) => {
                        if let Some(&handle) = self.handles.get(&peer) {
                            emulation.destroy(handle).await?;
                            self.handles.remove(&peer);
                        }
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable => continue,
                },
            }
        }
    }

    async fn handle_for_peer(
        &mut self,
        emulation: &mut InputEmulation,
        peer: EmulationPeer,
    ) -> EmulationHandle {
        match self.handles.get(&peer) {
            Some(&handle) => handle,
            None => {
                let handle = self.next_id;
                self.next_id += 1;
                emulation.create(handle).await;
                self.handles.insert(peer, handle);
                handle
            }
        }
    }
}

async fn wait_for_retry(deadline: &mut Option<Pin<Box<Sleep>>>) {
    match deadline {
        Some(deadline) => deadline.as_mut().await,
        None => future::pending().await,
    }
}

fn backend_readiness(backend: input_emulation::Backend) -> (bool, bool) {
    let ready = backend != input_emulation::Backend::Dummy;
    (ready, ready)
}

fn to_ipc_pos(pos: Position) -> lan_mouse_ipc::Position {
    match pos {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await.expect("channel closed") {
            ProxyRequest::Terminate => return,
            ProxyRequest::Input(_, _) => continue,
            ProxyRequest::CenterPointer(_, result_tx) => {
                let _ = result_tx.send(false);
            }
            ProxyRequest::Remove(_) | ProxyRequest::ReleaseInputs(_) => continue,
            ProxyRequest::Reenable => continue,
        }
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        if let Some(item) = self.on_drop.take() {
            let _ = self.tx.send(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> SocketAddr {
        "127.0.0.1:4242".parse().unwrap()
    }

    fn ownership() -> Ownership {
        Ownership {
            source_epoch: 11,
            receiver_epoch: 22,
            lease_epoch: 1,
        }
    }

    async fn receive_event(conn: &webrtc_dtls::conn::DTLSConn) -> ProtoEvent {
        use webrtc_util::Conn;
        let mut bytes = [0; lan_mouse_proto::MAX_EVENT_SIZE];
        let length = conn.recv(&mut bytes).await.unwrap();
        ProtoEvent::try_from(&bytes[..length]).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn return_authority_survives_idle_but_ends_on_leave_and_restarts_on_enter() {
        use std::sync::{Arc, RwLock};
        use tokio::{net::UdpSocket, task::LocalSet, time::timeout};
        use webrtc_dtls::{config::Config, conn::DTLSConn, crypto::Certificate};
        use webrtc_util::Conn;

        let _ = env_logger::builder().is_test(true).try_init();
        LocalSet::new().run_until(async {
            timeout(Duration::from_secs(15), async {
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
                let reserved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let listen_addr = reserved.local_addr().unwrap();
                drop(reserved);
                let authorized = Arc::new(RwLock::new(HashMap::from([
                    (crate::crypto::certificate_fingerprint(&cert), "test peer".to_owned()),
                ])));
                let listener = LanMouseListener::new(listen_addr.port(), cert.clone(), authorized)
                    .await.unwrap();
                let proxy = EmulationProxy::new(Some(input_emulation::Backend::Dummy), None);
                let keyboard_ready = proxy.keyboard_ready.clone();
                let pointer_ready = proxy.pointer_ready.clone();
                let (request_tx, request_rx) = channel();
                let (event_tx, event_rx) = channel();
                let task = spawn_local(ListenTask { listener, emulation_proxy: proxy, request_rx, event_tx }.run());
                let mut emulation = Emulation { task, request_tx, event_rx };
                let EmulationEvent::EmulationEnabled { session_epoch, .. } = emulation.event().await else {
                    panic!("emulation did not initialize");
                };
                let ownership = Ownership { receiver_epoch: session_epoch, ..ownership() };
                // Supply ready capabilities for the protocol test without injecting OS input.
                keyboard_ready.set(true);
                pointer_ready.set(true);
                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let peer_addr = socket.local_addr().unwrap();
                socket.connect(listen_addr).await.unwrap();
                let conn = DTLSConn::new(Arc::new(socket), Config {
                    certificates: vec![cert],
                    insecure_skip_verify: true,
                    ..Default::default()
                }, true, None).await.unwrap();
                let (hello, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
                    ProtoEvent::Hello { commit: local_commit() }.into();
                conn.send(&hello[..len]).await.unwrap();
                assert!(matches!(receive_event(&conn).await, ProtoEvent::Hello { .. }));
                assert!(matches!(receive_event(&conn).await, ProtoEvent::Readiness { .. }));
                let (bytes, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
                    ProtoEvent::Enter { position: Position::Left, ownership }.into();
                conn.send(&bytes[..len]).await.unwrap();
                loop {
                    match emulation.event().await {
                        EmulationEvent::ReleaseCapture { completion } => { completion.send(true).unwrap(); }
                        EmulationEvent::Entered { addr, .. } => { assert_eq!(addr, peer_addr); break; }
                        EmulationEvent::Disconnected { .. } => panic!("peer disconnected during enter"),
                        _ => {}
                    }
                }
                assert_eq!(receive_event(&conn).await, ProtoEvent::Ack { ownership });

                emulation.request_capture_release(peer_addr, ownership, 7);
                assert_eq!(receive_event(&conn).await, ProtoEvent::ReleaseRequest { ownership, release_epoch: 7 });

                // No traffic across the production five-second maintenance tick.
                // The service must retain its incoming return barrier throughout.
                let deadline = tokio::time::sleep(Duration::from_secs(6));
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        _ = &mut deadline => break,
                        event = emulation.event() => assert!(!matches!(event, EmulationEvent::Disconnected { .. }), "idle timeout removed the return barrier"),
                    }
                }
                let (ping, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
                conn.send(&ping[..len]).await.unwrap();
                loop {
                    if receive_event(&conn).await == (ProtoEvent::ReleaseRequest { ownership, release_epoch: 7 }) {
                        break;
                    }
                }
                let (ack, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
                    ProtoEvent::ReleaseAck { ownership, release_epoch: 7 }.into();
                conn.send(&ack[..len]).await.unwrap();
                assert!(matches!(emulation.event().await, EmulationEvent::ReleaseAcknowledged { release_epoch: 7, .. }));

                emulation.request_capture_release(peer_addr, ownership, 8);
                assert_eq!(receive_event(&conn).await, ProtoEvent::ReleaseRequest { ownership, release_epoch: 8 });
                let (leave, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
                    ProtoEvent::Leave { ownership }.into();
                conn.send(&leave[..len]).await.unwrap();
                assert!(matches!(emulation.event().await, EmulationEvent::Left { addr, ownership: ended } if addr == peer_addr && ended == ownership));

                // A queued edge after Leave must not restore return authority.
                emulation.request_capture_release(peer_addr, ownership, 9);
                let (old_enter, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
                    ProtoEvent::Enter { position: Position::Left, ownership }.into();
                conn.send(&old_enter[..len]).await.unwrap();
                let (ping, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
                conn.send(&ping[..len]).await.unwrap();
                for _ in 0..2 {
                    assert!(matches!(receive_event(&conn).await, ProtoEvent::Pong(_) | ProtoEvent::Readiness { .. }));
                }

                // Reordered Leave before Enter must also leave a tombstone.
                let cancelled_ownership = Ownership { lease_epoch: ownership.lease_epoch + 1, ..ownership };
                for event in [
                    ProtoEvent::Leave { ownership: cancelled_ownership },
                    ProtoEvent::Enter { position: Position::Left, ownership: cancelled_ownership },
                    ProtoEvent::Ping,
                ] {
                    let (bytes, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = event.into();
                    conn.send(&bytes[..len]).await.unwrap();
                }
                for _ in 0..2 {
                    assert!(matches!(receive_event(&conn).await, ProtoEvent::Pong(_) | ProtoEvent::Readiness { .. }));
                }
                assert!(futures::FutureExt::now_or_never(emulation.event()).is_none(), "ended visit requested a native handoff");

                let next_ownership = Ownership { lease_epoch: ownership.lease_epoch + 2, ..ownership };
                let (enter, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
                    ProtoEvent::Enter { position: Position::Left, ownership: next_ownership }.into();
                conn.send(&enter[..len]).await.unwrap();
                loop {
                    match emulation.event().await {
                        EmulationEvent::ReleaseCapture { completion } => { completion.send(true).unwrap(); }
                        EmulationEvent::Entered { addr, .. } => { assert_eq!(addr, peer_addr); break; }
                        EmulationEvent::Disconnected { .. } | EmulationEvent::Left { .. } => panic!("new ownership episode ended during enter"),
                        _ => {}
                    }
                }
                assert_eq!(receive_event(&conn).await, ProtoEvent::Ack { ownership: next_ownership });
                // Old native/service return work and old wire traffic cannot end the new visit.
                emulation.request_capture_release(peer_addr, ownership, 99);
                for event in [
                    ProtoEvent::Leave { ownership },
                    ProtoEvent::Enter { position: Position::Left, ownership },
                    ProtoEvent::ReleaseAck { ownership, release_epoch: 10 },
                ] {
                    let (bytes, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = event.into();
                    conn.send(&bytes[..len]).await.unwrap();
                }
                emulation.request_capture_release(peer_addr, next_ownership, 10);
                assert_eq!(receive_event(&conn).await, ProtoEvent::ReleaseRequest { ownership: next_ownership, release_epoch: 10 });
                conn.close().await.unwrap();
                assert!(matches!(emulation.event().await, EmulationEvent::Left { addr, ownership } if addr == peer_addr && ownership == next_ownership));
                assert!(matches!(emulation.event().await, EmulationEvent::Disconnected { addr } if addr == peer_addr));
                emulation.terminate().await;
            }).await.expect("return handshake did not finish");
        }).await;
    }

    #[test]
    fn pending_release_retries_current_epoch_until_acknowledged() {
        let mut pending = PendingReleases::default();
        pending.request(peer(), ownership(), 7);

        assert_eq!(pending.retry_epoch(peer()), Some((ownership(), 7)));
        assert!(pending.acknowledge(peer(), ownership(), 7));
        assert_eq!(pending.retry_epoch(peer()), None);
    }

    #[test]
    fn stale_ack_cannot_clear_newer_release_request() {
        let mut pending = PendingReleases::default();
        pending.request(peer(), ownership(), 7);
        pending.request(peer(), ownership(), 8);

        assert!(!pending.acknowledge(peer(), ownership(), 7));
        assert!(!pending.acknowledge(
            peer(),
            Ownership {
                lease_epoch: 2,
                ..ownership()
            },
            8
        ));
        assert_eq!(pending.retry_epoch(peer()), Some((ownership(), 8)));
    }

    #[test]
    fn disconnect_removes_pending_release() {
        let mut pending = PendingReleases::default();
        pending.request(peer(), ownership(), 7);

        pending.disconnected(peer());

        assert_eq!(pending.retry_epoch(peer()), None);
    }

    #[test]
    fn dummy_backend_never_reports_control_readiness() {
        assert_eq!(
            backend_readiness(input_emulation::Backend::Dummy),
            (false, false)
        );
    }

    #[tokio::test]
    async fn repeated_enter_waits_during_handoff_and_acknowledges_after_completion() {
        let addr = peer();
        let mut entered = HashMap::new();
        let latest = HashMap::from([(addr, ownership())]);
        let (_release_tx, release_rx) = oneshot::channel();
        let pending = PendingEnter::new(
            addr,
            ownership(),
            1,
            Position::Left,
            "fingerprint".to_string(),
            release_rx,
        );

        assert_eq!(
            enter_disposition(&latest, &entered, Some(&pending), addr, ownership()),
            EnterDisposition::WaitForPending
        );
        entered.insert(addr, ownership());
        assert_eq!(
            enter_disposition(&latest, &entered, None, addr, ownership()),
            EnterDisposition::Acknowledge
        );
    }

    #[tokio::test]
    async fn pending_enter_advances_release_and_centering_independently() {
        let (release_tx, release_rx) = oneshot::channel();
        let mut pending = Some(PendingEnter::new(
            peer(),
            ownership(),
            1,
            Position::Left,
            "fingerprint".to_string(),
            release_rx,
        ));
        release_tx.send(true).unwrap();
        assert_eq!(
            wait_for_pending_enter(&mut pending).await,
            PendingEnterProgress::Released(true)
        );

        let (center_tx, center_rx) = oneshot::channel();
        pending.as_mut().unwrap().step = PendingEnterStep::Centering(center_rx);
        center_tx.send(true).unwrap();
        assert_eq!(
            wait_for_pending_enter(&mut pending).await,
            PendingEnterProgress::Centered(true)
        );

        let (ack_tx, ack_rx) = oneshot::channel();
        pending.as_mut().unwrap().step = PendingEnterStep::Acknowledging(ack_rx);
        ack_tx.send(true).unwrap();
        assert_eq!(
            wait_for_pending_enter(&mut pending).await,
            PendingEnterProgress::Acknowledged(true)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_enter_in_flight_ack_does_not_stall_healthy_peer_and_failed_ack_disconnects() {
        use crate::listen::test_support::{CloseBehavior, MockConn, SendBehavior};
        use std::sync::Arc;
        use tokio::{
            sync::{Mutex as AsyncMutex, Notify},
            task::LocalSet,
            time::timeout,
        };

        LocalSet::new()
            .run_until(async {
                let listener = LanMouseListener::new_for_test();
                let peer_a: SocketAddr = "127.0.0.1:6001".parse().unwrap();
                let peer_b: SocketAddr = "127.0.0.1:6002".parse().unwrap();
                let peer_c: SocketAddr = "127.0.0.1:6003".parse().unwrap();

                // Peer A: pauses on Ack gate until released.
                let ack_entered = Arc::new(Notify::new());
                let (ack_release_tx, ack_release_rx) = oneshot::channel();
                let (conn_a, mut handle_a) = MockConn::pair(
                    peer_a,
                    SendBehavior::GateOnAck {
                        entered: ack_entered.clone(),
                        release: Arc::new(AsyncMutex::new(Some(ack_release_rx))),
                    },
                    CloseBehavior::Immediate,
                );
                let (conn_b, mut handle_b) =
                    MockConn::pair(peer_b, SendBehavior::Immediate, CloseBehavior::Immediate);
                // Peer C: fails when transmitting Ack.
                let (conn_c, mut handle_c) =
                    MockConn::pair(peer_c, SendBehavior::FailOnAck, CloseBehavior::Immediate);

                listener.insert_test_connection(peer_a, conn_a, "fp-a".into());
                listener.insert_test_connection(peer_b, conn_b, "fp-b".into());
                listener.insert_test_connection(peer_c, conn_c, "fp-c".into());

                let proxy = EmulationProxy::new(Some(input_emulation::Backend::Dummy), None);
                let keyboard_ready = proxy.keyboard_ready.clone();
                let pointer_ready = proxy.pointer_ready.clone();
                let (request_tx, request_rx) = channel();
                let (event_tx, event_rx) = channel();
                let task = spawn_local(
                    ListenTask {
                        listener,
                        emulation_proxy: proxy,
                        request_rx,
                        event_tx,
                    }
                    .run(),
                );
                let mut emulation = Emulation {
                    task,
                    request_tx,
                    event_rx,
                };

                let session_epoch = loop {
                    if let EmulationEvent::EmulationEnabled { session_epoch, .. } =
                        emulation.event().await
                    {
                        break session_epoch;
                    }
                };
                keyboard_ready.set(true);
                pointer_ready.set(true);

                // Drain the initial Readiness broadcast triggered by EmulationEnabled.
                for handle in [&mut handle_a, &mut handle_b, &mut handle_c] {
                    assert!(matches!(
                        timeout(Duration::from_millis(200), handle.recv_from_listener())
                            .await
                            .expect("missing initial Readiness broadcast"),
                        ProtoEvent::Readiness { .. }
                    ));
                }

                // Complete Hello handshake for all three peers.
                let hello = ProtoEvent::Hello {
                    commit: local_commit(),
                };
                handle_a.send_to_listener(hello);
                handle_b.send_to_listener(hello);
                handle_c.send_to_listener(hello);
                for handle in [&mut handle_a, &mut handle_b, &mut handle_c] {
                    assert!(matches!(
                        timeout(Duration::from_millis(200), handle.recv_from_listener())
                            .await
                            .expect("missing Hello reply"),
                        ProtoEvent::Hello { .. }
                    ));
                    assert!(matches!(
                        timeout(Duration::from_millis(200), handle.recv_from_listener())
                            .await
                            .expect("missing Readiness reply"),
                        ProtoEvent::Readiness { .. }
                    ));
                }

                // Peer A starts Enter; its Ack send will pause in-flight on ack_entered.
                let ownership_a = Ownership {
                    receiver_epoch: session_epoch,
                    ..ownership()
                };
                handle_a.send_to_listener(ProtoEvent::Enter {
                    position: Position::Left,
                    ownership: ownership_a,
                });
                loop {
                    if let EmulationEvent::ReleaseCapture { completion } = emulation.event().await {
                        completion.send(true).unwrap();
                        break;
                    }
                }
                timeout(Duration::from_millis(200), ack_entered.notified())
                    .await
                    .expect("Peer A did not reach in-flight Ack");

                // While Peer A's Ack is stalled in-flight, Peer B's Ping is handled immediately.
                let start = Instant::now();
                handle_b.send_to_listener(ProtoEvent::Ping);
                assert_eq!(
                    timeout(Duration::from_millis(50), handle_b.recv_from_listener())
                        .await
                        .expect("Peer B Pong stalled behind Peer A Ack"),
                    ProtoEvent::Pong(true)
                );
                assert!(
                    start.elapsed() < Duration::from_millis(50),
                    "Peer B stalled for {:?}",
                    start.elapsed()
                );
                assert!(matches!(
                    timeout(Duration::from_millis(50), handle_b.recv_from_listener())
                        .await
                        .expect("Peer B Readiness stalled"),
                    ProtoEvent::Readiness { .. }
                ));

                // Release Peer A's Ack -> Peer A enters cleanly.
                ack_release_tx.send(true).unwrap();
                assert_eq!(
                    timeout(Duration::from_millis(200), handle_a.recv_from_listener())
                        .await
                        .expect("Peer A did not receive Ack"),
                    ProtoEvent::Ack {
                        ownership: ownership_a
                    }
                );
                loop {
                    match timeout(Duration::from_millis(200), emulation.event())
                        .await
                        .expect("Peer A did not emit Entered")
                    {
                        EmulationEvent::Entered {
                            addr, ownership, ..
                        } => {
                            assert_eq!(addr, peer_a);
                            assert_eq!(ownership, ownership_a);
                            break;
                        }
                        EmulationEvent::Disconnected { addr } if addr == peer_a => {
                            panic!("Peer A disconnected unexpectedly")
                        }
                        _ => {}
                    }
                }

                // Peer A leaves so Peer C can attempt Enter.
                handle_a.send_to_listener(ProtoEvent::Leave {
                    ownership: ownership_a,
                });
                loop {
                    if let EmulationEvent::Left { addr, .. } = emulation.event().await {
                        assert_eq!(addr, peer_a);
                        break;
                    }
                }

                // Peer C's Ack fails -> Peer C is disconnected without emitting Entered.
                let ownership_c = Ownership {
                    source_epoch: 99,
                    receiver_epoch: session_epoch,
                    lease_epoch: 1,
                };
                handle_c.send_to_listener(ProtoEvent::Enter {
                    position: Position::Right,
                    ownership: ownership_c,
                });
                loop {
                    match timeout(Duration::from_millis(500), emulation.event())
                        .await
                        .expect("Peer C failed Ack did not disconnect")
                    {
                        EmulationEvent::ReleaseCapture { completion } => {
                            completion.send(true).unwrap();
                        }
                        EmulationEvent::Entered { addr, .. } if addr == peer_c => {
                            panic!("Peer C emitted Entered despite failed Ack");
                        }
                        EmulationEvent::Disconnected { addr } if addr == peer_c => {
                            break;
                        }
                        _ => {}
                    }
                }

                emulation.terminate().await;
            })
            .await;
    }

    #[test]
    fn ended_and_superseded_visits_cannot_reenter_on_the_same_transport() {
        let old = ownership();
        let current = Ownership {
            lease_epoch: old.lease_epoch + 1,
            ..old
        };
        let latest = HashMap::from([(peer(), current)]);
        let entered = HashMap::new();
        assert_eq!(
            enter_disposition(&latest, &entered, None, peer(), old),
            EnterDisposition::RejectStale
        );
        assert_eq!(
            enter_disposition(&latest, &entered, None, peer(), current),
            EnterDisposition::RejectStale
        );
        let next = Ownership {
            lease_epoch: current.lease_epoch + 1,
            ..current
        };
        assert_eq!(
            enter_disposition(&latest, &entered, None, peer(), next),
            EnterDisposition::Start
        );
        let restarted = Ownership {
            source_epoch: current.source_epoch + 1,
            ..next
        };
        assert_eq!(
            enter_disposition(&latest, &entered, None, peer(), restarted),
            EnterDisposition::RejectStale
        );
        assert_eq!(
            enter_disposition(&HashMap::new(), &entered, None, peer(), restarted),
            EnterDisposition::Start
        );
    }

    #[test]
    fn another_incoming_owner_cannot_share_the_native_input_bundle() {
        let current = ownership();
        let entered = HashMap::from([(peer(), current)]);
        let other = "127.0.0.1:4243".parse().unwrap();
        assert_eq!(
            enter_disposition(&HashMap::new(), &entered, None, other, current),
            EnterDisposition::RejectBusy
        );
    }

    #[tokio::test]
    async fn drop_guard_does_not_panic_when_receiver_is_closed() {
        let (tx, mut rx) = channel();
        let guard = DropGuard::new(tx, "started", "stopped");
        assert_eq!(rx.recv().await, Some("started"));
        drop(rx);
        drop(guard);
    }

    #[test]
    fn rejected_connections_debounces_and_prunes_expired_entries() {
        let mut rejected = RejectedConnections::default();
        let t0 = Instant::now();

        assert!(rejected.record("fp-a", t0));
        assert!(!rejected.record("fp-a", t0 + Duration::from_secs(1)));
        assert!(rejected.contains("fp-a"));

        // After the debounce window expires from the latest attempt, notifications resume
        // and periodic pruning evicts expired entries.
        let t_after_debounce = t0 + Duration::from_secs(1) + REJECTED_CONNECTION_DEBOUNCE;
        assert!(rejected.record("fp-a", t_after_debounce));

        rejected.prune_expired(t_after_debounce + Duration::from_secs(1));
        assert_eq!(rejected.len(), 1);

        rejected.prune_expired(t_after_debounce + REJECTED_CONNECTION_DEBOUNCE);
        assert_eq!(rejected.len(), 0);
        assert!(!rejected.contains("fp-a"));
    }

    #[test]
    fn rejected_connections_enforces_cap_and_recovers_after_expiry() {
        let mut rejected = RejectedConnections::default();
        let t0 = Instant::now();

        for i in 0..MAX_REJECTED_CONNECTIONS {
            assert!(rejected.record(&format!("fp-{i:04}"), t0));
        }
        assert_eq!(rejected.len(), MAX_REJECTED_CONNECTIONS);

        // Additional unique fingerprints during the active debounce window are dropped
        // without exceeding the cap.
        let t1 = t0 + Duration::from_secs(1);
        for i in 0..32 {
            assert!(!rejected.record(&format!("overflow-{i:04}"), t1));
            assert_eq!(rejected.len(), MAX_REJECTED_CONNECTIONS);
        }

        // Once the initial entries expire, inserting a new fingerprint prunes them and succeeds.
        let t2 = t0 + REJECTED_CONNECTION_DEBOUNCE;
        assert!(rejected.record("legitimate-peer", t2));
        assert_eq!(rejected.len(), 1);
        assert!(rejected.contains("legitimate-peer"));
    }
}
