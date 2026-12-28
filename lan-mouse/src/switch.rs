use crate::{config::SwitchControllerConfig, notification::SwitchFailureReason};
use futures::StreamExt;
use lan_mouse_ipc::{ClientHandle, SwitchHost};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const PROTOCOL_VERSION: u16 = 3;
const POLL_WAIT_HEADER: &str = "x-poll-wait-ms";
// Controller responses contain one state record. Capping them prevents a
// broken or unauthenticated endpoint from turning control traffic into an
// unbounded allocation.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LeaseIdentity {
    pub(crate) request_id: String,
    pub(crate) lease_id: String,
    pub(crate) lease_epoch: u64,
    pub(crate) peer_session_epoch: u64,
    pub(crate) expires_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GrantIdentity {
    pub(crate) request_epoch: u64,
    pub(crate) grant_epoch: u64,
    pub(crate) expires_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GateContext {
    pub(crate) handle: ClientHandle,
    pub(crate) target: SwitchHost,
    pub(crate) lease: LeaseIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EdgeIntentKey {
    pub(crate) handle: ClientHandle,
    pub(crate) target: SwitchHost,
    pub(crate) peer_session_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EdgeIntentDecision {
    Primed,
    AwaitingRetreat,
    Confirmed,
}

#[derive(Clone, Copy, Debug)]
struct EdgeIntent {
    key: EdgeIntentKey,
    rearmed: bool,
    expires_at: Instant,
}

pub(crate) struct EdgeIntentGate {
    valid_for: Duration,
    intent: Option<EdgeIntent>,
}

impl EdgeIntentGate {
    pub(crate) fn new(valid_for: Duration) -> Self {
        Self {
            valid_for,
            intent: None,
        }
    }

    pub(crate) fn candidate(&mut self, key: EdgeIntentKey, now: Instant) -> EdgeIntentDecision {
        self.expire(now);
        if let Some(intent) = self.intent {
            if intent.key == key {
                if intent.rearmed {
                    self.intent = None;
                    return EdgeIntentDecision::Confirmed;
                }
                return EdgeIntentDecision::AwaitingRetreat;
            }
        }

        self.intent = now
            .checked_add(self.valid_for)
            .map(|expires_at| EdgeIntent {
                key,
                rearmed: false,
                expires_at,
            });
        EdgeIntentDecision::Primed
    }

    pub(crate) fn retreat(&mut self, handle: ClientHandle, now: Instant) -> bool {
        self.expire(now);
        let Some(expires_at) = now.checked_add(self.valid_for) else {
            self.intent = None;
            return false;
        };
        let Some(intent) = self.intent.as_mut() else {
            return false;
        };
        if intent.key.handle != handle {
            return false;
        }
        intent.rearmed = true;
        intent.expires_at = expires_at;
        true
    }

    pub(crate) fn remove(&mut self, handle: ClientHandle) {
        if self
            .intent
            .is_some_and(|intent| intent.key.handle == handle)
        {
            self.intent = None;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.intent = None;
    }

    fn expire(&mut self, now: Instant) {
        if self.intent.is_some_and(|intent| intent.expires_at <= now) {
            self.intent = None;
        }
    }
}

impl GateContext {
    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.handle == other.handle
            && self.target == other.target
            && self.lease.request_id == other.lease.request_id
            && self.lease.lease_id == other.lease.lease_id
            && self.lease.lease_epoch == other.lease.lease_epoch
            && self.lease.peer_session_epoch == other.lease.peer_session_epoch
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BundleGateState {
    Local,
    Preparing(GateContext),
    GrantArmed {
        context: GateContext,
        grant: GrantIdentity,
    },
    RemoteOwned {
        context: GateContext,
        grant: GrantIdentity,
        renewed_until_ms: u64,
    },
}

impl Default for BundleGateState {
    fn default() -> Self {
        Self::Local
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub(crate) enum GateError {
    #[error("input bundle is already reserved")]
    Busy,
    #[error("peer keyboard and pointer bundle is not ready")]
    PeerNotReady,
    #[error("request or lease identity is invalid")]
    InvalidIdentity,
    #[error("request, lease, or grant identity is stale")]
    StaleIdentity,
    #[error("bundle lease or grant expired")]
    Expired,
    #[error("gate transition is not valid in the current state")]
    InvalidState,
}

#[derive(Debug, Default)]
pub(crate) struct BundleLeaseManager {
    state: BundleGateState,
    next_lease_epoch: u64,
}

impl BundleLeaseManager {
    #[cfg(test)]
    pub(crate) fn state(&self) -> &BundleGateState {
        &self.state
    }

    pub(crate) fn context(&self) -> Option<&GateContext> {
        match &self.state {
            BundleGateState::Local => None,
            BundleGateState::Preparing(context)
            | BundleGateState::GrantArmed { context, .. }
            | BundleGateState::RemoteOwned { context, .. } => Some(context),
        }
    }

    pub(crate) fn is_remote_owned(&self) -> bool {
        matches!(self.state, BundleGateState::RemoteOwned { .. })
    }

    pub(crate) fn reserve(
        &mut self,
        handle: ClientHandle,
        target: SwitchHost,
        request_id: String,
        lease_id: String,
        peer_session_epoch: u64,
        peer_bundle_ready: bool,
        now_ms: u64,
        lease_ttl_ms: u64,
    ) -> Result<GateContext, GateError> {
        if self.state != BundleGateState::Local {
            return Err(GateError::Busy);
        }
        if !peer_bundle_ready || peer_session_epoch == 0 {
            return Err(GateError::PeerNotReady);
        }
        if request_id.is_empty() || lease_id.is_empty() || lease_ttl_ms == 0 {
            return Err(GateError::InvalidIdentity);
        }
        let expires_at_ms = now_ms
            .checked_add(lease_ttl_ms)
            .ok_or(GateError::InvalidIdentity)?;
        self.next_lease_epoch = self
            .next_lease_epoch
            .checked_add(1)
            .ok_or(GateError::InvalidIdentity)?;
        let context = GateContext {
            handle,
            target,
            lease: LeaseIdentity {
                request_id,
                lease_id,
                lease_epoch: self.next_lease_epoch,
                peer_session_epoch,
                expires_at_ms,
            },
        };
        self.state = BundleGateState::Preparing(context.clone());
        Ok(context)
    }

    pub(crate) fn arm_grant(
        &mut self,
        context: &GateContext,
        request_epoch: u64,
        grant_epoch: u64,
        lease_expires_at_ms: u64,
        grant_expires_at_ms: u64,
        peer_bundle_ready: bool,
        peer_session_epoch: u64,
        now_ms: u64,
    ) -> Result<(GateContext, GrantIdentity), GateError> {
        let BundleGateState::Preparing(current) = &self.state else {
            return Err(GateError::InvalidState);
        };
        if current != context {
            return Err(GateError::StaleIdentity);
        }
        if !peer_bundle_ready || current.lease.peer_session_epoch != peer_session_epoch {
            self.state = BundleGateState::Local;
            return Err(GateError::PeerNotReady);
        }
        if current.lease.expires_at_ms <= now_ms
            || lease_expires_at_ms <= now_ms
            || grant_expires_at_ms <= now_ms
        {
            self.state = BundleGateState::Local;
            return Err(GateError::Expired);
        }
        if request_epoch == 0 || grant_epoch == 0 {
            return Err(GateError::InvalidIdentity);
        }

        let grant = GrantIdentity {
            request_epoch,
            grant_epoch,
            expires_at_ms: grant_expires_at_ms,
        };
        let mut context = current.clone();
        context.lease.expires_at_ms = context.lease.expires_at_ms.min(lease_expires_at_ms);
        self.state = BundleGateState::GrantArmed {
            context: context.clone(),
            grant: grant.clone(),
        };
        Ok((context, grant))
    }

    pub(crate) fn commit(
        &mut self,
        handle: ClientHandle,
        lease_epoch: u64,
        peer_bundle_ready: bool,
        peer_session_epoch: u64,
        now_ms: u64,
    ) -> Result<(GateContext, GrantIdentity), GateError> {
        let BundleGateState::GrantArmed { context, grant } = &self.state else {
            return Err(GateError::InvalidState);
        };
        if context.handle != handle || context.lease.lease_epoch != lease_epoch {
            return Err(GateError::StaleIdentity);
        }
        if !peer_bundle_ready || context.lease.peer_session_epoch != peer_session_epoch {
            self.state = BundleGateState::Local;
            return Err(GateError::PeerNotReady);
        }
        if context.lease.expires_at_ms <= now_ms || grant.expires_at_ms <= now_ms {
            self.state = BundleGateState::Local;
            return Err(GateError::Expired);
        }

        let context = context.clone();
        let grant = grant.clone();
        self.state = BundleGateState::RemoteOwned {
            context: context.clone(),
            grant: grant.clone(),
            renewed_until_ms: context.lease.expires_at_ms.min(grant.expires_at_ms),
        };
        Ok((context, grant))
    }

    pub(crate) fn renew(
        &mut self,
        request_id: &str,
        renewed_until_ms: u64,
        peer_bundle_ready: bool,
        peer_session_epoch: u64,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let BundleGateState::RemoteOwned {
            context,
            renewed_until_ms: current_renewal,
            ..
        } = &mut self.state
        else {
            return Err(GateError::InvalidState);
        };
        if context.lease.request_id != request_id {
            return Err(GateError::StaleIdentity);
        }
        if !peer_bundle_ready || context.lease.peer_session_epoch != peer_session_epoch {
            self.state = BundleGateState::Local;
            return Err(GateError::PeerNotReady);
        }
        if context.lease.expires_at_ms <= now_ms || renewed_until_ms <= now_ms {
            self.state = BundleGateState::Local;
            return Err(GateError::Expired);
        }
        context.lease.expires_at_ms = renewed_until_ms;
        *current_renewal = renewed_until_ms;
        Ok(())
    }

    pub(crate) fn expire(&mut self, now_ms: u64) -> Option<GateContext> {
        let expired = match &self.state {
            BundleGateState::Local => false,
            BundleGateState::Preparing(context) => context.lease.expires_at_ms <= now_ms,
            BundleGateState::GrantArmed { context, grant } => {
                context.lease.expires_at_ms <= now_ms || grant.expires_at_ms <= now_ms
            }
            BundleGateState::RemoteOwned {
                context,
                renewed_until_ms,
                ..
            } => context.lease.expires_at_ms <= now_ms || *renewed_until_ms <= now_ms,
        };
        expired.then(|| self.invalidate()).flatten()
    }

    pub(crate) fn invalidate(&mut self) -> Option<GateContext> {
        let previous = std::mem::take(&mut self.state);
        match previous {
            BundleGateState::Local => None,
            BundleGateState::Preparing(context)
            | BundleGateState::GrantArmed { context, .. }
            | BundleGateState::RemoteOwned { context, .. } => Some(context),
        }
    }

    pub(crate) fn deadline_ms(&self) -> Option<u64> {
        match &self.state {
            BundleGateState::Local => None,
            BundleGateState::Preparing(context) => Some(context.lease.expires_at_ms),
            BundleGateState::GrantArmed { context, grant } => {
                Some(context.lease.expires_at_ms.min(grant.expires_at_ms))
            }
            BundleGateState::RemoteOwned {
                context,
                renewed_until_ms,
                ..
            } => Some(context.lease.expires_at_ms.min(*renewed_until_ms)),
        }
    }
}

pub(crate) trait CaptureReleaser {
    async fn release(&self) -> bool;
}

pub(crate) trait SwitchGateway: Clone + 'static {
    fn server_host(&self) -> SwitchHost;
    fn local_host(&self) -> SwitchHost;
    fn lease_ttl_ms(&self) -> u64;
    fn edge_double_tap_timeout(&self) -> Duration;
    fn renew_interval(&self) -> Duration;
    fn now_ms(&self) -> u64;

    async fn confirm_local_capture<R: CaptureReleaser>(
        &self,
        release: &R,
        force: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError>;

    async fn prepare_with_local_capture<R: CaptureReleaser>(
        &self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        release: &R,
        force_capture_release: bool,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError> {
        self.confirm_local_capture(release, force_capture_release, cancellation)
            .await?;
        self.prepare(context, readiness, cancellation).await
    }

    async fn prepare(
        &self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError>;

    async fn commit(
        &self,
        context: &GateContext,
        grant: &GrantIdentity,
        cancellation: &CancellationToken,
    ) -> Result<u64, SwitchClientError>;

    async fn renew(
        &self,
        context: &GateContext,
        cancellation: &CancellationToken,
    ) -> Result<u64, SwitchClientError>;

    async fn cancel(
        &self,
        context: &GateContext,
        reason: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError>;

    async fn cleanup<R: CaptureReleaser>(
        &self,
        context: &GateContext,
        readiness: Option<PeerBundleReadiness>,
        reason: &str,
        release: &R,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let readiness_result = if let Some(readiness) = readiness {
            self.publish_readiness(context.target, readiness, cancellation)
                .await
        } else {
            Ok(())
        };
        let cancel_result = self.cancel(context, reason, cancellation).await;
        let native_result = self
            .confirm_local_capture(release, true, cancellation)
            .await;
        native_result.and(cancel_result).and(readiness_result)
    }

    async fn publish_readiness(
        &self,
        host: SwitchHost,
        readiness: PeerBundleReadiness,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError>;

    async fn arm_manual_recovery(
        &self,
        target: SwitchHost,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError>;
}

#[derive(Clone)]
pub struct SwitchController {
    config: SwitchControllerConfig,
    http: Client,
    started_at: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PeerBundleReadiness {
    pub(crate) online: bool,
    pub(crate) keyboard_ready: bool,
    pub(crate) pointer_ready: bool,
    pub(crate) session_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerTransportDecision {
    Stable,
    Suspect,
    Recovered,
    BackendLost,
    SessionChanged,
    TransportExpired,
}

#[derive(Clone, Debug)]
struct PendingPeerTransportRecovery {
    context: GateContext,
    expires_at: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct PeerTransportRecovery {
    pending: Option<PendingPeerTransportRecovery>,
}

impl PeerTransportRecovery {
    pub(crate) fn observe(
        &mut self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        now: Instant,
        grace: Duration,
    ) -> PeerTransportDecision {
        if readiness.online && readiness.session_epoch != 0 {
            let pending_deadline = self
                .pending
                .as_ref()
                .filter(|pending| pending.context.same_identity(context))
                .map(|pending| pending.expires_at);
            if readiness.session_epoch != context.lease.peer_session_epoch {
                self.pending = None;
                return PeerTransportDecision::SessionChanged;
            }
            if !readiness.keyboard_ready || !readiness.pointer_ready {
                self.pending = None;
                return PeerTransportDecision::BackendLost;
            }
            if pending_deadline.is_some_and(|deadline| deadline <= now) {
                self.pending = None;
                return PeerTransportDecision::TransportExpired;
            }
            let recovered = pending_deadline.is_some();
            self.pending = None;
            return if recovered {
                PeerTransportDecision::Recovered
            } else {
                PeerTransportDecision::Stable
            };
        }

        if let Some(pending) = self
            .pending
            .as_ref()
            .filter(|pending| pending.context.same_identity(context))
        {
            if pending.expires_at <= now {
                self.pending = None;
                return PeerTransportDecision::TransportExpired;
            }
            return PeerTransportDecision::Suspect;
        }

        let Some(expires_at) = now
            .checked_add(grace)
            .filter(|expires_at| *expires_at > now)
        else {
            self.pending = None;
            return PeerTransportDecision::TransportExpired;
        };
        self.pending = Some(PendingPeerTransportRecovery {
            context: context.clone(),
            expires_at,
        });
        PeerTransportDecision::Suspect
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.expires_at)
    }

    pub(crate) fn is_pending_for(&self, context: &GateContext) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.context.same_identity(context))
    }

    pub(crate) fn expire(&mut self, context: &GateContext, now: Instant) -> PeerTransportDecision {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|pending| pending.context.same_identity(context))
        else {
            self.pending = None;
            return PeerTransportDecision::Stable;
        };
        if pending.expires_at > now {
            return PeerTransportDecision::Suspect;
        }
        self.pending = None;
        PeerTransportDecision::TransportExpired
    }

    pub(crate) fn clear(&mut self) {
        self.pending = None;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparedGrant {
    pub(crate) request_epoch: u64,
    pub(crate) grant_epoch: u64,
    pub(crate) lease_expires_at_ms: u64,
    pub(crate) grant_expires_at_ms: u64,
}

#[derive(Debug, Error)]
pub(crate) enum SwitchClientError {
    #[error("switch request was cancelled")]
    Cancelled,
    #[error("native capture release did not complete")]
    NativeCaptureRelease,
    #[error("switch request deadline expired")]
    Timeout,
    #[error("controller response exceeded the protocol size limit")]
    ResponseTooLarge,
    #[error("controller returned protocol version {0}")]
    ProtocolVersion(u16),
    #[error("controller returned stale or conflicting identity")]
    StaleIdentity,
    #[error("controller denied request: {status}: {reason}")]
    Denied { status: String, reason: String },
    #[error("controller returned HTTP {status}: {code}: {message}")]
    Http {
        status: StatusCode,
        code: String,
        message: String,
    },
    #[error("controller URL cannot accept path segments")]
    InvalidBaseUrl,
    #[error(transparent)]
    Request(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl SwitchClientError {
    pub(crate) fn notification_detail(&self, operation: &str) -> (SwitchFailureReason, String) {
        if let Self::Denied { status, reason } = self {
            return controller_denial_notification(status, reason);
        }

        let code = match self {
            Self::Timeout => SwitchFailureReason::ControllerTimeout,
            Self::StaleIdentity => SwitchFailureReason::ControllerIdentityRace,
            Self::Request(error) if error.is_timeout() => SwitchFailureReason::ControllerTimeout,
            Self::Request(error) if error.is_connect() => {
                SwitchFailureReason::ControllerUnreachable
            }
            Self::Cancelled => SwitchFailureReason::ControllerCancelled,
            Self::NativeCaptureRelease => SwitchFailureReason::NativeCaptureReleaseFailed,
            Self::ResponseTooLarge => SwitchFailureReason::ControllerResponseTooLarge,
            Self::ProtocolVersion(_) => SwitchFailureReason::ControllerProtocolMismatch,
            Self::Denied { .. } => unreachable!("handled above"),
            Self::Http { .. } => SwitchFailureReason::ControllerHttpError,
            Self::InvalidBaseUrl => SwitchFailureReason::ControllerConfigurationInvalid,
            Self::Request(_) => SwitchFailureReason::ControllerRequestFailed,
            Self::Json(_) => SwitchFailureReason::ControllerResponseInvalid,
        };
        (code, format!("{operation}: {self}"))
    }
}

fn controller_denial_notification(status: &str, reason: &str) -> (SwitchFailureReason, String) {
    let code = match reason {
        "target_signal_absent" => SwitchFailureReason::TargetSignalAbsent,
        "target_signal_stale" => SwitchFailureReason::TargetSignalStale,
        "target_signal_not_observed" => SwitchFailureReason::TargetSignalNotObserved,
        "target_input_not_observed" => SwitchFailureReason::TargetInputNotObserved,
        "target_not_fullscreen" => SwitchFailureReason::TargetNotFullscreen,
        "target_verification_timeout" | "observation_timeout" => {
            SwitchFailureReason::TargetVerificationTimeout
        }
        _ => {
            return (
                SwitchFailureReason::ControllerDenied,
                format!("The TV controller ended the request as {status}: {reason}"),
            );
        }
    };
    (code, code.description().to_string())
}

impl SwitchController {
    pub(crate) fn new(config: SwitchControllerConfig) -> Result<Self, SwitchClientError> {
        let http = Client::builder()
            .timeout(Duration::from_millis(config.http_timeout_ms))
            .no_proxy()
            .build()?;
        Ok(Self {
            config,
            http,
            started_at: Instant::now(),
        })
    }

    pub(crate) fn server_host(&self) -> SwitchHost {
        self.config.server_host
    }

    pub(crate) fn local_host(&self) -> SwitchHost {
        self.config.local_host
    }

    pub(crate) fn lease_ttl_ms(&self) -> u64 {
        self.config.lease_ttl_ms
    }

    pub(crate) fn edge_double_tap_timeout(&self) -> Duration {
        Duration::from_millis(self.config.edge_double_tap_ms)
    }

    pub(crate) fn renew_interval(&self) -> Duration {
        Duration::from_millis(self.config.renew_interval_ms)
    }

    pub(crate) fn now_ms(&self) -> u64 {
        self.started_at
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    pub(crate) async fn confirm_local_capture<R: CaptureReleaser>(
        &self,
        release: &R,
        force: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        if self.local_host() != self.server_host() {
            return Ok(());
        }
        let status = if force {
            let (status, ()) = tokio::try_join!(
                self.fetch_local_capture_status(cancellation),
                Self::release_local_capture(release, cancellation),
            )?;
            status
        } else {
            let status = self.fetch_local_capture_status(cancellation).await?;
            if status.local {
                return Ok(());
            }
            Self::release_local_capture(release, cancellation).await?;
            status
        };
        self.report_local_capture_released(&status.fence, cancellation)
            .await
    }

    async fn fetch_local_capture_status(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<NativeCaptureStatus, SwitchClientError> {
        let response = self
            .send(
                self.http
                    .get(self.endpoint(["internal", "capture"])?)
                    .bearer_auth(&self.config.token),
                cancellation,
            )
            .await?;
        let status: ApiEnvelope<NativeCaptureStatus> = self.decode(response, cancellation).await?;
        Ok(status.data)
    }

    async fn release_local_capture<R: CaptureReleaser>(
        release: &R,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let released = tokio::select! {
            _ = cancellation.cancelled() => return Err(SwitchClientError::Cancelled),
            released = release.release() => released,
        };
        if !released {
            return Err(SwitchClientError::NativeCaptureRelease);
        }
        Ok(())
    }

    async fn report_local_capture_released(
        &self,
        fence: &NativeCaptureFence,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let response = self
            .send(
                self.http
                    .post(self.endpoint(["internal", "capture", "released"])?)
                    .bearer_auth(&self.config.token)
                    .json(fence),
                cancellation,
            )
            .await?;
        let confirmed: ApiEnvelope<NativeCaptureStatus> =
            self.decode(response, cancellation).await?;
        if !confirmed.data.local || confirmed.data.fence != *fence {
            return Err(SwitchClientError::StaleIdentity);
        }
        Ok(())
    }

    pub(crate) async fn prepare_with_local_capture<R: CaptureReleaser>(
        &self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        release: &R,
        force_capture_release: bool,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError> {
        let deadline_ms = self
            .now_ms()
            .checked_add(self.config.request_timeout_ms)
            .ok_or(SwitchClientError::Timeout)?;
        tokio::try_join!(
            self.confirm_local_capture(release, force_capture_release, cancellation),
            self.publish_readiness(context.target, readiness, cancellation),
        )?;
        self.enter_and_poll(context, deadline_ms, cancellation)
            .await
    }

    pub(crate) async fn prepare(
        &self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError> {
        let deadline_ms = self
            .now_ms()
            .checked_add(self.config.request_timeout_ms)
            .ok_or(SwitchClientError::Timeout)?;
        self.publish_readiness(context.target, readiness, cancellation)
            .await?;
        self.enter_and_poll(context, deadline_ms, cancellation)
            .await
    }

    async fn enter_and_poll(
        &self,
        context: &GateContext,
        deadline_ms: u64,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError> {
        if self.now_ms() >= deadline_ms {
            return Err(SwitchClientError::Timeout);
        }
        let body = CreateEnterRequest {
            client_id: self.config.local_host.to_string(),
            request_id: context.lease.request_id.clone(),
            lease_id: context.lease.lease_id.clone(),
            lease_epoch: context.lease.lease_epoch,
            peer_session_epoch: context.lease.peer_session_epoch,
            lease_ttl_ms: self.config.lease_ttl_ms,
        };
        let mut result = self
            .request_enter(
                self.http
                    .post(self.endpoint(["enter", &context.target.to_string()])?)
                    .bearer_auth(&self.config.token)
                    .json(&body),
                cancellation,
            )
            .await?;

        let mut polled = false;
        loop {
            self.validate_request(context, &result.envelope.data)?;
            match result.envelope.data.status {
                RemoteRequestStatus::Grant => {
                    let grant = result
                        .envelope
                        .data
                        .grant
                        .as_ref()
                        .ok_or(SwitchClientError::StaleIdentity)?;
                    return Ok(PreparedGrant {
                        request_epoch: result.envelope.data.request_epoch,
                        grant_epoch: grant.grant_epoch,
                        lease_expires_at_ms: local_deadline(
                            result.request_started_ms,
                            result.envelope.server_now_ms,
                            result.envelope.data.lease.expires_at_ms,
                        )?,
                        grant_expires_at_ms: local_deadline(
                            result.request_started_ms,
                            result.envelope.server_now_ms,
                            grant.expires_at_ms,
                        )?,
                    });
                }
                RemoteRequestStatus::Waking | RemoteRequestStatus::Switching => {}
                status => {
                    return Err(SwitchClientError::Denied {
                        status: status.as_str().to_string(),
                        reason: result
                            .envelope
                            .data
                            .reason
                            .clone()
                            .unwrap_or_else(|| "no reason supplied".to_string()),
                    });
                }
            }

            let mut now_ms = self.now_ms();
            if now_ms >= deadline_ms {
                return Err(SwitchClientError::Timeout);
            }
            if polled && result.elapsed_ms < self.config.poll_interval_ms {
                let sleep_ms = self
                    .config
                    .poll_interval_ms
                    .saturating_sub(result.elapsed_ms)
                    .min(deadline_ms.saturating_sub(now_ms));
                if sleep_ms > 0 {
                    tokio::select! {
                        _ = cancellation.cancelled() => return Err(SwitchClientError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                    }
                    now_ms = self.now_ms();
                    if now_ms >= deadline_ms {
                        return Err(SwitchClientError::Timeout);
                    }
                }
            }

            let max_wait_ms = self.config.http_timeout_ms.saturating_mul(3) / 4;
            let wait_ms = max_wait_ms.min(deadline_ms.saturating_sub(now_ms));
            polled = true;
            result = self
                .request_enter(
                    self.http
                        .get(self.endpoint(["enter", "request", &context.lease.request_id])?)
                        .query(&[("wait_ms", wait_ms)])
                        .bearer_auth(&self.config.token),
                    cancellation,
                )
                .await?;
        }
    }

    pub(crate) async fn commit(
        &self,
        context: &GateContext,
        grant: &GrantIdentity,
        cancellation: &CancellationToken,
    ) -> Result<u64, SwitchClientError> {
        let body = CommitRequest {
            request_epoch: grant.request_epoch,
            grant_epoch: grant.grant_epoch,
            lease_id: context.lease.lease_id.clone(),
            lease_epoch: context.lease.lease_epoch,
        };
        let result = self
            .request_enter(
                self.http
                    .post(self.endpoint([
                        "enter",
                        "request",
                        &context.lease.request_id,
                        "commit",
                    ])?)
                    .bearer_auth(&self.config.token)
                    .json(&body),
                cancellation,
            )
            .await?;
        self.validate_request(context, &result.envelope.data)?;
        if result.envelope.data.status != RemoteRequestStatus::Committed {
            return Err(SwitchClientError::Denied {
                status: result.envelope.data.status.as_str().to_string(),
                reason: result
                    .envelope
                    .data
                    .reason
                    .unwrap_or_else(|| "commit was not accepted".to_string()),
            });
        }
        local_deadline(
            result.request_started_ms,
            result.envelope.server_now_ms,
            result.envelope.data.lease.expires_at_ms,
        )
    }

    pub(crate) async fn renew(
        &self,
        context: &GateContext,
        cancellation: &CancellationToken,
    ) -> Result<u64, SwitchClientError> {
        let body = RenewRequest {
            lease_id: context.lease.lease_id.clone(),
            lease_epoch: context.lease.lease_epoch,
            peer_session_epoch: context.lease.peer_session_epoch,
        };
        let request_started_ms = self.now_ms();
        let response = self
            .send(
                self.http
                    .post(self.endpoint([
                        "internal",
                        "enter",
                        "request",
                        &context.lease.request_id,
                        "renew",
                    ])?)
                    .bearer_auth(&self.config.token)
                    .json(&body),
                cancellation,
            )
            .await?;
        let envelope: ApiEnvelope<RenewResponse> = self.decode(response, cancellation).await?;
        if !envelope.data.renewed {
            return Err(SwitchClientError::Denied {
                status: envelope.data.phase,
                reason: "lease renewal was rejected".to_string(),
            });
        }
        local_deadline(
            request_started_ms,
            envelope.server_now_ms,
            envelope
                .data
                .renewed_until_ms
                .ok_or(SwitchClientError::StaleIdentity)?,
        )
    }

    pub(crate) async fn cancel(
        &self,
        context: &GateContext,
        reason: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let response = self
            .send(
                self.http
                    .post(self.endpoint([
                        "internal",
                        "enter",
                        "request",
                        &context.lease.request_id,
                        "cancel",
                    ])?)
                    .bearer_auth(&self.config.token)
                    .json(&CancelRequest { reason }),
                cancellation,
            )
            .await?;
        let _: ApiEnvelope<RemoteEnterRequest> = self.decode(response, cancellation).await?;
        Ok(())
    }

    pub(crate) async fn cleanup<R: CaptureReleaser>(
        &self,
        context: &GateContext,
        readiness: Option<PeerBundleReadiness>,
        reason: &str,
        release: &R,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let should_confirm_local_capture = self.local_host() == self.server_host();

        let readiness_fut = async {
            if let Some(readiness) = readiness {
                self.publish_readiness(context.target, readiness, cancellation)
                    .await
            } else {
                Ok(())
            }
        };
        let cancel_fut = self.cancel(context, reason, cancellation);
        let capture_status_fut = async {
            if should_confirm_local_capture {
                self.fetch_local_capture_status(cancellation)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        };
        let release_fut = async {
            if should_confirm_local_capture {
                Self::release_local_capture(release, cancellation).await
            } else {
                Ok(())
            }
        };

        let (readiness_result, cancel_result, capture_status_result, release_result) =
            tokio::join!(readiness_fut, cancel_fut, capture_status_fut, release_fut);

        let native_result = match (capture_status_result, release_result) {
            (Ok(Some(status)), Ok(())) => {
                self.report_local_capture_released(&status.fence, cancellation)
                    .await
            }
            (Ok(None), Ok(())) => Ok(()),
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err),
        };

        native_result.and(cancel_result).and(readiness_result)
    }

    pub(crate) async fn publish_readiness(
        &self,
        host: SwitchHost,
        readiness: PeerBundleReadiness,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let response = self
            .send(
                self.http
                    .post(self.endpoint(["internal", "readiness", &host.to_string()])?)
                    .bearer_auth(&self.config.token)
                    .json(&ReadinessRequest::from(readiness)),
                cancellation,
            )
            .await?;
        let envelope: ApiEnvelope<ReadinessResponse> = self.decode(response, cancellation).await?;
        if envelope.data.host != host
            || envelope.data.readiness.session_epoch != readiness.session_epoch
            || envelope.data.readiness.online != readiness.online
            || envelope.data.readiness.keyboard_ready != readiness.keyboard_ready
            || envelope.data.readiness.pointer_ready != readiness.pointer_ready
        {
            return Err(SwitchClientError::StaleIdentity);
        }
        Ok(())
    }

    pub(crate) async fn arm_manual_recovery(
        &self,
        target: SwitchHost,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        let response = self
            .send(
                self.http
                    .post(self.endpoint(["internal", "manual-recovery", &target.to_string()])?)
                    .bearer_auth(&self.config.token),
                cancellation,
            )
            .await?;
        let envelope: ApiEnvelope<ManualRecoveryResponse> =
            self.decode(response, cancellation).await?;
        if envelope.data.target != target || !envelope.data.armed {
            return Err(SwitchClientError::StaleIdentity);
        }
        Ok(())
    }

    fn endpoint<const N: usize>(&self, segments: [&str; N]) -> Result<Url, SwitchClientError> {
        let mut url = self.config.url.clone();
        let mut path = url
            .path_segments_mut()
            .map_err(|_| SwitchClientError::InvalidBaseUrl)?;
        path.pop_if_empty();
        path.extend(segments);
        drop(path);
        Ok(url)
    }

    async fn request_enter(
        &self,
        request: reqwest::RequestBuilder,
        cancellation: &CancellationToken,
    ) -> Result<TimedEnvelope<RemoteEnterRequest>, SwitchClientError> {
        let request_started_ms = self.now_ms();
        let response = self.send(request, cancellation).await?;
        let response_received_ms = self.now_ms();
        let elapsed_ms = response_received_ms.saturating_sub(request_started_ms);
        let poll_wait_ms = parse_poll_wait_ms(response.headers()).min(elapsed_ms);
        let envelope = self.decode(response, cancellation).await?;
        Ok(TimedEnvelope {
            envelope,
            request_started_ms: request_started_ms.saturating_add(poll_wait_ms),
            elapsed_ms,
        })
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        cancellation: &CancellationToken,
    ) -> Result<Response, SwitchClientError> {
        tokio::select! {
            _ = cancellation.cancelled() => Err(SwitchClientError::Cancelled),
            response = request.send() => Ok(response?),
        }
    }

    async fn decode<T: DeserializeOwned>(
        &self,
        response: Response,
        cancellation: &CancellationToken,
    ) -> Result<ApiEnvelope<T>, SwitchClientError> {
        let status = response.status();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        loop {
            let next_chunk = tokio::select! {
                _ = cancellation.cancelled() => return Err(SwitchClientError::Cancelled),
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            let chunk = chunk?;
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(SwitchClientError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        if let Ok(envelope) = serde_json::from_slice::<ApiEnvelope<T>>(&body) {
            if envelope.protocol_version != PROTOCOL_VERSION {
                return Err(SwitchClientError::ProtocolVersion(
                    envelope.protocol_version,
                ));
            }
            return Ok(envelope);
        }
        if let Ok(error) = serde_json::from_slice::<ApiError>(&body) {
            if error.protocol_version != PROTOCOL_VERSION {
                return Err(SwitchClientError::ProtocolVersion(error.protocol_version));
            }
            return Err(SwitchClientError::Http {
                status,
                code: error.code,
                message: error.message,
            });
        }
        if !status.is_success() {
            return Err(SwitchClientError::Http {
                status,
                code: "invalid_error_response".to_string(),
                message: "controller returned an unparseable error body".to_string(),
            });
        }
        match serde_json::from_slice::<ApiEnvelope<T>>(&body) {
            Err(error) => Err(error.into()),
            Ok(_) => unreachable!("successful parse returned above"),
        }
    }

    fn validate_request(
        &self,
        context: &GateContext,
        request: &RemoteEnterRequest,
    ) -> Result<(), SwitchClientError> {
        if request.request_id != context.lease.request_id
            || request.target != context.target
            || request.lease.lease_id != context.lease.lease_id
            || request.lease.lease_epoch != context.lease.lease_epoch
            || request.lease.peer_session_epoch != context.lease.peer_session_epoch
            || request.request_epoch == 0
        {
            return Err(SwitchClientError::StaleIdentity);
        }
        Ok(())
    }
}

impl SwitchGateway for SwitchController {
    fn server_host(&self) -> SwitchHost {
        SwitchController::server_host(self)
    }

    fn local_host(&self) -> SwitchHost {
        SwitchController::local_host(self)
    }

    fn lease_ttl_ms(&self) -> u64 {
        SwitchController::lease_ttl_ms(self)
    }

    fn edge_double_tap_timeout(&self) -> Duration {
        SwitchController::edge_double_tap_timeout(self)
    }

    fn renew_interval(&self) -> Duration {
        SwitchController::renew_interval(self)
    }

    fn now_ms(&self) -> u64 {
        SwitchController::now_ms(self)
    }

    async fn confirm_local_capture<R: CaptureReleaser>(
        &self,
        release: &R,
        force: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        SwitchController::confirm_local_capture(self, release, force, cancellation).await
    }

    async fn prepare_with_local_capture<R: CaptureReleaser>(
        &self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        release: &R,
        force_capture_release: bool,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError> {
        SwitchController::prepare_with_local_capture(
            self,
            context,
            readiness,
            release,
            force_capture_release,
            cancellation,
        )
        .await
    }

    async fn prepare(
        &self,
        context: &GateContext,
        readiness: PeerBundleReadiness,
        cancellation: &CancellationToken,
    ) -> Result<PreparedGrant, SwitchClientError> {
        SwitchController::prepare(self, context, readiness, cancellation).await
    }

    async fn commit(
        &self,
        context: &GateContext,
        grant: &GrantIdentity,
        cancellation: &CancellationToken,
    ) -> Result<u64, SwitchClientError> {
        SwitchController::commit(self, context, grant, cancellation).await
    }

    async fn renew(
        &self,
        context: &GateContext,
        cancellation: &CancellationToken,
    ) -> Result<u64, SwitchClientError> {
        SwitchController::renew(self, context, cancellation).await
    }

    async fn cancel(
        &self,
        context: &GateContext,
        reason: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        SwitchController::cancel(self, context, reason, cancellation).await
    }

    async fn cleanup<R: CaptureReleaser>(
        &self,
        context: &GateContext,
        readiness: Option<PeerBundleReadiness>,
        reason: &str,
        release: &R,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        SwitchController::cleanup(self, context, readiness, reason, release, cancellation).await
    }

    async fn publish_readiness(
        &self,
        host: SwitchHost,
        readiness: PeerBundleReadiness,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        SwitchController::publish_readiness(self, host, readiness, cancellation).await
    }

    async fn arm_manual_recovery(
        &self,
        target: SwitchHost,
        cancellation: &CancellationToken,
    ) -> Result<(), SwitchClientError> {
        SwitchController::arm_manual_recovery(self, target, cancellation).await
    }
}

fn parse_poll_wait_ms(headers: &reqwest::header::HeaderMap) -> u64 {
    headers
        .get(POLL_WAIT_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn local_deadline(
    request_started_ms: u64,
    server_now_ms: u64,
    remote_deadline_ms: u64,
) -> Result<u64, SwitchClientError> {
    let remaining_ms = remote_deadline_ms
        .checked_sub(server_now_ms)
        .filter(|remaining| *remaining > 0)
        .ok_or(SwitchClientError::Timeout)?;
    request_started_ms
        .checked_add(remaining_ms)
        .ok_or(SwitchClientError::Timeout)
}

struct TimedEnvelope<T> {
    envelope: ApiEnvelope<T>,
    request_started_ms: u64,
    elapsed_ms: u64,
}

#[derive(Deserialize)]
struct ApiEnvelope<T> {
    protocol_version: u16,
    server_now_ms: u64,
    data: T,
}

#[derive(Deserialize)]
struct ApiError {
    protocol_version: u16,
    code: String,
    message: String,
}

#[derive(Serialize)]
struct CreateEnterRequest {
    client_id: String,
    request_id: String,
    lease_id: String,
    lease_epoch: u64,
    peer_session_epoch: u64,
    lease_ttl_ms: u64,
}

#[derive(Serialize)]
struct CommitRequest {
    request_epoch: u64,
    grant_epoch: u64,
    lease_id: String,
    lease_epoch: u64,
}

#[derive(Serialize)]
struct RenewRequest {
    lease_id: String,
    lease_epoch: u64,
    peer_session_epoch: u64,
}

#[derive(Serialize)]
struct CancelRequest<'a> {
    reason: &'a str,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
struct NativeCaptureFence {
    session_id: String,
    generation: u64,
}

#[derive(Deserialize)]
struct NativeCaptureStatus {
    fence: NativeCaptureFence,
    local: bool,
}

#[derive(Serialize)]
struct ReadinessRequest {
    online: bool,
    keyboard_ready: bool,
    pointer_ready: bool,
    session_epoch: u64,
}

impl From<PeerBundleReadiness> for ReadinessRequest {
    fn from(readiness: PeerBundleReadiness) -> Self {
        Self {
            online: readiness.online,
            keyboard_ready: readiness.keyboard_ready,
            pointer_ready: readiness.pointer_ready,
            session_epoch: readiness.session_epoch,
        }
    }
}

#[derive(Deserialize)]
struct RemoteEnterRequest {
    request_id: String,
    target: SwitchHost,
    request_epoch: u64,
    lease: RemoteLeaseIdentity,
    status: RemoteRequestStatus,
    grant: Option<RemoteGrantIdentity>,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct RemoteLeaseIdentity {
    lease_id: String,
    lease_epoch: u64,
    peer_session_epoch: u64,
    expires_at_ms: u64,
}

#[derive(Deserialize)]
struct RemoteGrantIdentity {
    grant_epoch: u64,
    expires_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum RemoteRequestStatus {
    Waking,
    Switching,
    Grant,
    Committed,
    Denied,
    Cancelled,
    Fallback,
    Expired,
}

impl RemoteRequestStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waking => "waking",
            Self::Switching => "switching",
            Self::Grant => "grant",
            Self::Committed => "committed",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
            Self::Fallback => "fallback",
            Self::Expired => "expired",
        }
    }
}

#[derive(Deserialize)]
struct RenewResponse {
    renewed: bool,
    renewed_until_ms: Option<u64>,
    phase: String,
}

#[derive(Deserialize)]
struct ReadinessResponse {
    host: SwitchHost,
    readiness: RemoteReadiness,
}

#[derive(Deserialize)]
struct ManualRecoveryResponse {
    target: SwitchHost,
    armed: bool,
}

#[derive(Deserialize)]
struct RemoteReadiness {
    online: bool,
    keyboard_ready: bool,
    pointer_ready: bool,
    session_epoch: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_details_distinguish_timeout_and_identity_race() {
        let timeout = SwitchClientError::Timeout.notification_detail("Switch preparation failed");
        assert_eq!(timeout.0, SwitchFailureReason::ControllerTimeout);
        assert!(timeout.1.contains("deadline expired"));

        let stale =
            SwitchClientError::StaleIdentity.notification_detail("Switch preparation failed");
        assert_eq!(stale.0, SwitchFailureReason::ControllerIdentityRace);
        assert!(stale.1.contains("stale or conflicting identity"));
    }

    #[test]
    fn notification_detail_preserves_controller_verification_cause() {
        let denied = SwitchClientError::Denied {
            status: "fallback".to_string(),
            reason: "target_signal_absent".to_string(),
        }
        .notification_detail("TV switch preparation failed");

        assert_eq!(denied.0, SwitchFailureReason::TargetSignalAbsent);
        assert!(denied.1.contains("did not detect an active HDMI signal"));
        assert!(!denied.1.contains("TV switch preparation failed"));
    }

    fn edge_key(handle: ClientHandle, session_epoch: u64) -> EdgeIntentKey {
        EdgeIntentKey {
            handle,
            target: SwitchHost::Right,
            peer_session_epoch: session_epoch,
        }
    }

    #[test]
    fn edge_intent_requires_retreat_before_matching_second_entry() {
        let now = Instant::now();
        let mut gate = EdgeIntentGate::new(Duration::from_millis(500));
        let key = edge_key(4, 22);

        assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Primed);
        assert_eq!(
            gate.candidate(key, now),
            EdgeIntentDecision::AwaitingRetreat
        );
        assert!(gate.retreat(4, now));
        assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Confirmed);
        assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Primed);
    }

    #[test]
    fn stale_or_different_edge_intent_cannot_confirm() {
        let now = Instant::now();
        let mut gate = EdgeIntentGate::new(Duration::from_millis(10));

        assert_eq!(
            gate.candidate(edge_key(4, 22), now),
            EdgeIntentDecision::Primed
        );
        assert!(!gate.retreat(5, now));
        assert!(gate.retreat(4, now));
        assert_eq!(
            gate.candidate(edge_key(4, 23), now),
            EdgeIntentDecision::Primed
        );
        assert!(gate.retreat(4, now));
        assert_eq!(
            gate.candidate(
                edge_key(4, 23),
                now.checked_add(Duration::from_millis(10)).unwrap(),
            ),
            EdgeIntentDecision::Primed
        );
    }

    #[test]
    fn retreat_starts_a_fresh_confirmation_window() {
        let now = Instant::now();
        let valid_for = Duration::from_millis(500);
        let mut gate = EdgeIntentGate::new(valid_for);
        let key = edge_key(4, 22);
        let retreat_at = now.checked_add(Duration::from_millis(499)).unwrap();
        let confirm_at = now.checked_add(Duration::from_millis(998)).unwrap();

        assert_eq!(gate.candidate(key, now), EdgeIntentDecision::Primed);
        assert!(gate.retreat(4, retreat_at));
        assert_eq!(
            gate.candidate(key, confirm_at),
            EdgeIntentDecision::Confirmed
        );
    }

    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn reserve(manager: &mut BundleLeaseManager) -> GateContext {
        manager
            .reserve(
                4,
                SwitchHost::Left,
                "request-1".to_string(),
                "lease-1".to_string(),
                22,
                true,
                100,
                50,
            )
            .unwrap()
    }

    fn readiness(online: bool, keyboard: bool, pointer: bool, session: u64) -> PeerBundleReadiness {
        PeerBundleReadiness {
            online,
            keyboard_ready: keyboard,
            pointer_ready: pointer,
            session_epoch: session,
        }
    }

    #[test]
    fn transient_transport_loss_recovers_the_same_session() {
        let context = reserve(&mut BundleLeaseManager::default());
        let now = Instant::now();
        let grace = Duration::from_secs(5);
        let mut recovery = PeerTransportRecovery::default();

        assert_eq!(
            recovery.observe(&context, readiness(false, false, false, 0), now, grace),
            PeerTransportDecision::Suspect
        );
        assert_eq!(
            recovery.observe(
                &context,
                readiness(true, true, true, 22),
                now.checked_add(Duration::from_secs(1)).unwrap(),
                grace,
            ),
            PeerTransportDecision::Recovered
        );
        assert_eq!(recovery.deadline(), None);
    }

    #[test]
    fn late_same_session_recovery_cannot_extend_confirmation_deadline() {
        let context = reserve(&mut BundleLeaseManager::default());
        let now = Instant::now();
        let grace = Duration::from_secs(5);
        let mut recovery = PeerTransportRecovery::default();

        assert_eq!(
            recovery.observe(&context, readiness(false, false, false, 0), now, grace),
            PeerTransportDecision::Suspect
        );
        assert_eq!(
            recovery.observe(
                &context,
                readiness(true, true, true, 22),
                now.checked_add(grace).unwrap(),
                grace,
            ),
            PeerTransportDecision::TransportExpired
        );
        assert_eq!(recovery.deadline(), None);
    }

    #[test]
    fn repeated_transport_loss_does_not_extend_confirmation_deadline() {
        let context = reserve(&mut BundleLeaseManager::default());
        let now = Instant::now();
        let grace = Duration::from_secs(5);
        let mut recovery = PeerTransportRecovery::default();

        assert_eq!(
            recovery.observe(&context, readiness(false, false, false, 0), now, grace),
            PeerTransportDecision::Suspect
        );
        let deadline = recovery.deadline();
        assert_eq!(
            recovery.observe(
                &context,
                readiness(false, false, false, 0),
                now.checked_add(Duration::from_secs(4)).unwrap(),
                grace,
            ),
            PeerTransportDecision::Suspect
        );
        assert_eq!(recovery.deadline(), deadline);
    }

    #[test]
    fn persistent_transport_loss_expires_after_confirmation_window() {
        let context = reserve(&mut BundleLeaseManager::default());
        let now = Instant::now();
        let grace = Duration::from_secs(5);
        let mut recovery = PeerTransportRecovery::default();

        assert_eq!(
            recovery.observe(&context, readiness(false, false, false, 0), now, grace),
            PeerTransportDecision::Suspect
        );
        assert_eq!(
            recovery.expire(&context, now.checked_add(grace).unwrap()),
            PeerTransportDecision::TransportExpired
        );
        assert_eq!(recovery.deadline(), None);
    }

    #[test]
    fn explicit_backend_loss_fails_without_transport_grace() {
        let context = reserve(&mut BundleLeaseManager::default());
        let mut recovery = PeerTransportRecovery::default();

        assert_eq!(
            recovery.observe(
                &context,
                readiness(true, false, true, 22),
                Instant::now(),
                Duration::from_secs(5),
            ),
            PeerTransportDecision::BackendLost
        );
        assert_eq!(recovery.deadline(), None);
    }

    #[test]
    fn changed_session_cannot_inherit_suspect_lease() {
        let context = reserve(&mut BundleLeaseManager::default());
        let now = Instant::now();
        let grace = Duration::from_secs(5);
        let mut recovery = PeerTransportRecovery::default();

        assert_eq!(
            recovery.observe(&context, readiness(false, false, false, 0), now, grace),
            PeerTransportDecision::Suspect
        );
        assert_eq!(
            recovery.observe(
                &context,
                readiness(true, true, true, 23),
                now.checked_add(Duration::from_secs(1)).unwrap(),
                grace,
            ),
            PeerTransportDecision::SessionChanged
        );
        assert_eq!(recovery.deadline(), None);
    }

    fn arm(manager: &mut BundleLeaseManager, context: &GateContext) -> GrantIdentity {
        manager
            .arm_grant(context, 7, 9, 150, 140, true, 22, 110)
            .unwrap()
            .1
    }

    #[test]
    fn reservation_requires_atomic_peer_bundle() {
        let mut manager = BundleLeaseManager::default();

        let result = manager.reserve(
            4,
            SwitchHost::Left,
            "request-1".to_string(),
            "lease-1".to_string(),
            22,
            false,
            100,
            50,
        );

        assert_eq!(result, Err(GateError::PeerNotReady));
        assert_eq!(manager.state(), &BundleGateState::Local);
    }

    #[test]
    fn one_bundle_reservation_excludes_competing_target() {
        let mut manager = BundleLeaseManager::default();
        reserve(&mut manager);

        let result = manager.reserve(
            5,
            SwitchHost::Right,
            "request-2".to_string(),
            "lease-2".to_string(),
            31,
            true,
            101,
            50,
        );

        assert_eq!(result, Err(GateError::Busy));
    }

    #[test]
    fn stale_grant_cannot_replace_active_preparation() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);
        let mut stale = context.clone();
        stale.lease.request_id = "old-request".to_string();

        assert_eq!(
            manager.arm_grant(&stale, 7, 9, 150, 140, true, 22, 110),
            Err(GateError::StaleIdentity)
        );
        assert_eq!(manager.state(), &BundleGateState::Preparing(context));
    }

    #[test]
    fn readiness_loss_before_grant_returns_local() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);

        assert_eq!(
            manager.arm_grant(&context, 7, 9, 150, 140, false, 22, 110),
            Err(GateError::PeerNotReady)
        );
        assert_eq!(manager.state(), &BundleGateState::Local);
    }

    #[test]
    fn grant_clamps_local_lease_to_daemon_remaining_time() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);

        manager
            .arm_grant(&context, 7, 9, 130, 140, true, 22, 110)
            .unwrap();

        let BundleGateState::GrantArmed { context, .. } = manager.state() else {
            panic!("grant was not armed");
        };
        assert_eq!(context.lease.expires_at_ms, 130);
    }

    #[test]
    fn commit_requires_same_handle_epoch_and_peer_session() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);
        arm(&mut manager, &context);

        assert_eq!(
            manager.commit(5, context.lease.lease_epoch, true, 22, 115),
            Err(GateError::StaleIdentity)
        );
        assert!(matches!(
            manager.state(),
            BundleGateState::GrantArmed { .. }
        ));

        assert_eq!(
            manager.commit(4, context.lease.lease_epoch, true, 23, 115),
            Err(GateError::PeerNotReady)
        );
        assert_eq!(manager.state(), &BundleGateState::Local);
    }

    #[test]
    fn valid_commit_moves_the_whole_bundle_to_remote_owned() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);
        let grant = arm(&mut manager, &context);

        let committed = manager
            .commit(4, context.lease.lease_epoch, true, 22, 115)
            .unwrap();

        assert_eq!(committed, (context.clone(), grant.clone()));
        assert_eq!(
            manager.state(),
            &BundleGateState::RemoteOwned {
                context,
                grant,
                renewed_until_ms: 140,
            }
        );
    }

    #[test]
    fn renewal_requires_matching_active_request_and_peer_session() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);
        arm(&mut manager, &context);
        manager
            .commit(4, context.lease.lease_epoch, true, 22, 115)
            .unwrap();

        assert_eq!(
            manager.renew("old-request", 135, true, 22, 120),
            Err(GateError::StaleIdentity)
        );
        assert!(matches!(
            manager.state(),
            BundleGateState::RemoteOwned { .. }
        ));

        assert_eq!(
            manager.renew("request-1", 135, true, 23, 120),
            Err(GateError::PeerNotReady)
        );
        assert_eq!(manager.state(), &BundleGateState::Local);
    }

    #[test]
    fn valid_renewal_replaces_the_active_lease_deadline() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);
        let grant = arm(&mut manager, &context);
        manager
            .commit(4, context.lease.lease_epoch, true, 22, 115)
            .unwrap();

        manager.renew("request-1", 200, true, 22, 120).unwrap();
        let mut renewed_context = context;
        renewed_context.lease.expires_at_ms = 200;

        assert_eq!(
            manager.state(),
            &BundleGateState::RemoteOwned {
                context: renewed_context,
                grant,
                renewed_until_ms: 200,
            }
        );
    }

    #[test]
    fn expiry_always_invalidates_to_local() {
        let mut manager = BundleLeaseManager::default();
        let context = reserve(&mut manager);
        arm(&mut manager, &context);

        assert_eq!(manager.expire(140), Some(context));
        assert_eq!(manager.state(), &BundleGateState::Local);
    }

    #[test]
    fn remote_deadline_maps_from_request_start_conservatively() {
        assert_eq!(local_deadline(200, 1_000, 1_300).unwrap(), 500);
        assert!(matches!(
            local_deadline(200, 1_300, 1_300),
            Err(SwitchClientError::Timeout)
        ));
    }

    #[test]
    fn parses_versioned_grant_envelope() {
        let envelope: ApiEnvelope<RemoteEnterRequest> = serde_json::from_value(serde_json::json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_now_ms": 1000,
            "data": {
                "request_id": "request-1",
                "target": "left",
                "request_epoch": 7,
                "lease": {
                    "lease_id": "lease-1",
                    "lease_epoch": 3,
                    "peer_session_epoch": 22,
                    "expires_at_ms": 1400
                },
                "status": "grant",
                "grant": {
                    "grant_epoch": 9,
                    "expires_at_ms": 1200
                },
                "reason": null
            }
        }))
        .unwrap();

        assert_eq!(envelope.protocol_version, PROTOCOL_VERSION);
        assert_eq!(envelope.data.target, SwitchHost::Left);
        assert_eq!(envelope.data.grant.unwrap().grant_epoch, 9);
    }

    #[tokio::test]
    async fn native_controller_runs_fenced_request_lifecycle() {
        let responses = vec![
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "server_now_ms": 1_000,
                "data": {
                    "host": "left",
                    "readiness": {
                        "online": true,
                        "keyboard_ready": true,
                        "pointer_ready": true,
                        "session_epoch": 22
                    }
                }
            }),
            enter_envelope("grant", 5_000, Some(4_000)),
            enter_envelope("committed", 6_000, Some(4_000)),
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "server_now_ms": 1_000,
                "data": {
                    "renewed": true,
                    "renewed_until_ms": 7_000,
                    "phase": "remote_owned"
                }
            }),
            enter_envelope("cancelled", 7_000, Some(4_000)),
        ];
        let (base_url, server) = spawn_http_responses(responses).await;
        let controller = SwitchController::new(SwitchControllerConfig {
            url: base_url,
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 1_000,
            request_timeout_ms: 2_000,
            poll_interval_ms: 10,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap();
        let context = GateContext {
            handle: 4,
            target: SwitchHost::Left,
            lease: LeaseIdentity {
                request_id: "request-1".to_string(),
                lease_id: "lease-1".to_string(),
                lease_epoch: 3,
                peer_session_epoch: 22,
                expires_at_ms: 5_000,
            },
        };
        let readiness = PeerBundleReadiness {
            online: true,
            keyboard_ready: true,
            pointer_ready: true,
            session_epoch: 22,
        };
        let cancellation = CancellationToken::new();

        let prepared = controller
            .prepare(&context, readiness, &cancellation)
            .await
            .unwrap();
        assert_eq!(prepared.request_epoch, 7);
        assert_eq!(prepared.grant_epoch, 9);
        let grant = GrantIdentity {
            request_epoch: prepared.request_epoch,
            grant_epoch: prepared.grant_epoch,
            expires_at_ms: prepared.grant_expires_at_ms,
        };
        assert!(
            controller
                .commit(&context, &grant, &cancellation)
                .await
                .is_ok()
        );
        assert!(controller.renew(&context, &cancellation).await.is_ok());
        controller
            .cancel(&context, "test_complete", &cancellation)
            .await
            .unwrap();

        let requests = server.await.unwrap();
        let request_lines: Vec<_> = requests
            .iter()
            .map(|request| request.lines().next().unwrap())
            .collect();
        assert_eq!(
            request_lines,
            [
                "POST /internal/readiness/left HTTP/1.1",
                "POST /enter/left HTTP/1.1",
                "POST /enter/request/request-1/commit HTTP/1.1",
                "POST /internal/enter/request/request-1/renew HTTP/1.1",
                "POST /internal/enter/request/request-1/cancel HTTP/1.1",
            ]
        );
        let create_body: Value = serde_json::from_str(request_body(&requests[1])).unwrap();
        assert_eq!(create_body["request_id"], "request-1");
        assert_eq!(create_body["lease_epoch"], 3);
        assert_eq!(create_body["peer_session_epoch"], 22);
        assert!(requests.iter().all(|request| {
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-token")
        }));
    }

    #[tokio::test]
    async fn manual_recovery_uses_target_scoped_internal_endpoint() {
        let responses = vec![json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_now_ms": 1_000,
            "data": {
                "target": "left",
                "armed": true
            }
        })];
        let (base_url, server) = spawn_http_responses(responses).await;
        let controller = SwitchController::new(SwitchControllerConfig {
            url: base_url,
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 1_000,
            request_timeout_ms: 2_000,
            poll_interval_ms: 10,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap();

        controller
            .arm_manual_recovery(SwitchHost::Left, &CancellationToken::new())
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert_eq!(
            requests[0].lines().next().unwrap(),
            "POST /internal/manual-recovery/left HTTP/1.1"
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer test-token")
        );
    }

    fn enter_envelope(status: &str, lease_expires_at_ms: u64, grant: Option<u64>) -> Value {
        json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_now_ms": 1_000,
            "data": {
                "request_id": "request-1",
                "target": "left",
                "request_epoch": 7,
                "lease": {
                    "lease_id": "lease-1",
                    "lease_epoch": 3,
                    "peer_session_epoch": 22,
                    "expires_at_ms": lease_expires_at_ms
                },
                "status": status,
                "grant": grant.map(|expires_at_ms| json!({
                    "grant_epoch": 9,
                    "expires_at_ms": expires_at_ms
                })),
                "reason": null
            }
        })
    }

    async fn spawn_http_responses(
        responses: Vec<Value>,
    ) -> (Url, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for body in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut stream).await;
                requests.push(request);
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            requests
        });
        (Url::parse(&format!("http://{address}/")).unwrap(), task)
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "connection closed before request completed");
            request.extend_from_slice(&chunk[..read]);
            let Some(headers_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
            else {
                continue;
            };
            let headers_end = headers_end + 4;
            let headers = String::from_utf8_lossy(&request[..headers_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= headers_end + content_length {
                return String::from_utf8(request).unwrap();
            }
        }
    }

    fn request_body(request: &str) -> &str {
        request.split_once("\r\n\r\n").unwrap().1
    }

    fn test_controller(base_url: Url) -> SwitchController {
        SwitchController::new(SwitchControllerConfig {
            url: base_url,
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 2_000,
            request_timeout_ms: 5_000,
            poll_interval_ms: 10,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap()
    }

    fn test_context() -> GateContext {
        GateContext {
            handle: 4,
            target: SwitchHost::Left,
            lease: LeaseIdentity {
                request_id: "request-1".to_string(),
                lease_id: "lease-1".to_string(),
                lease_epoch: 3,
                peer_session_epoch: 22,
                expires_at_ms: 5_000,
            },
        }
    }

    fn test_readiness() -> PeerBundleReadiness {
        PeerBundleReadiness {
            online: true,
            keyboard_ready: true,
            pointer_ready: true,
            session_epoch: 22,
        }
    }

    fn capture_status_envelope(local: bool) -> Value {
        json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_now_ms": 1_000,
            "data": {
                "fence": {
                    "session_id": "session-1",
                    "generation": 1
                },
                "local": local
            }
        })
    }

    fn readiness_envelope() -> Value {
        json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_now_ms": 1_000,
            "data": {
                "host": "left",
                "readiness": {
                    "online": true,
                    "keyboard_ready": true,
                    "pointer_ready": true,
                    "session_epoch": 22
                }
            }
        })
    }

    fn api_error_envelope(code: &str, message: &str) -> Value {
        json!({
            "protocol_version": PROTOCOL_VERSION,
            "code": code,
            "message": message
        })
    }

    async fn spawn_concurrent_mock_server<F, Fut>(
        handler: F,
    ) -> (Url, CancellationToken, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = (u16, Value)> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let handler = std::sync::Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = server_shutdown.cancelled() => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let request = read_http_request(&mut stream).await;
                    let request_line = request.lines().next().unwrap_or_default().to_string();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    let (status_code, body) = handler(method, path).await;
                    let status_text = match status_code {
                        200 => "OK",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 {status_code} {status_text}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (
            Url::parse(&format!("http://{address}/")).unwrap(),
            shutdown,
            task,
        )
    }

    enum FakeCaptureReleaserMode {
        Immediate(bool),
        Controlled(tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<bool>>),
    }

    struct FakeCaptureReleaser {
        mode: FakeCaptureReleaserMode,
        calls: std::sync::atomic::AtomicUsize,
    }

    struct FakeCaptureReleaseControl {
        rx: tokio::sync::mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<bool>>,
    }

    impl FakeCaptureReleaser {
        fn immediate(released: bool) -> Self {
            Self {
                mode: FakeCaptureReleaserMode::Immediate(released),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn controlled() -> (Self, FakeCaptureReleaseControl) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (
                Self {
                    mode: FakeCaptureReleaserMode::Controlled(tx),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                },
                FakeCaptureReleaseControl { rx },
            )
        }

        fn call_count(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl FakeCaptureReleaseControl {
        async fn next_release(&mut self) -> tokio::sync::oneshot::Sender<bool> {
            self.rx
                .recv()
                .await
                .expect("expected fake capture release request")
        }
    }

    impl CaptureReleaser for FakeCaptureReleaser {
        async fn release(&self) -> bool {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.mode {
                FakeCaptureReleaserMode::Immediate(released) => *released,
                FakeCaptureReleaserMode::Controlled(tx) => {
                    let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
                    if tx.send(completion_tx).is_err() {
                        return false;
                    }
                    completion_rx.await.unwrap_or(false)
                }
            }
        }
    }

    #[tokio::test]
    async fn confirm_local_capture_is_noop_on_non_server_host_without_network() {
        let controller = SwitchController::new(SwitchControllerConfig {
            url: Url::parse("http://127.0.0.1:1/").unwrap(),
            token: "test-token".to_string(),
            local_host: SwitchHost::Left,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 100,
            request_timeout_ms: 200,
            poll_interval_ms: 10,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap();
        let release = FakeCaptureReleaser::immediate(false);
        let cancellation = CancellationToken::new();

        controller
            .confirm_local_capture(&release, true, &cancellation)
            .await
            .unwrap();
        assert_eq!(release.call_count(), 0);
    }

    #[tokio::test]
    async fn release_local_capture_reports_failure_and_cancellation_with_fake_releaser() {
        let failing = FakeCaptureReleaser::immediate(false);
        let cancellation = CancellationToken::new();
        let err = SwitchController::release_local_capture(&failing, &cancellation)
            .await
            .unwrap_err();
        assert!(matches!(err, SwitchClientError::NativeCaptureRelease));
        assert_eq!(failing.call_count(), 1);

        let (controlled, mut control) = FakeCaptureReleaser::controlled();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let cancel_driver = async {
            let completion = control.next_release().await;
            trigger.cancel();
            completion
        };
        let (result, _completion) = futures::join!(
            SwitchController::release_local_capture(&controlled, &cancel),
            cancel_driver,
        );
        assert!(matches!(result, Err(SwitchClientError::Cancelled)));
        assert_eq!(controlled.call_count(), 1);
    }

    #[tokio::test]
    async fn prepare_and_cleanup_parallelism_reduces_latency_under_fixed_handler_delay() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let handler_delay = Duration::from_millis(80);
        let capture_local = Arc::new(AtomicBool::new(false));
        let capture_local_handler = capture_local.clone();
        let (base_url, shutdown, server) = spawn_concurrent_mock_server(move |method, path| {
            let capture_local = capture_local_handler.clone();
            async move {
                tokio::time::sleep(handler_delay).await;
                match (method.as_str(), path.as_str()) {
                    ("GET", "/internal/capture") => (
                        200,
                        capture_status_envelope(capture_local.load(Ordering::SeqCst)),
                    ),
                    ("POST", "/internal/capture/released") => (200, capture_status_envelope(true)),
                    ("POST", "/internal/readiness/left") => (200, readiness_envelope()),
                    ("POST", "/enter/left") => (200, enter_envelope("grant", 5_000, Some(4_000))),
                    ("POST", "/internal/enter/request/request-1/cancel") => {
                        (200, enter_envelope("cancelled", 5_000, Some(4_000)))
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        })
        .await;

        let controller = test_controller(base_url);
        let context = test_context();
        let readiness = test_readiness();
        let release = FakeCaptureReleaser::immediate(true);
        let cancellation = CancellationToken::new();

        // Warm up the loopback HTTP client and Tokio runtime before timing.
        controller
            .publish_readiness(context.target, readiness, &cancellation)
            .await
            .unwrap();

        // Baseline: 4 serial calls for prepare (confirm_local_capture -> prepare).
        capture_local.store(false, Ordering::SeqCst);
        let baseline_prepare_start = Instant::now();
        controller
            .confirm_local_capture(&release, true, &cancellation)
            .await
            .unwrap();
        controller
            .prepare(&context, readiness, &cancellation)
            .await
            .unwrap();
        let baseline_prepare = baseline_prepare_start.elapsed();

        // Patched prepare when POST /internal/capture/released runs (3 stages).
        capture_local.store(false, Ordering::SeqCst);
        let patched_prepare_release_start = Instant::now();
        controller
            .prepare_with_local_capture(&context, readiness, &release, true, &cancellation)
            .await
            .unwrap();
        let patched_prepare_with_release = patched_prepare_release_start.elapsed();

        // Patched prepare when local capture is already confirmed (2 stages).
        capture_local.store(true, Ordering::SeqCst);
        let patched_prepare_local_start = Instant::now();
        controller
            .prepare_with_local_capture(&context, readiness, &release, false, &cancellation)
            .await
            .unwrap();
        let patched_prepare_local_true = patched_prepare_local_start.elapsed();

        // Baseline: 4 serial calls for cleanup (publish_readiness -> cancel -> confirm_local_capture).
        capture_local.store(false, Ordering::SeqCst);
        let baseline_cleanup_start = Instant::now();
        controller
            .publish_readiness(context.target, readiness, &cancellation)
            .await
            .unwrap();
        controller
            .cancel(&context, "test_cleanup", &cancellation)
            .await
            .unwrap();
        controller
            .confirm_local_capture(&release, true, &cancellation)
            .await
            .unwrap();
        let baseline_cleanup = baseline_cleanup_start.elapsed();

        // Patched cleanup (2 concurrent stages).
        capture_local.store(false, Ordering::SeqCst);
        let patched_cleanup_start = Instant::now();
        controller
            .cleanup(
                &context,
                Some(readiness),
                "test_cleanup",
                &release,
                &cancellation,
            )
            .await
            .unwrap();
        let patched_cleanup = patched_cleanup_start.elapsed();

        eprintln!(
            "switch latency benchmark ({handler_delay:?}/handler): baseline_prepare={baseline_prepare:?}, \
             patched_prepare_with_release={patched_prepare_with_release:?}, \
             patched_prepare_local_true={patched_prepare_local_true:?}, \
             baseline_cleanup={baseline_cleanup:?}, patched_cleanup={patched_cleanup:?}"
        );

        let expected_serial_floor = handler_delay * 4;
        assert!(
            baseline_prepare >= expected_serial_floor,
            "expected baseline prepare >= {expected_serial_floor:?}, got {baseline_prepare:?}"
        );
        // Compare against the measured serial baseline so OS timer quantization
        // (e.g., 15.6ms clock ticks on Windows) cancels out across both sides.
        assert!(
            patched_prepare_with_release.as_millis() * 100 <= baseline_prepare.as_millis() * 88,
            "expected patched prepare (3 stages) <= 88% of 4-stage baseline: baseline={baseline_prepare:?}, patched={patched_prepare_with_release:?}"
        );
        assert!(
            patched_prepare_local_true.as_millis() * 100 <= baseline_prepare.as_millis() * 65,
            "expected patched prepare (2 stages) <= 65% of 4-stage baseline: baseline={baseline_prepare:?}, patched={patched_prepare_local_true:?}"
        );

        assert!(
            baseline_cleanup >= expected_serial_floor,
            "expected baseline cleanup >= {expected_serial_floor:?}, got {baseline_cleanup:?}"
        );
        assert!(
            patched_cleanup.as_millis() * 100 <= baseline_cleanup.as_millis() * 65,
            "expected patched cleanup (2 stages) <= 65% of 4-stage baseline: baseline={baseline_cleanup:?}, patched={patched_cleanup:?}"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn prepare_overlaps_capture_status_release_and_readiness() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::sync::Barrier;

        let stage1_barrier = Arc::new(Barrier::new(3));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let barrier_handler = stage1_barrier.clone();
        let in_flight_handler = in_flight.clone();
        let max_in_flight_handler = max_in_flight.clone();

        let (base_url, shutdown, server) = spawn_concurrent_mock_server(move |method, path| {
            let barrier = barrier_handler.clone();
            let in_flight = in_flight_handler.clone();
            let max_in_flight = max_in_flight_handler.clone();
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(current, Ordering::SeqCst);
                let result = match (method.as_str(), path.as_str()) {
                    ("GET", "/internal/capture") => {
                        tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                            .await
                            .expect("GET /internal/capture did not overlap with readiness and release");
                        (200, capture_status_envelope(false))
                    }
                    ("POST", "/internal/readiness/left") => {
                        tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                            .await
                            .expect("POST /internal/readiness did not overlap with capture status and release");
                        (200, readiness_envelope())
                    }
                    ("POST", "/internal/capture/released") => (200, capture_status_envelope(true)),
                    ("POST", "/enter/left") => (200, enter_envelope("grant", 5_000, Some(4_000))),
                    other => panic!("unexpected request: {other:?}"),
                };
                in_flight.fetch_sub(1, Ordering::SeqCst);
                result
            }
        })
        .await;

        let controller = test_controller(base_url);
        let context = test_context();
        let readiness = test_readiness();
        let (release, mut release_control) = FakeCaptureReleaser::controlled();
        let cancellation = CancellationToken::new();

        let release_driver = async {
            let completion = release_control.next_release().await;
            tokio::time::timeout(Duration::from_secs(2), stage1_barrier.wait())
                .await
                .expect(
                    "release.release() did not overlap with GET /internal/capture and readiness",
                );
            completion.send(true).unwrap();
        };

        let (prepared, ()) = futures::join!(
            controller.prepare_with_local_capture(
                &context,
                readiness,
                &release,
                true,
                &cancellation,
            ),
            release_driver,
        );
        prepared.unwrap();
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 2,
            "expected at least 2 concurrent HTTP requests during prepare"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn cleanup_overlaps_readiness_cancel_capture_status_and_release() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::sync::Barrier;

        let stage1_barrier = Arc::new(Barrier::new(4));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let barrier_handler = stage1_barrier.clone();
        let in_flight_handler = in_flight.clone();
        let max_in_flight_handler = max_in_flight.clone();

        let (base_url, shutdown, server) = spawn_concurrent_mock_server(move |method, path| {
            let barrier = barrier_handler.clone();
            let in_flight = in_flight_handler.clone();
            let max_in_flight = max_in_flight_handler.clone();
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(current, Ordering::SeqCst);
                let result = match (method.as_str(), path.as_str()) {
                    ("POST", "/internal/readiness/left") => {
                        tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                            .await
                            .expect("publish_readiness did not overlap in cleanup stage 1");
                        (200, readiness_envelope())
                    }
                    ("POST", "/internal/enter/request/request-1/cancel") => {
                        tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                            .await
                            .expect("cancel did not overlap in cleanup stage 1");
                        (200, enter_envelope("cancelled", 5_000, Some(4_000)))
                    }
                    ("GET", "/internal/capture") => {
                        tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                            .await
                            .expect("GET /internal/capture did not overlap in cleanup stage 1");
                        (200, capture_status_envelope(false))
                    }
                    ("POST", "/internal/capture/released") => (200, capture_status_envelope(true)),
                    other => panic!("unexpected request: {other:?}"),
                };
                in_flight.fetch_sub(1, Ordering::SeqCst);
                result
            }
        })
        .await;

        let controller = test_controller(base_url);
        let context = test_context();
        let readiness = test_readiness();
        let (release, mut release_control) = FakeCaptureReleaser::controlled();
        let cancellation = CancellationToken::new();

        let release_driver = async {
            let completion = release_control.next_release().await;
            tokio::time::timeout(Duration::from_secs(2), stage1_barrier.wait())
                .await
                .expect("release.release() did not overlap in cleanup stage 1");
            completion.send(true).unwrap();
        };

        let (cleanup_res, ()) = futures::join!(
            controller.cleanup(
                &context,
                Some(readiness),
                "test_cleanup",
                &release,
                &cancellation,
            ),
            release_driver,
        );
        cleanup_res.unwrap();
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 3,
            "expected at least 3 concurrent HTTP requests during cleanup stage 1"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn prepare_orders_enter_strictly_after_capture_released_and_readiness() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        // Test both skew directions: slow readiness vs slow capture confirmation.
        for (readiness_delay_ms, capture_delay_ms) in [(60, 0), (0, 30)] {
            let readiness_finished = Arc::new(AtomicBool::new(false));
            let capture_released_finished = Arc::new(AtomicBool::new(false));
            let enter_saw_prerequisites = Arc::new(AtomicBool::new(false));

            let readiness_flag = readiness_finished.clone();
            let capture_flag = capture_released_finished.clone();
            let enter_flag = enter_saw_prerequisites.clone();

            let (base_url, shutdown, server) = spawn_concurrent_mock_server(move |method, path| {
                let readiness_flag = readiness_flag.clone();
                let capture_flag = capture_flag.clone();
                let enter_flag = enter_flag.clone();
                async move {
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/internal/capture") => {
                            if capture_delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(capture_delay_ms)).await;
                            }
                            (200, capture_status_envelope(false))
                        }
                        ("POST", "/internal/capture/released") => {
                            if capture_delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(capture_delay_ms)).await;
                            }
                            capture_flag.store(true, Ordering::SeqCst);
                            (200, capture_status_envelope(true))
                        }
                        ("POST", "/internal/readiness/left") => {
                            if readiness_delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(readiness_delay_ms)).await;
                            }
                            readiness_flag.store(true, Ordering::SeqCst);
                            (200, readiness_envelope())
                        }
                        ("POST", "/enter/left") => {
                            let both_done = capture_flag.load(Ordering::SeqCst)
                                && readiness_flag.load(Ordering::SeqCst);
                            enter_flag.store(both_done, Ordering::SeqCst);
                            (200, enter_envelope("grant", 5_000, Some(4_000)))
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                }
            })
            .await;

            let controller = test_controller(base_url);
            let context = test_context();
            let readiness = test_readiness();
            let release = FakeCaptureReleaser::immediate(true);

            controller
                .prepare_with_local_capture(
                    &context,
                    readiness,
                    &release,
                    true,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();

            assert!(
                enter_saw_prerequisites.load(Ordering::SeqCst),
                "POST /enter arrived before capture/released and readiness finished (skew={readiness_delay_ms}/{capture_delay_ms})"
            );

            shutdown.cancel();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn cleanup_orders_capture_released_strictly_after_cancel() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let cancel_finished = Arc::new(AtomicBool::new(false));
        let released_saw_cancel = Arc::new(AtomicBool::new(false));

        let cancel_flag = cancel_finished.clone();
        let released_flag = released_saw_cancel.clone();

        let (base_url, shutdown, server) = spawn_concurrent_mock_server(move |method, path| {
            let cancel_flag = cancel_flag.clone();
            let released_flag = released_flag.clone();
            async move {
                match (method.as_str(), path.as_str()) {
                    ("POST", "/internal/readiness/left") => (200, readiness_envelope()),
                    ("GET", "/internal/capture") => (200, capture_status_envelope(false)),
                    ("POST", "/internal/enter/request/request-1/cancel") => {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        cancel_flag.store(true, Ordering::SeqCst);
                        (200, enter_envelope("cancelled", 5_000, Some(4_000)))
                    }
                    ("POST", "/internal/capture/released") => {
                        released_flag.store(cancel_flag.load(Ordering::SeqCst), Ordering::SeqCst);
                        (200, capture_status_envelope(true))
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        })
        .await;

        let controller = test_controller(base_url);
        let context = test_context();
        let readiness = test_readiness();
        let release = FakeCaptureReleaser::immediate(true);

        controller
            .cleanup(
                &context,
                Some(readiness),
                "test_cleanup",
                &release,
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(
            released_saw_cancel.load(Ordering::SeqCst),
            "POST /internal/capture/released arrived before cancel finished"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn cancellation_aborts_in_flight_prepare_and_cleanup_immediately() {
        let (base_url, shutdown, server) = spawn_concurrent_mock_server(|_method, _path| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            (200, capture_status_envelope(true))
        })
        .await;

        let controller = test_controller(base_url);
        let context = test_context();
        let readiness = test_readiness();
        let release = FakeCaptureReleaser::immediate(true);

        // Cancel during prepare.
        let cancel_prepare = CancellationToken::new();
        let trigger_prepare = cancel_prepare.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_prepare.cancel();
        });
        let start = Instant::now();
        let err = controller
            .prepare_with_local_capture(&context, readiness, &release, true, &cancel_prepare)
            .await
            .unwrap_err();
        assert!(matches!(err, SwitchClientError::Cancelled));
        assert!(start.elapsed() < Duration::from_millis(500));

        // Cancel during cleanup.
        let cancel_cleanup = CancellationToken::new();
        let trigger_cleanup = cancel_cleanup.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger_cleanup.cancel();
        });
        let start = Instant::now();
        let err = controller
            .cleanup(
                &context,
                Some(readiness),
                "test_cancel",
                &release,
                &cancel_cleanup,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SwitchClientError::Cancelled));
        assert!(start.elapsed() < Duration::from_millis(500));

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn cleanup_preserves_error_priority_native_over_cancel_over_readiness() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let fail_cancel = Arc::new(AtomicBool::new(true));
        let fail_readiness = Arc::new(AtomicBool::new(true));

        let fail_cancel_handler = fail_cancel.clone();
        let fail_readiness_handler = fail_readiness.clone();

        let (base_url, shutdown, server) = spawn_concurrent_mock_server(move |method, path| {
            let fail_cancel = fail_cancel_handler.clone();
            let fail_readiness = fail_readiness_handler.clone();
            async move {
                match (method.as_str(), path.as_str()) {
                    ("POST", "/internal/readiness/left") => {
                        if fail_readiness.load(Ordering::SeqCst) {
                            (500, api_error_envelope("readiness_failed", "readiness err"))
                        } else {
                            (200, readiness_envelope())
                        }
                    }
                    ("POST", "/internal/enter/request/request-1/cancel") => {
                        if fail_cancel.load(Ordering::SeqCst) {
                            (500, api_error_envelope("cancel_failed", "cancel err"))
                        } else {
                            (200, enter_envelope("cancelled", 5_000, Some(4_000)))
                        }
                    }
                    ("GET", "/internal/capture") => (200, capture_status_envelope(false)),
                    ("POST", "/internal/capture/released") => (200, capture_status_envelope(true)),
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        })
        .await;

        let controller = test_controller(base_url);
        let context = test_context();
        let readiness = test_readiness();
        let cancellation = CancellationToken::new();

        // 1. Native error wins over cancel and readiness errors.
        let failing_release = FakeCaptureReleaser::immediate(false);
        let err = controller
            .cleanup(
                &context,
                Some(readiness),
                "test_priority",
                &failing_release,
                &cancellation,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SwitchClientError::NativeCaptureRelease));

        // 2. Cancel error wins over readiness error when native succeeds.
        let ok_release = FakeCaptureReleaser::immediate(true);
        let err = controller
            .cleanup(
                &context,
                Some(readiness),
                "test_priority",
                &ok_release,
                &cancellation,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SwitchClientError::Http { ref code, .. } if code == "cancel_failed"
        ));

        // 3. Readiness error is reported when native and cancel succeed.
        fail_cancel.store(false, Ordering::SeqCst);
        let err = controller
            .cleanup(
                &context,
                Some(readiness),
                "test_priority",
                &ok_release,
                &cancellation,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SwitchClientError::Http { ref code, .. } if code == "readiness_failed"
        ));

        shutdown.cancel();
        let _ = server.await;
    }

    async fn spawn_mock_http_server_with_headers<F, Fut>(
        handler: F,
    ) -> (Url, CancellationToken, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = (u16, Vec<(&'static str, String)>, Value)>
            + Send
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let handler = std::sync::Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = server_shutdown.cancelled() => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let request = read_http_request(&mut stream).await;
                    let request_line = request.lines().next().unwrap_or_default().to_string();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let (status_code, extra_headers, body) = handler(method, target).await;
                    let status_text = match status_code {
                        200 => "OK",
                        202 => "Accepted",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let body = body.to_string();
                    let mut response = format!(
                        "HTTP/1.1 {status_code} {status_text}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                        body.len()
                    );
                    for (name, value) in extra_headers {
                        response.push_str(&format!("{name}: {value}\r\n"));
                    }
                    response.push_str("\r\n");
                    response.push_str(&body);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (
            Url::parse(&format!("http://{address}/")).unwrap(),
            shutdown,
            task,
        )
    }

    fn parse_wait_ms_query(target: &str) -> Option<u64> {
        let (_, query) = target.split_once('?')?;
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "wait_ms").then(|| value.parse::<u64>().ok())?
        })
    }

    fn enter_envelope_at(
        server_now_ms: u64,
        status: &str,
        lease_expires_at_ms: u64,
        grant: Option<u64>,
    ) -> Value {
        json!({
            "protocol_version": PROTOCOL_VERSION,
            "server_now_ms": server_now_ms,
            "data": {
                "request_id": "request-1",
                "target": "left",
                "request_epoch": 7,
                "lease": {
                    "lease_id": "lease-1",
                    "lease_epoch": 3,
                    "peer_session_epoch": 22,
                    "expires_at_ms": lease_expires_at_ms
                },
                "status": status,
                "grant": grant.map(|expires_at_ms| json!({
                    "grant_epoch": 9,
                    "expires_at_ms": expires_at_ms
                })),
                "reason": null
            }
        })
    }

    #[tokio::test]
    async fn enter_and_poll_completes_with_single_long_poll_get() {
        use std::sync::{
            Arc,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        };

        let get_count = Arc::new(AtomicUsize::new(0));
        let seen_wait_ms = Arc::new(AtomicU64::new(0));
        let get_count_handler = get_count.clone();
        let seen_wait_ms_handler = seen_wait_ms.clone();

        let (base_url, shutdown, server) =
            spawn_mock_http_server_with_headers(move |method, target| {
                let get_count = get_count_handler.clone();
                let seen_wait_ms = seen_wait_ms_handler.clone();
                async move {
                    match (
                        method.as_str(),
                        target.split('?').next().unwrap_or_default(),
                    ) {
                        ("POST", "/internal/readiness/left") => (200, vec![], readiness_envelope()),
                        ("POST", "/enter/left") => {
                            (202, vec![], enter_envelope("switching", 5_000, None))
                        }
                        ("GET", "/enter/request/request-1") => {
                            get_count.fetch_add(1, Ordering::SeqCst);
                            let wait_ms = parse_wait_ms_query(&target).unwrap_or(0);
                            seen_wait_ms.store(wait_ms, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            (
                                200,
                                vec![(POLL_WAIT_HEADER, "40".to_string())],
                                enter_envelope("grant", 5_000, Some(4_000)),
                            )
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                }
            })
            .await;

        let controller = SwitchController::new(SwitchControllerConfig {
            url: base_url,
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 1_000,
            request_timeout_ms: 3_000,
            poll_interval_ms: 250,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap();

        let start = Instant::now();
        let prepared = controller
            .prepare(&test_context(), test_readiness(), &CancellationToken::new())
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(prepared.grant_epoch, 9);
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        let wait_ms = seen_wait_ms.load(Ordering::SeqCst);
        assert!(
            (1..=750).contains(&wait_ms),
            "expected wait_ms bounded by http_timeout_ms * 3 / 4 (750), got {wait_ms}"
        );
        assert!(
            elapsed < Duration::from_millis(220),
            "expected no pre-poll poll_interval_ms sleep, took {elapsed:?}"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn enter_and_poll_falls_back_to_poll_interval_against_immediate_202_server() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let get_count = Arc::new(AtomicUsize::new(0));
        let get_count_handler = get_count.clone();

        let (base_url, shutdown, server) =
            spawn_mock_http_server_with_headers(move |method, target| {
                let get_count = get_count_handler.clone();
                async move {
                    match (
                        method.as_str(),
                        target.split('?').next().unwrap_or_default(),
                    ) {
                        ("POST", "/internal/readiness/left") => (200, vec![], readiness_envelope()),
                        ("POST", "/enter/left") => {
                            (202, vec![], enter_envelope("switching", 5_000, None))
                        }
                        ("GET", "/enter/request/request-1") => {
                            let attempt = get_count.fetch_add(1, Ordering::SeqCst) + 1;
                            if attempt < 3 {
                                (202, vec![], enter_envelope("switching", 5_000, None))
                            } else {
                                (200, vec![], enter_envelope("grant", 5_000, Some(4_000)))
                            }
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                }
            })
            .await;

        let controller = SwitchController::new(SwitchControllerConfig {
            url: base_url,
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 1_000,
            request_timeout_ms: 2_000,
            poll_interval_ms: 60,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap();

        let start = Instant::now();
        controller
            .prepare(&test_context(), test_readiness(), &CancellationToken::new())
            .await
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(get_count.load(Ordering::SeqCst), 3);
        assert!(
            elapsed >= Duration::from_millis(100),
            "expected fallback sleep between immediate 202 polls, took {elapsed:?}"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn enter_and_poll_cancellation_aborts_long_poll_immediately() {
        let (base_url, shutdown, server) =
            spawn_mock_http_server_with_headers(move |method, target| async move {
                match (
                    method.as_str(),
                    target.split('?').next().unwrap_or_default(),
                ) {
                    ("POST", "/internal/readiness/left") => (200, vec![], readiness_envelope()),
                    ("POST", "/enter/left") => {
                        (202, vec![], enter_envelope("switching", 5_000, None))
                    }
                    ("GET", "/enter/request/request-1") => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        (200, vec![], enter_envelope("grant", 5_000, Some(4_000)))
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            })
            .await;

        let controller = test_controller(base_url);
        let cancellation = CancellationToken::new();
        let trigger = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            trigger.cancel();
        });

        let start = Instant::now();
        let err = controller
            .prepare(&test_context(), test_readiness(), &cancellation)
            .await
            .unwrap_err();
        assert!(matches!(err, SwitchClientError::Cancelled));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "expected prompt cancellation during long-poll wait"
        );

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn long_poll_adjusts_local_deadline_with_clamped_poll_wait_header() {
        // Case 1: Accurate x-poll-wait-ms keeps a short grant TTL valid after waiting.
        let (base_url, shutdown, server) =
            spawn_mock_http_server_with_headers(move |method, target| async move {
                match (
                    method.as_str(),
                    target.split('?').next().unwrap_or_default(),
                ) {
                    ("POST", "/internal/readiness/left") => (200, vec![], readiness_envelope()),
                    ("POST", "/enter/left") => (
                        202,
                        vec![],
                        enter_envelope_at(2_000, "switching", 5_000, None),
                    ),
                    ("GET", "/enter/request/request-1") => {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        (
                            200,
                            vec![(POLL_WAIT_HEADER, "120".to_string())],
                            enter_envelope_at(2_120, "grant", 5_120, Some(2_370)),
                        )
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            })
            .await;

        let controller = test_controller(base_url);
        let prepared = controller
            .prepare(&test_context(), test_readiness(), &CancellationToken::new())
            .await
            .unwrap();
        let after_ms = controller.now_ms();
        assert!(
            prepared.grant_expires_at_ms > after_ms + 150,
            "expected grant deadline adjusted for 120ms wait: grant_expires_at_ms={}, after_ms={after_ms}",
            prepared.grant_expires_at_ms
        );
        assert!(
            prepared.grant_expires_at_ms <= after_ms + 250,
            "expected conservative grant deadline <= after_ms + 250: grant_expires_at_ms={}, after_ms={after_ms}",
            prepared.grant_expires_at_ms
        );
        shutdown.cancel();
        let _ = server.await;

        // Case 2: Overstated x-poll-wait-ms is clamped to locally measured request duration.
        let (base_url, shutdown, server) =
            spawn_mock_http_server_with_headers(move |method, target| async move {
                match (
                    method.as_str(),
                    target.split('?').next().unwrap_or_default(),
                ) {
                    ("POST", "/internal/readiness/left") => (200, vec![], readiness_envelope()),
                    ("POST", "/enter/left") => (
                        202,
                        vec![],
                        enter_envelope_at(2_000, "switching", 5_000, None),
                    ),
                    ("GET", "/enter/request/request-1") => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        (
                            200,
                            vec![(POLL_WAIT_HEADER, "999999".to_string())],
                            enter_envelope_at(2_020, "grant", 5_020, Some(2_270)),
                        )
                    }
                    other => panic!("unexpected request: {other:?}"),
                }
            })
            .await;

        let controller = test_controller(base_url);
        let prepared = controller
            .prepare(&test_context(), test_readiness(), &CancellationToken::new())
            .await
            .unwrap();
        let after_ms = controller.now_ms();
        assert!(
            prepared.grant_expires_at_ms <= after_ms + 250,
            "expected overstated x-poll-wait-ms to be clamped: grant_expires_at_ms={}, after_ms={after_ms}",
            prepared.grant_expires_at_ms
        );
        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn long_poll_benchmark_reduces_requests_and_latency_vs_fixed_interval_polling() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        let switch_delay = Duration::from_millis(260);
        let poll_interval_ms = 120u64;
        let switch_started_at = Arc::new(Mutex::new(None::<Instant>));
        let get_count = Arc::new(AtomicUsize::new(0));

        let started_handler = switch_started_at.clone();
        let get_count_handler = get_count.clone();

        let (base_url, shutdown, server) =
            spawn_mock_http_server_with_headers(move |method, target| {
                let started = started_handler.clone();
                let get_count = get_count_handler.clone();
                async move {
                    match (
                        method.as_str(),
                        target.split('?').next().unwrap_or_default(),
                    ) {
                        ("POST", "/internal/readiness/left") => (200, vec![], readiness_envelope()),
                        ("POST", "/enter/left") => {
                            *started.lock().unwrap() = Some(Instant::now());
                            (202, vec![], enter_envelope("switching", 5_000, None))
                        }
                        ("GET", "/enter/request/request-1") => {
                            get_count.fetch_add(1, Ordering::SeqCst);
                            let wait_ms = parse_wait_ms_query(&target).unwrap_or(0);
                            let switch_start = started.lock().unwrap().unwrap();
                            let remaining = switch_delay.saturating_sub(switch_start.elapsed());
                            if wait_ms > 0 && !remaining.is_zero() {
                                let wait_for = remaining.min(Duration::from_millis(wait_ms));
                                let wait_start = Instant::now();
                                tokio::time::sleep(wait_for).await;
                                let waited_ms = wait_start.elapsed().as_millis();
                                if switch_start.elapsed() >= switch_delay {
                                    (
                                        200,
                                        vec![(POLL_WAIT_HEADER, waited_ms.to_string())],
                                        enter_envelope("grant", 5_000, Some(4_000)),
                                    )
                                } else {
                                    (
                                        202,
                                        vec![(POLL_WAIT_HEADER, waited_ms.to_string())],
                                        enter_envelope("switching", 5_000, None),
                                    )
                                }
                            } else if switch_start.elapsed() >= switch_delay {
                                (200, vec![], enter_envelope("grant", 5_000, Some(4_000)))
                            } else {
                                (202, vec![], enter_envelope("switching", 5_000, None))
                            }
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                }
            })
            .await;

        let controller = SwitchController::new(SwitchControllerConfig {
            url: base_url,
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 2_000,
            request_timeout_ms: 5_000,
            poll_interval_ms,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        })
        .unwrap();
        let context = test_context();
        let readiness = test_readiness();
        let cancellation = CancellationToken::new();

        // Warm up loopback HTTP client and Tokio runtime.
        controller
            .publish_readiness(context.target, readiness, &cancellation)
            .await
            .unwrap();

        // Baseline: previous fixed-interval polling loop (sleep poll_interval_ms before each GET without wait_ms).
        get_count.store(0, Ordering::SeqCst);
        let baseline_start = Instant::now();
        controller
            .publish_readiness(context.target, readiness, &cancellation)
            .await
            .unwrap();
        let create_body = CreateEnterRequest {
            client_id: controller.config.local_host.to_string(),
            request_id: context.lease.request_id.clone(),
            lease_id: context.lease.lease_id.clone(),
            lease_epoch: context.lease.lease_epoch,
            peer_session_epoch: context.lease.peer_session_epoch,
            lease_ttl_ms: controller.config.lease_ttl_ms,
        };
        let mut baseline_res = controller
            .request_enter(
                controller
                    .http
                    .post(
                        controller
                            .endpoint(["enter", &context.target.to_string()])
                            .unwrap(),
                    )
                    .bearer_auth(&controller.config.token)
                    .json(&create_body),
                &cancellation,
            )
            .await
            .unwrap();
        while matches!(
            baseline_res.envelope.data.status,
            RemoteRequestStatus::Waking | RemoteRequestStatus::Switching
        ) {
            tokio::time::sleep(Duration::from_millis(poll_interval_ms)).await;
            baseline_res = controller
                .request_enter(
                    controller
                        .http
                        .get(
                            controller
                                .endpoint(["enter", "request", &context.lease.request_id])
                                .unwrap(),
                        )
                        .bearer_auth(&controller.config.token),
                    &cancellation,
                )
                .await
                .unwrap();
        }
        let baseline_elapsed = baseline_start.elapsed();
        let baseline_gets = get_count.load(Ordering::SeqCst);

        // Patched: long-polling via controller.prepare.
        get_count.store(0, Ordering::SeqCst);
        let long_poll_start = Instant::now();
        controller
            .prepare(&context, readiness, &cancellation)
            .await
            .unwrap();
        let long_poll_elapsed = long_poll_start.elapsed();
        let long_poll_gets = get_count.load(Ordering::SeqCst);

        eprintln!(
            "enter status long-poll benchmark (switch_delay={switch_delay:?}, poll_interval_ms={poll_interval_ms}): \
             baseline={{gets={baseline_gets}, elapsed={baseline_elapsed:?}}}, \
             long_poll={{gets={long_poll_gets}, elapsed={long_poll_elapsed:?}}}"
        );

        assert_eq!(long_poll_gets, 1);
        assert!(
            baseline_gets >= 3,
            "expected fixed-interval baseline to require >= 3 GETs, got {baseline_gets}"
        );
        assert!(
            long_poll_gets < baseline_gets,
            "expected fewer GET requests with long-polling: long_poll={long_poll_gets}, baseline={baseline_gets}"
        );
        assert!(
            long_poll_elapsed < baseline_elapsed,
            "expected lower completion latency with long-polling: long_poll={long_poll_elapsed:?}, baseline={baseline_elapsed:?}"
        );
        assert!(
            long_poll_elapsed.as_millis() * 100 <= baseline_elapsed.as_millis() * 90,
            "expected long-poll latency <= 90% of fixed-interval baseline: long_poll={long_poll_elapsed:?}, baseline={baseline_elapsed:?}"
        );

        shutdown.cancel();
        let _ = server.await;
    }
}
