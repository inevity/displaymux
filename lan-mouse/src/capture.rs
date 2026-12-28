use std::{
    cell::{Cell, RefCell},
    future::Future,
    rc::Rc,
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureContext, CaptureError, CaptureEvent, CaptureHandle, CaptureObservation, InputCapture,
    InputCaptureError, Position,
};
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_proto::{Ownership, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::{
    connect::LanMouseConnectionSender, notification::SwitchFailureReason, switch::CaptureReleaser,
};

pub(crate) struct Capture {
    context: CaptureContext,
    cancellation_token: CancellationToken,
    gate: Rc<RefCell<CaptureGate>>,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
    native_released: Rc<Cell<bool>>,
}

#[derive(Clone)]
pub(crate) struct CaptureReleaseHandle {
    gate: Rc<RefCell<CaptureGate>>,
    request_tx: Sender<CaptureRequest>,
    native_released: Rc<Cell<bool>>,
}

impl CaptureReleaseHandle {
    pub(crate) async fn release(&self) -> bool {
        self.gate.borrow_mut().clear();
        let (completion, result) = oneshot::channel();
        if self
            .request_tx
            .send(CaptureRequest::Release(Some(completion)))
            .is_err()
        {
            return self.native_released.get();
        }
        result.await.unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn for_test(native_released: bool) -> Self {
        let (request_tx, request_rx) = channel();
        drop(request_rx);
        Self {
            gate: Rc::new(RefCell::new(CaptureGate::default())),
            request_tx,
            native_released: Rc::new(Cell::new(native_released)),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_controlled() -> (Self, TestCaptureReleaseControl) {
        let (request_tx, request_rx) = channel();
        (
            Self {
                gate: Rc::new(RefCell::new(CaptureGate::default())),
                request_tx,
                native_released: Rc::new(Cell::new(false)),
            },
            TestCaptureReleaseControl { request_rx },
        )
    }
}

impl CaptureReleaser for CaptureReleaseHandle {
    async fn release(&self) -> bool {
        CaptureReleaseHandle::release(self).await
    }
}

#[cfg(test)]
pub(crate) struct TestCaptureReleaseControl {
    request_rx: Receiver<CaptureRequest>,
}

#[cfg(test)]
impl TestCaptureReleaseControl {
    pub(crate) async fn next_release(&mut self) -> oneshot::Sender<bool> {
        match self.request_rx.recv().await {
            Some(CaptureRequest::Release(Some(completion))) => completion,
            _ => panic!("expected release request with completion channel"),
        }
    }
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle, u64),
    ContextInvalidated,
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// An unarmed outgoing edge was reached and its backend capture was released.
    CaptureCandidate(CaptureHandle, u64),
    /// The native backend proved that the pointer retreated from a released edge.
    EdgeRetreated(CaptureHandle, u64),
    /// A matching one-shot permit reached the edge and needs a current service decision.
    CommitRequested {
        handle: CaptureHandle,
        lease_epoch: u64,
        peer_session_epoch: u64,
        context_epoch: u64,
        decision: oneshot::Sender<bool>,
    },
    /// Capture was released after the service denied or dropped commit authorization.
    CommitDeniedReleased {
        handle: CaptureHandle,
        lease_epoch: u64,
    },
    /// An active outgoing capture was released.
    ClientReleased {
        handle: CaptureHandle,
        reason: CaptureReleaseReason,
    },
    /// Sending input failed before the connection task published readiness loss.
    PeerTransportFailed(u64),
    /// A valid active peer requested return-to-server release.
    PeerReleaseStarted {
        handle: CaptureHandle,
        release_epoch: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureReleaseReason {
    LocalCaptureLost,
    PeerLeft,
    PeerReleaseRequested,
    ServiceRequested,
    ReleaseBind,
}

impl CaptureReleaseReason {
    pub(crate) const fn failure_reason(self) -> Option<SwitchFailureReason> {
        match self {
            Self::LocalCaptureLost => Some(SwitchFailureReason::LocalPointerCaptureLost),
            Self::PeerLeft
            | Self::PeerReleaseRequested
            | Self::ServiceRequested
            | Self::ReleaseBind => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Debug)]
enum CaptureRequest {
    /// capture must release the mouse
    Release(Option<oneshot::Sender<bool>>),
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// Resume a released edge when the backend still has authoritative focus.
    ResumeIfFocused(CaptureHandle, u64),
    /// Session-scoped protocol Ack from an outgoing peer.
    PeerAck {
        handle: CaptureHandle,
        ownership: Ownership,
    },
    /// Session-scoped protocol Leave from an outgoing peer.
    PeerLeave {
        handle: CaptureHandle,
        ownership: Ownership,
    },
    /// Session-scoped protocol ReleaseRequest from an outgoing peer.
    PeerReleaseRequest {
        handle: CaptureHandle,
        ownership: Ownership,
        release_epoch: u64,
    },
    /// Session-scoped protocol Readiness update from an outgoing peer.
    PeerReadiness {
        handle: CaptureHandle,
        keyboard_ready: bool,
        pointer_ready: bool,
        session_epoch: u64,
    },
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnectionSender,
        release_bind: Vec<scancode::Linux>,
    ) -> Self {
        Self::build(backend, conn, release_bind, |capture_task| {
            spawn_local(capture_task.run())
        })
    }

    #[cfg(test)]
    pub(crate) fn new_disabled_for_test(
        conn: LanMouseConnectionSender,
        release_bind: Vec<scancode::Linux>,
    ) -> Self {
        Self::build(None, conn, release_bind, |mut capture_task| {
            spawn_local(async move {
                let _ = capture_task.wait_while_disabled().await;
            })
        })
    }

    fn build(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnectionSender,
        release_bind: Vec<scancode::Linux>,
        spawn: impl FnOnce(CaptureTask) -> JoinHandle<()>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let gate = Rc::new(RefCell::new(CaptureGate::default()));
        let context = CaptureContext::default();
        let native_released = Rc::new(Cell::new(true));
        let capture_task = CaptureTask {
            context: context.clone(),
            native_released: native_released.clone(),
            source_epoch: rand::random::<u64>().max(1),
            active_ownership: None,
            released_ownership: None,
            diagnostic_active_lease_epoch: None,
            active_peer_session_epoch: None,
            active_client: None,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            gate: gate.clone(),
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            state: Default::default(),
        };
        let task = spawn(capture_task);
        Self {
            context,
            native_released,
            cancellation_token,
            gate,
            request_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    pub(crate) fn release(&self) {
        self.request_release(None);
    }

    pub(crate) fn release_handle(&self) -> CaptureReleaseHandle {
        CaptureReleaseHandle {
            gate: self.gate.clone(),
            request_tx: self.request_tx.clone(),
            native_released: self.native_released.clone(),
        }
    }

    pub(crate) fn release_with_completion(&self, completion: oneshot::Sender<bool>) {
        if completion.is_closed() {
            return;
        }
        self.request_release(Some(completion));
    }

    fn request_release(&self, completion: Option<oneshot::Sender<bool>>) {
        self.gate.borrow_mut().clear();
        self.request_tx
            .send(CaptureRequest::Release(completion))
            .expect("channel closed");
    }

    pub(crate) fn arm(
        &self,
        handle: CaptureHandle,
        lease_epoch: u64,
        peer_session_epoch: u64,
        context_epoch: u64,
        valid_for: Duration,
    ) {
        if !self.context.is_current(context_epoch) {
            return;
        }
        let armed = self.gate.borrow_mut().arm(
            handle,
            lease_epoch,
            peer_session_epoch,
            context_epoch,
            valid_for,
        );
        if armed {
            self.request_tx
                .send(CaptureRequest::ResumeIfFocused(handle, context_epoch))
                .expect("channel closed");
        }
    }

    pub(crate) fn disarm(&self, lease_epoch: u64) {
        self.gate.borrow_mut().disarm(lease_epoch);
    }

    pub(crate) fn peer_ack(&self, handle: CaptureHandle, ownership: Ownership) {
        let _ = self
            .request_tx
            .send(CaptureRequest::PeerAck { handle, ownership });
    }

    pub(crate) fn peer_leave(&self, handle: CaptureHandle, ownership: Ownership) {
        let _ = self
            .request_tx
            .send(CaptureRequest::PeerLeave { handle, ownership });
    }

    pub(crate) fn peer_release_request(
        &self,
        handle: CaptureHandle,
        ownership: Ownership,
        release_epoch: u64,
    ) {
        let _ = self.request_tx.send(CaptureRequest::PeerReleaseRequest {
            handle,
            ownership,
            release_epoch,
        });
    }

    pub(crate) fn peer_readiness(
        &self,
        handle: CaptureHandle,
        keyboard_ready: bool,
        pointer_ready: bool,
        session_epoch: u64,
    ) {
        let _ = self.request_tx.send(CaptureRequest::PeerReadiness {
            handle,
            keyboard_ready,
            pointer_ready,
            session_epoch,
        });
    }

    pub(crate) fn context_epoch(&self) -> u64 {
        self.context.epoch()
    }

    pub(crate) fn context_is_current(&self, epoch: u64) -> bool {
        self.context.is_current(epoch)
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        let (request_tx, mut request_rx) = channel();
        let (_event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let gate = Rc::new(RefCell::new(CaptureGate::default()));
        let context = CaptureContext::default();
        let native_released = Rc::new(Cell::new(true));
        let task_cancel = cancellation_token.clone();
        let task_gate = gate.clone();
        let task_native_released = native_released.clone();
        let task = spawn_local(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    req = request_rx.recv() => match req {
                        Some(CaptureRequest::Release(completion)) => {
                            task_gate.borrow_mut().clear();
                            if let Some(completion) = completion {
                                let _ = completion.send(task_native_released.get());
                            }
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            }
        });
        Self {
            context,
            native_released,
            cancellation_token,
            gate,
            request_tx,
            task,
            event_rx,
        }
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    context: CaptureContext,
    native_released: Rc<Cell<bool>>,
    source_epoch: u64,
    active_ownership: Option<Ownership>,
    released_ownership: Option<(CaptureHandle, Ownership)>,
    // Diagnostic identity only; the gate remains the authorization authority.
    diagnostic_active_lease_epoch: Option<u64>,
    active_peer_session_epoch: Option<u64>,
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: LanMouseConnectionSender,
    event_tx: Sender<ICaptureEvent>,
    gate: Rc<RefCell<CaptureGate>>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    state: State,
}

impl CaptureTask {
    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
        self.gate.borrow_mut().remove(handle);
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_pos(&self, handle: CaptureHandle) -> Position {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .1
    }

    fn get_type(&self, handle: CaptureHandle) -> CaptureType {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .2
    }

    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
            }
            if !self.wait_while_disabled().await {
                return;
            }
        }
    }

    async fn wait_while_disabled(&mut self) -> bool {
        loop {
            tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => return false,
                r = self.request_rx.recv() => match r.expect("channel closed") {
                    CaptureRequest::Reenable => return true,
                    CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                    CaptureRequest::Destroy(h) => self.remove_capture(h),
                    CaptureRequest::Release(completion) => {
                        self.gate.borrow_mut().clear();
                        if let Some(completion) = completion {
                            let _ = completion.send(self.native_released.get());
                        }
                    }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                    CaptureRequest::ResumeIfFocused(..)
                    | CaptureRequest::PeerAck { .. }
                    | CaptureRequest::PeerLeave { .. }
                    | CaptureRequest::PeerReadiness { .. } => {}
                    CaptureRequest::PeerReleaseRequest {
                        handle,
                        ownership,
                        release_epoch,
                    } => {
                        if self.released_ownership == Some((handle, ownership)) {
                            if let Err(error) = self
                                .conn
                                .send(
                                    ProtoEvent::ReleaseAck {
                                        ownership,
                                        release_epoch,
                                    },
                                    handle,
                                )
                                .await
                            {
                                log::warn!(
                                    "failed to acknowledge release epoch {release_epoch}: {error}"
                                );
                            }
                        }
                    }
                },
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::with_context(self.backend, self.context.clone()) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };
        self.native_released.set(false);

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            let cleanup = capture.terminate().await;
            self.native_released.set(cleanup.is_ok());
            cleanup?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;
        self.gate.borrow_mut().clear();
        self.active_client = None;
        self.active_ownership = None;
        self.active_peer_session_epoch = None;
        self.diagnostic_active_lease_epoch = None;

        // FIXME replace with async drop when stabilized
        let cleanup = capture.terminate().await;
        self.native_released.set(cleanup.is_ok());
        cleanup?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        let context = self.context.clone();
        let mut observed_epoch = context.epoch();
        loop {
            tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => break,
                _ = context.changed() => {
                    let epoch = context.epoch();
                    if epoch != observed_epoch {
                        observed_epoch = epoch;
                        self.gate.borrow_mut().clear();
                        self.release_capture(capture, CaptureReleaseReason::LocalCaptureLost).await?;
                        self.event_tx.send(ICaptureEvent::ContextInvalidated).expect("channel closed");
                    }
                },
                e = self.request_rx.recv() => {
                    let request = e.expect("channel closed");
                    self.handle_session_request(capture, &context, request).await?;
                },
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
            }
        }
        Ok(())
    }

    async fn handle_session_request(
        &mut self,
        capture: &mut InputCapture,
        context: &CaptureContext,
        request: CaptureRequest,
    ) -> Result<(), CaptureError> {
        match request {
            CaptureRequest::Reenable => { /* already active */ }
            CaptureRequest::Release(completion) => {
                self.gate.borrow_mut().clear();
                if completion.as_ref().is_some_and(oneshot::Sender::is_closed) {
                    return Ok(());
                }
                let result = self
                    .release_capture(capture, CaptureReleaseReason::ServiceRequested)
                    .await;
                if let Some(completion) = completion {
                    let _ = completion.send(result.is_ok());
                }
                result?;
            }
            CaptureRequest::Create(h, p, t) => {
                self.add_capture(h, p, t);
                capture.create(h, p).await?;
            }
            CaptureRequest::Destroy(h) => {
                self.remove_capture(h);
                capture.destroy(h).await?;
            }
            CaptureRequest::SetReleaseBind(bind) => {
                self.release_bind.borrow_mut().clone_from(&bind);
            }
            CaptureRequest::ResumeIfFocused(handle, context_epoch) => {
                if !context.is_current(context_epoch) {
                    return Ok(());
                }
                if capture.resume_if_focused(handle, context_epoch).await? {
                    log::info!("resuming still-focused edge for client {handle}");
                } else {
                    log::info!(
                        "capture grant for client {handle} is waiting for a new edge crossing"
                    );
                }
            }
            CaptureRequest::PeerAck { handle, ownership } => {
                if self.active_client == Some(handle) && self.active_ownership == Some(ownership) {
                    log::info!("client {handle} acknowledged the connection!");
                    self.state = State::Sending;
                }
            }
            CaptureRequest::PeerLeave { handle, ownership } => {
                if self.active_client == Some(handle) && self.active_ownership == Some(ownership) {
                    log::info!("releasing capture: left remote client device region");
                    self.release_capture(capture, CaptureReleaseReason::PeerLeft)
                        .await?;
                }
            }
            CaptureRequest::PeerReadiness {
                handle,
                keyboard_ready,
                pointer_ready,
                session_epoch,
            } => {
                if self.active_client == Some(handle)
                    && (!keyboard_ready
                        || !pointer_ready
                        || self.active_peer_session_epoch != Some(session_epoch))
                {
                    self.state = State::WaitingForAck;
                    log::warn!("pausing input delivery: peer input readiness changed");
                }
            }
            CaptureRequest::PeerReleaseRequest {
                handle,
                ownership,
                release_epoch,
            } => {
                let active =
                    self.active_client == Some(handle) && self.active_ownership == Some(ownership);
                if !active && self.released_ownership != Some((handle, ownership)) {
                    return Ok(());
                }
                log::info!("releasing capture for peer request epoch {release_epoch}");
                if active {
                    self.event_tx
                        .send(ICaptureEvent::PeerReleaseStarted {
                            handle,
                            release_epoch,
                        })
                        .expect("channel closed");
                    self.release_capture(capture, CaptureReleaseReason::PeerReleaseRequested)
                        .await?;
                }
                if let Err(error) = self
                    .conn
                    .send(
                        ProtoEvent::ReleaseAck {
                            ownership,
                            release_epoch,
                        },
                        handle,
                    )
                    .await
                {
                    log::warn!("failed to acknowledge release epoch {release_epoch}: {error}");
                }
            }
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureObservation),
    ) -> Result<(), CaptureError> {
        let (handle, observation) = event;
        let CaptureObservation {
            event,
            context_epoch,
        } = observation;
        if !self.context.is_current(context_epoch) {
            return Ok(());
        }
        log::trace!("({handle}): {event:?}");

        if matches!(event, CaptureEvent::Begin | CaptureEvent::EdgeRetreated) {
            tracing::info!(
                target: "lan_mouse::capture_diagnostics",
                event = "capture_control_event",
                capture_event = ?event,
                handle,
                active_client = ?self.active_client,
                active_lease_epoch = ?self.diagnostic_active_lease_epoch,
                peer_session_epoch = ?self.active_peer_session_epoch,
                last_armed_lease_epoch = self.gate.borrow().last_epoch,
                "Capture control event received"
            );
        }

        if event == CaptureEvent::EdgeRetreated {
            if self.active_client == Some(handle) {
                log::warn!("releasing capture: local pointer capture was lost");
                return self
                    .release_capture(capture, CaptureReleaseReason::LocalCaptureLost)
                    .await;
            }
            self.event_tx
                .send(ICaptureEvent::EdgeRetreated(handle, context_epoch))
                .expect("channel closed");
            return Ok(());
        }

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            return self
                .release_capture(capture, CaptureReleaseReason::ReleaseBind)
                .await;
        }

        if event == CaptureEvent::Begin {
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle, context_epoch))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(self.get_pos(handle)) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // An outgoing capture may only become active by consuming a current,
        // one-shot permit. The first crossing is released before the service
        // may start any controller work.
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            let permit = self
                .gate
                .borrow_mut()
                .consume(handle)
                .filter(|permit| permit.context_epoch == context_epoch);
            let Some(permit) = permit else {
                release_then_notify(capture.release(), || {
                    self.event_tx
                        .send(ICaptureEvent::CaptureCandidate(handle, context_epoch))
                        .expect("channel closed");
                })
                .await?;
                return Ok(());
            };

            let authorized = request_commit_authorization(&self.event_tx, handle, permit).await;
            if !authorized || !self.context.is_current(context_epoch) {
                release_then_notify(capture.release(), || {
                    self.event_tx
                        .send(ICaptureEvent::CommitDeniedReleased {
                            handle,
                            lease_epoch: permit.lease_epoch,
                        })
                        .expect("channel closed");
                })
                .await?;
                return Ok(());
            }

            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
            self.active_ownership = Some(Ownership {
                source_epoch: self.source_epoch,
                receiver_epoch: permit.peer_session_epoch,
                lease_epoch: permit.lease_epoch,
            });
            self.active_peer_session_epoch = Some(permit.peer_session_epoch);
            self.diagnostic_active_lease_epoch = Some(permit.lease_epoch);
            tracing::info!(
                target: "lan_mouse::capture_diagnostics",
                event = "capture_lease_activated",
                handle,
                lease_epoch = permit.lease_epoch,
                peer_session_epoch = permit.peer_session_epoch,
                "Capture lease activated"
            );
        }

        if Some(handle) != self.active_client {
            capture.release().await?;
            return Ok(());
        }

        let opposite_pos = to_proto_pos(self.get_pos(handle).opposite());
        let ownership = self.active_ownership.expect("active capture ownership");

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter {
                position: opposite_pos,
                ownership,
            },
            CaptureEvent::EdgeRetreated => unreachable!("retreat handled before capture routing"),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => ProtoEvent::Enter {
                    position: opposite_pos,
                    ownership,
                },
                State::Sending => ProtoEvent::Input {
                    event: e,
                    ownership,
                },
            },
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("pausing input delivery: {e}"));
            self.state = State::WaitingForAck;
            self.event_tx
                .send(ICaptureEvent::PeerTransportFailed(handle))
                .expect("channel closed");
        }
        Ok(())
    }

    async fn release_capture(
        &mut self,
        capture: &mut InputCapture,
        reason: CaptureReleaseReason,
    ) -> Result<(), CaptureError> {
        tracing::info!(
            target: "lan_mouse::capture_diagnostics",
            event = "capture_release_requested",
            ?reason,
            active_client = ?self.active_client,
            active_lease_epoch = ?self.diagnostic_active_lease_epoch,
            peer_session_epoch = ?self.active_peer_session_epoch,
            "Capture release requested"
        );
        let released_handle = self.active_client;
        let ownership = self.active_ownership;
        // Local keyboard and pointer ownership must be restored before any
        // network cleanup can block or fail.
        let pressed_keys = capture.release_and_take_pressed_keys().await?;
        self.active_client = None;
        self.active_ownership = None;
        self.diagnostic_active_lease_epoch = None;

        // If we had an active client, notify it after local release.
        if let Some(handle) = released_handle {
            let ownership = ownership.expect("active capture ownership");
            self.released_ownership = Some((handle, ownership));
            self.active_peer_session_epoch = None;
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in pressed_keys {
                let key_up = ProtoEvent::Input {
                    ownership,
                    event: Event::Keyboard(KeyboardEvent::Key {
                        time: 0,
                        key: key as u32,
                        state: 0,
                    }),
                };
                if let Err(e) = self.conn.send(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input {
                ownership,
                event: Event::Keyboard(KeyboardEvent::Modifiers {
                    depressed: 0,
                    latched: 0,
                    locked: 0,
                    group: 0,
                }),
            };
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self
                .conn
                .send(ProtoEvent::Leave { ownership }, handle)
                .await
            {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        if let Some(handle) = released_handle {
            self.event_tx
                .send(ICaptureEvent::ClientReleased { handle, reason })
                .expect("channel closed");
        }
        Ok(())
    }
}

async fn request_commit_authorization(
    event_tx: &Sender<ICaptureEvent>,
    handle: CaptureHandle,
    permit: CapturePermit,
) -> bool {
    let (decision_tx, decision_rx) = oneshot::channel();
    event_tx
        .send(ICaptureEvent::CommitRequested {
            handle,
            lease_epoch: permit.lease_epoch,
            peer_session_epoch: permit.peer_session_epoch,
            context_epoch: permit.context_epoch,
            decision: decision_tx,
        })
        .expect("channel closed");
    decision_rx.await.unwrap_or(false)
}

async fn release_then_notify<F, N, E>(release: F, notify: N) -> Result<(), E>
where
    F: Future<Output = Result<(), E>>,
    N: FnOnce(),
{
    release.await?;
    notify();
    Ok(())
}

#[derive(Debug, Default)]
struct CaptureGate {
    armed: Option<CapturePermit>,
    last_epoch: u64,
}

#[derive(Clone, Copy, Debug)]
struct CapturePermit {
    handle: CaptureHandle,
    lease_epoch: u64,
    peer_session_epoch: u64,
    context_epoch: u64,
    expires_at: Instant,
}

impl CaptureGate {
    fn arm(
        &mut self,
        handle: CaptureHandle,
        lease_epoch: u64,
        peer_session_epoch: u64,
        context_epoch: u64,
        valid_for: Duration,
    ) -> bool {
        if lease_epoch > self.last_epoch {
            if let Some(expires_at) = Instant::now().checked_add(valid_for) {
                self.last_epoch = lease_epoch;
                self.armed = Some(CapturePermit {
                    handle,
                    lease_epoch,
                    peer_session_epoch,
                    context_epoch,
                    expires_at,
                });
                return true;
            }
        }
        false
    }

    fn consume(&mut self, handle: CaptureHandle) -> Option<CapturePermit> {
        let permit = self.armed?;
        if permit.expires_at <= Instant::now() {
            self.armed = None;
            return None;
        }
        if permit.handle != handle {
            return None;
        }
        self.armed = None;
        Some(permit)
    }

    fn disarm(&mut self, lease_epoch: u64) {
        if self
            .armed
            .is_some_and(|permit| permit.lease_epoch == lease_epoch)
        {
            self.armed = None;
        }
    }

    fn remove(&mut self, handle: CaptureHandle) {
        if self.armed.is_some_and(|permit| permit.handle == handle) {
            self.armed = None;
        }
    }

    fn clear(&mut self) {
        self.armed = None;
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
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

    #[test]
    fn only_local_capture_loss_requests_a_failure_notification() {
        assert_eq!(CaptureReleaseReason::PeerLeft.failure_reason(), None);
        assert_eq!(CaptureReleaseReason::ReleaseBind.failure_reason(), None);
        assert_eq!(
            CaptureReleaseReason::LocalCaptureLost.failure_reason(),
            Some(SwitchFailureReason::LocalPointerCaptureLost)
        );
    }
    use std::{cell::RefCell, rc::Rc};

    #[tokio::test]
    async fn release_receipt_requires_native_completion_and_revokes_the_permit() {
        for native_result in [Some(true), Some(false), None] {
            let (request_tx, mut request_rx) = channel();
            let gate = Rc::new(RefCell::new(CaptureGate::default()));
            gate.borrow_mut().arm(4, 7, 22, 1, Duration::from_secs(1));
            let release = CaptureReleaseHandle {
                gate: gate.clone(),
                request_tx,
                native_released: Rc::new(Cell::new(false)),
            };
            let completion = async {
                let CaptureRequest::Release(Some(completion)) = request_rx.recv().await.unwrap()
                else {
                    panic!("expected release request");
                };
                assert!(gate.borrow().armed.is_none());
                if let Some(result) = native_result {
                    completion.send(result).unwrap();
                }
            };
            let (reported, ()) = futures::join!(release.release(), completion);
            assert_eq!(reported, native_result == Some(true));
        }
    }

    #[tokio::test]
    async fn stopped_capture_reports_only_its_completed_cleanup_result() {
        for completed in [false, true] {
            let (request_tx, request_rx) = channel();
            drop(request_rx);
            let release = CaptureReleaseHandle {
                gate: Rc::new(RefCell::new(CaptureGate::default())),
                request_tx,
                native_released: Rc::new(Cell::new(completed)),
            };
            assert_eq!(release.release().await, completed);
        }
    }

    fn make_test_capture_task() -> (
        CaptureTask,
        Receiver<ICaptureEvent>,
        Receiver<(lan_mouse_ipc::ClientHandle, ProtoEvent)>,
    ) {
        let (_request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let (conn, sent_rx) = LanMouseConnectionSender::for_test();
        let task = CaptureTask {
            context: CaptureContext::default(),
            native_released: Rc::new(Cell::new(false)),
            source_epoch: 11,
            active_ownership: None,
            released_ownership: None,
            diagnostic_active_lease_epoch: None,
            active_peer_session_epoch: None,
            active_client: None,
            backend: Some(input_capture::Backend::Dummy),
            cancellation_token: CancellationToken::new(),
            captures: Default::default(),
            conn,
            event_tx,
            gate: Rc::new(RefCell::new(CaptureGate::default())),
            release_bind: Rc::new(RefCell::new(Vec::new())),
            request_rx,
            state: State::WaitingForAck,
        };
        (task, event_rx, sent_rx)
    }

    fn make_test_capture_pair() -> (
        Capture,
        CaptureTask,
        Receiver<(lan_mouse_ipc::ClientHandle, ProtoEvent)>,
    ) {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let gate = Rc::new(RefCell::new(CaptureGate::default()));
        let context = CaptureContext::default();
        let native_released = Rc::new(Cell::new(false));
        let (conn, sent_rx) = LanMouseConnectionSender::for_test();
        let task = CaptureTask {
            context: context.clone(),
            native_released: native_released.clone(),
            source_epoch: 11,
            active_ownership: None,
            released_ownership: None,
            diagnostic_active_lease_epoch: None,
            active_peer_session_epoch: None,
            active_client: None,
            backend: Some(input_capture::Backend::Dummy),
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            gate: gate.clone(),
            release_bind: Rc::new(RefCell::new(vec![
                scancode::Linux::KeyLeftCtrl,
                scancode::Linux::KeyLeftShift,
            ])),
            request_rx,
            state: State::WaitingForAck,
        };
        let capture = Capture {
            context,
            native_released,
            cancellation_token,
            gate,
            request_tx,
            task: spawn_local(async {}),
            event_rx,
        };
        (capture, task, sent_rx)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn disarm_blocks_ready_capture_begin_from_emitting_enter() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut capture_ctl, mut task, mut sent_rx) = make_test_capture_pair();
                let context = task.context.clone();
                let mut input_capture = InputCapture::with_context(
                    Some(input_capture::Backend::Dummy),
                    context.clone(),
                )
                .await
                .unwrap();

                task.add_capture(4, Position::Left, CaptureType::Default);
                input_capture.create(4, Position::Left).await.unwrap();

                // Ensure DummyInputCapture's initial CaptureEvent::Begin tick is already ready.
                tokio::time::sleep(Duration::from_millis(5)).await;

                capture_ctl.arm(4, 7, 22, context.epoch(), Duration::from_secs(1));
                assert!(capture_ctl.gate.borrow().armed.is_some());

                // Revoke synchronously before the session loop polls capture.next().
                capture_ctl.disarm(7);
                assert!(capture_ctl.gate.borrow().armed.is_none());

                let cancel = task.cancellation_token.clone();
                let driver = async {
                    let mut saw_candidate = false;
                    while let Some(event) = capture_ctl.event_rx.recv().await {
                        match event {
                            ICaptureEvent::CommitRequested { decision, .. } => {
                                let _ = decision.send(true);
                                panic!("disarmed permit must not request commit authorization");
                            }
                            ICaptureEvent::CaptureCandidate(4, _) => {
                                saw_candidate = true;
                                cancel.cancel();
                                break;
                            }
                            _ => {}
                        }
                    }
                    assert!(saw_candidate);
                };

                let (session_res, ()) =
                    futures::join!(task.do_capture_session(&mut input_capture), driver);
                session_res.unwrap();
                drop(task);
                assert!(
                    sent_rx.recv().await.is_none(),
                    "disarmed permit must not emit ProtoEvent::Enter"
                );
                input_capture.terminate().await.unwrap();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn release_handle_blocks_ready_capture_begin_from_emitting_enter() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut capture_ctl, mut task, mut sent_rx) = make_test_capture_pair();
                let context = task.context.clone();
                let mut input_capture = InputCapture::with_context(
                    Some(input_capture::Backend::Dummy),
                    context.clone(),
                )
                .await
                .unwrap();

                task.add_capture(4, Position::Left, CaptureType::Default);
                input_capture.create(4, Position::Left).await.unwrap();

                // Ensure DummyInputCapture's initial CaptureEvent::Begin tick is already ready.
                tokio::time::sleep(Duration::from_millis(5)).await;

                capture_ctl.arm(4, 7, 22, context.epoch(), Duration::from_secs(1));
                assert!(capture_ctl.gate.borrow().armed.is_some());

                let release_handle = capture_ctl.release_handle();
                let release_fut = release_handle.release();

                let cancel = task.cancellation_token.clone();
                let driver = async {
                    let mut saw_candidate = false;
                    while let Some(event) = capture_ctl.event_rx.recv().await {
                        match event {
                            ICaptureEvent::CommitRequested { decision, .. } => {
                                let _ = decision.send(true);
                                panic!("released permit must not request commit authorization");
                            }
                            ICaptureEvent::CaptureCandidate(4, _) => {
                                saw_candidate = true;
                                cancel.cancel();
                                break;
                            }
                            _ => {}
                        }
                    }
                    assert!(saw_candidate);
                };

                let (released, session_res, ()) = futures::join!(
                    release_fut,
                    task.do_capture_session(&mut input_capture),
                    driver
                );
                assert!(released);
                session_res.unwrap();
                drop(task);
                assert!(
                    sent_rx.recv().await.is_none(),
                    "released permit must not emit ProtoEvent::Enter"
                );
                input_capture.terminate().await.unwrap();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn peer_ack_and_active_readiness_loss_transition_capture_task_state() {
        let (mut task, _event_rx, _sent_rx) = make_test_capture_task();
        let context = task.context.clone();
        let mut capture =
            InputCapture::with_context(Some(input_capture::Backend::Dummy), context.clone())
                .await
                .unwrap();

        let ownership = Ownership {
            source_epoch: 11,
            receiver_epoch: 22,
            lease_epoch: 7,
        };
        task.active_client = Some(1);
        task.active_ownership = Some(ownership);
        task.active_peer_session_epoch = Some(22);
        task.state = State::WaitingForAck;

        // Mismatched handle or ownership must not transition to Sending.
        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerAck {
                handle: 2,
                ownership,
            },
        )
        .await
        .unwrap();
        assert_eq!(task.state, State::WaitingForAck);

        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerAck {
                handle: 1,
                ownership,
            },
        )
        .await
        .unwrap();
        assert_eq!(task.state, State::Sending);

        // Non-active peer readiness loss must not pause active peer delivery.
        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerReadiness {
                handle: 2,
                keyboard_ready: false,
                pointer_ready: false,
                session_epoch: 0,
            },
        )
        .await
        .unwrap();
        assert_eq!(task.state, State::Sending);

        // Active peer readiness loss pauses delivery back to WaitingForAck.
        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerReadiness {
                handle: 1,
                keyboard_ready: false,
                pointer_ready: true,
                session_epoch: 22,
            },
        )
        .await
        .unwrap();
        assert_eq!(task.state, State::WaitingForAck);

        // Re-ack and verify changed session_epoch also pauses delivery.
        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerAck {
                handle: 1,
                ownership,
            },
        )
        .await
        .unwrap();
        assert_eq!(task.state, State::Sending);

        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerReadiness {
                handle: 1,
                keyboard_ready: true,
                pointer_ready: true,
                session_epoch: 23,
            },
        )
        .await
        .unwrap();
        assert_eq!(task.state, State::WaitingForAck);
        capture.terminate().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn peer_leave_releases_active_capture_and_emits_client_released() {
        let (mut task, mut event_rx, mut sent_rx) = make_test_capture_task();
        let context = task.context.clone();
        let mut capture =
            InputCapture::with_context(Some(input_capture::Backend::Dummy), context.clone())
                .await
                .unwrap();

        let ownership = Ownership {
            source_epoch: 11,
            receiver_epoch: 22,
            lease_epoch: 7,
        };
        task.active_client = Some(1);
        task.active_ownership = Some(ownership);
        task.active_peer_session_epoch = Some(22);
        task.state = State::Sending;

        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerLeave {
                handle: 1,
                ownership,
            },
        )
        .await
        .unwrap();

        assert_eq!(task.active_client, None);
        assert_eq!(task.active_ownership, None);
        assert_eq!(task.released_ownership, Some((1, ownership)));

        // Modifier reset followed by Leave.
        let (h1, e1) = sent_rx.recv().await.unwrap();
        assert_eq!(h1, 1);
        assert!(matches!(
            e1,
            ProtoEvent::Input {
                ownership: o,
                event: Event::Keyboard(KeyboardEvent::Modifiers {
                    depressed: 0,
                    latched: 0,
                    locked: 0,
                    group: 0,
                }),
            } if o == ownership
        ));
        let (h2, e2) = sent_rx.recv().await.unwrap();
        assert_eq!(h2, 1);
        assert_eq!(e2, ProtoEvent::Leave { ownership });

        assert!(matches!(
            event_rx.recv().await.unwrap(),
            ICaptureEvent::ClientReleased {
                handle: 1,
                reason: CaptureReleaseReason::PeerLeft,
            }
        ));
        capture.terminate().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn peer_release_request_releases_capture_and_emits_matching_release_ack() {
        let (mut task, mut event_rx, mut sent_rx) = make_test_capture_task();
        let context = task.context.clone();
        let mut capture =
            InputCapture::with_context(Some(input_capture::Backend::Dummy), context.clone())
                .await
                .unwrap();

        let ownership = Ownership {
            source_epoch: 11,
            receiver_epoch: 22,
            lease_epoch: 7,
        };
        task.active_client = Some(1);
        task.active_ownership = Some(ownership);
        task.active_peer_session_epoch = Some(22);
        task.state = State::Sending;

        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerReleaseRequest {
                handle: 1,
                ownership,
                release_epoch: 42,
            },
        )
        .await
        .unwrap();

        assert_eq!(task.active_client, None);
        assert_eq!(task.released_ownership, Some((1, ownership)));

        assert!(matches!(
            event_rx.recv().await.unwrap(),
            ICaptureEvent::PeerReleaseStarted {
                handle: 1,
                release_epoch: 42,
            }
        ));
        assert!(matches!(
            event_rx.recv().await.unwrap(),
            ICaptureEvent::ClientReleased {
                handle: 1,
                reason: CaptureReleaseReason::PeerReleaseRequested,
            }
        ));

        // Modifiers reset, Leave, then ReleaseAck with matching ownership.
        let _ = sent_rx.recv().await.unwrap();
        assert_eq!(
            sent_rx.recv().await.unwrap(),
            (1, ProtoEvent::Leave { ownership })
        );
        assert_eq!(
            sent_rx.recv().await.unwrap(),
            (
                1,
                ProtoEvent::ReleaseAck {
                    ownership,
                    release_epoch: 42,
                }
            )
        );

        // Retransmitted ReleaseRequest for released_ownership still emits ReleaseAck.
        task.handle_session_request(
            &mut capture,
            &context,
            CaptureRequest::PeerReleaseRequest {
                handle: 1,
                ownership,
                release_epoch: 43,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            sent_rx.recv().await.unwrap(),
            (
                1,
                ProtoEvent::ReleaseAck {
                    ownership,
                    release_epoch: 43,
                }
            )
        );
        capture.terminate().await.unwrap();
    }

    #[test]
    fn first_crossing_has_no_capture_permit() {
        let mut gate = CaptureGate::default();

        assert!(gate.consume(4).is_none());
    }

    #[test]
    fn permit_is_targeted_and_consumed_once() {
        let mut gate = CaptureGate::default();
        gate.arm(4, 7, 22, 1, Duration::from_secs(1));

        assert!(gate.consume(5).is_none());
        let permit = gate.consume(4).unwrap();
        assert_eq!(permit.lease_epoch, 7);
        assert_eq!(permit.peer_session_epoch, 22);
        assert!(gate.consume(4).is_none());
    }

    #[test]
    fn delayed_arm_and_disarm_cannot_change_newer_permit() {
        let mut gate = CaptureGate::default();
        assert!(gate.arm(4, 8, 22, 1, Duration::from_secs(1)));
        assert!(!gate.arm(5, 7, 31, 1, Duration::from_secs(1)));
        gate.disarm(7);

        assert_eq!(gate.consume(4).unwrap().lease_epoch, 8);
    }

    #[test]
    fn expired_permit_cannot_enable_capture() {
        let mut gate = CaptureGate::default();
        gate.arm(4, 8, 22, 1, Duration::ZERO);

        assert!(gate.consume(4).is_none());
    }

    #[tokio::test]
    async fn release_completes_before_candidate_notification() {
        let order = Rc::new(RefCell::new(Vec::new()));
        let release_order = order.clone();
        let notify_order = order.clone();

        release_then_notify(
            async move {
                release_order.borrow_mut().push("released");
                Ok::<_, ()>(())
            },
            move || notify_order.borrow_mut().push("notified"),
        )
        .await
        .unwrap();

        assert_eq!(&*order.borrow(), &["released", "notified"]);
    }

    #[tokio::test]
    async fn enter_authorization_waits_for_service_commit_decision() {
        let (event_tx, mut event_rx) = channel();
        let permit = CapturePermit {
            handle: 4,
            lease_epoch: 7,
            peer_session_epoch: 22,
            context_epoch: 1,
            expires_at: Instant::now() + Duration::from_secs(1),
        };

        let request = request_commit_authorization(&event_tx, 4, permit);
        let decision = async {
            let ICaptureEvent::CommitRequested {
                handle,
                lease_epoch,
                peer_session_epoch,
                decision,
                ..
            } = event_rx.recv().await.unwrap()
            else {
                panic!("expected commit request");
            };
            assert_eq!(handle, 4);
            assert_eq!(lease_epoch, 7);
            assert_eq!(peer_session_epoch, 22);
            decision.send(true).unwrap();
        };

        let (authorized, ()) = futures::join!(request, decision);
        assert!(authorized);
    }

    #[tokio::test]
    async fn dropped_commit_decision_fails_closed() {
        let (event_tx, mut event_rx) = channel();
        let permit = CapturePermit {
            handle: 4,
            lease_epoch: 7,
            peer_session_epoch: 22,
            context_epoch: 1,
            expires_at: Instant::now() + Duration::from_secs(1),
        };

        let request = request_commit_authorization(&event_tx, 4, permit);
        let decision = async {
            let ICaptureEvent::CommitRequested { decision, .. } = event_rx.recv().await.unwrap()
            else {
                panic!("expected commit request");
            };
            drop(decision);
        };

        let (authorized, ()) = futures::join!(request, decision);
        assert!(!authorized);
    }

    #[tokio::test]
    async fn drop_guard_does_not_panic_when_receiver_is_closed() {
        let (tx, mut rx) = channel();
        let guard = DropGuard::new(tx, "started", "stopped");
        assert_eq!(rx.recv().await, Some("started"));
        drop(rx);
        drop(guard);
    }

    #[tokio::test]
    async fn capture_release_handle_implements_capture_releaser() {
        let handle = CaptureReleaseHandle::for_test(true);
        assert!(CaptureReleaser::release(&handle).await);

        let (controlled, mut control) = CaptureReleaseHandle::for_test_controlled();
        let driver = async {
            let completion = control.next_release().await;
            completion.send(true).unwrap();
        };
        let (released, ()) = futures::join!(CaptureReleaser::release(&controlled), driver);
        assert!(released);
    }
}
