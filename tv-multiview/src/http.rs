use crate::{
    coordinator::{CoordinatorError, CoordinatorHandle, CoordinatorQueueSnapshot},
    domain::{
        Host, LeaseIdentity, NativeCaptureFence, PeerReadiness, ProtocolPhase, ProtocolState,
        RequestStatus, SignalObservation, TvMode, WsState,
    },
    observability::{RuntimeMetrics, RuntimeSnapshot},
    protocol::{Event, ProtocolError},
};
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        Path, Query, Request, State,
    },
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, str::FromStr, sync::Arc, time::Duration};
use tokio::sync::watch;

const PROTOCOL_VERSION: u16 = 3;
const AUTHORIZATION: &str = "authorization";
const MAX_POLL_WAIT_MS: u64 = 30_000;
const POLL_WAIT_HEADER: HeaderName = HeaderName::from_static("x-poll-wait-ms");

#[derive(Clone)]
struct AppState {
    coordinator: CoordinatorHandle,
    snapshot_rx: watch::Receiver<Arc<ProtocolState>>,
    controller_token: Arc<str>,
    max_lease_ms: u64,
    runtime_metrics: RuntimeMetrics,
}

struct ApiFailure {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        api_error(self.status, self.code, self.message)
    }
}

pub fn router(
    coordinator: CoordinatorHandle,
    controller_token: String,
    max_lease_ms: u64,
    runtime_metrics: RuntimeMetrics,
) -> Router {
    let snapshot_rx = coordinator.subscribe();
    let state = Arc::new(AppState {
        coordinator,
        snapshot_rx,
        controller_token: controller_token.into(),
        max_lease_ms,
        runtime_metrics,
    });
    let protected = Router::new()
        .route("/ready", get(ready))
        .route("/status", get(status))
        .route("/enter/{target}", post(create_enter))
        .route("/enter/request/{request_id}", get(poll_enter))
        .route("/enter/request/{request_id}/commit", post(commit_enter))
        .route(
            "/internal/enter/request/{request_id}/cancel",
            post(cancel_enter),
        )
        .route(
            "/internal/enter/request/{request_id}/renew",
            post(renew_enter),
        )
        .route("/internal/readiness/{host}", post(update_readiness))
        .route("/internal/capture", get(native_capture_status))
        .route("/internal/capture/released", post(native_capture_released))
        .route(
            "/internal/manual-recovery/{target}",
            post(arm_manual_recovery),
        )
        .route("/multiview/on", post(multiview_on))
        .route("/multiview/off", post(multiview_off))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));
    Router::new()
        .route("/health", get(health))
        .merge(protected)
        .with_state(state)
}

async fn authenticate(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(error) = authorize(request.headers(), &state.controller_token) {
        return error.into_response();
    }
    next.run(request).await
}

async fn health() -> &'static str {
    "ok"
}

#[derive(Debug, Serialize)]
struct NativeCaptureStatus {
    fence: NativeCaptureFence,
    local: bool,
}

async fn native_capture_status(State(state): State<Arc<AppState>>) -> Response {
    let snapshot = state.snapshot_rx.borrow().clone();
    Json(ApiEnvelope::new(
        state.coordinator.now_ms(),
        NativeCaptureStatus {
            fence: snapshot.native_capture_fence.clone(),
            local: snapshot.native_capture_local,
        },
    ))
    .into_response()
}

async fn native_capture_released(
    State(state): State<Arc<AppState>>,
    body: Result<Json<NativeCaptureFence>, JsonRejection>,
) -> Response {
    let fence = match json_body(body) {
        Ok(fence) => fence,
        Err(error) => return error.into_response(),
    };
    match state
        .coordinator
        .apply_safety(Event::NativeCaptureReleased { fence })
        .await
    {
        Ok(snapshot) => Json(ApiEnvelope::new(
            state.coordinator.now_ms(),
            NativeCaptureStatus {
                fence: snapshot.native_capture_fence.clone(),
                local: snapshot.native_capture_local,
            },
        ))
        .into_response(),
        Err(error) => coordinator_error(error),
    }
}

async fn ready(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let snapshot = state.snapshot_rx.borrow().clone();
    let status = if snapshot.ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let server_now_ms = state.coordinator.now_ms();
    (
        status,
        Json(ApiEnvelope::new(
            server_now_ms,
            ReadyResponse {
                ready: snapshot.ready(),
                phase: snapshot.phase,
                fallback_required: snapshot.fallback_required,
            },
        )),
    )
        .into_response()
}

async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let now_ms = state.coordinator.now_ms();
    let protocol = state.snapshot_rx.borrow().clone();
    let runtime = state.runtime_metrics.snapshot();
    let observation_age_ms = protocol.observed_input.and_then(|host| {
        protocol
            .input_signal
            .get(&host)
            .filter(|observation| observation.observed_at_ms > 0)
            .map(|observation| now_ms.saturating_sub(observation.observed_at_ms))
    });
    let deadline_remaining_ms = protocol
        .next_deadline_ms()
        .map(|deadline| deadline.saturating_sub(now_ms));
    let in_flight_operation = in_flight_operation(&protocol);
    let request = protocol.active_request.as_ref().or_else(|| {
        protocol.active_session.as_ref().and_then(|session| {
            protocol
                .request_history
                .iter()
                .rev()
                .find(|request| request.request_id == session.request_id)
        })
    });
    let request_id = protocol
        .active_request
        .as_ref()
        .map(|request| request.request_id.clone())
        .or_else(|| {
            protocol
                .active_session
                .as_ref()
                .map(|session| session.request_id.clone())
        });
    let pending_switch = protocol
        .active_request
        .as_ref()
        .map(|request| request.target);
    let input_signal = protocol
        .input_signal
        .iter()
        .map(|(host, observation)| (*host, observation.present))
        .collect();
    let remote_online = protocol
        .peers
        .iter()
        .filter(|(host, _)| **host != protocol.server_host)
        .map(|(host, readiness)| (*host, readiness.online))
        .collect();
    Json(ApiEnvelope::new(
        now_ms,
        StatusResponse {
            mode: protocol.tv_mode,
            observed_input: protocol.observed_input,
            commanded_input: protocol.commanded_input,
            healthy: protocol.daemon_healthy(),
            ready: protocol.ready(),
            ws_state: protocol.ws_state,
            subscribe_active: protocol.subscribe_active,
            protocol_phase: protocol.phase,
            request_id,
            request_epoch: protocol.request_epoch,
            switch_epoch: protocol.switch_epoch,
            verified_epoch: protocol.verified_epoch,
            pending_switch,
            switch_timer: deadline_remaining_ms.unwrap_or(0),
            fallback_required: protocol.fallback_required,
            manual_recovery_target: protocol.manual_recovery_target,
            keyboard_owner: protocol.keyboard_owner,
            pointer_owner: protocol.pointer_owner,
            native_capture_local: protocol.native_capture_local,
            native_capture_fence: protocol.native_capture_fence.clone(),
            reservation_target: pending_switch,
            grant_epoch: request
                .and_then(|request| request.grant.as_ref())
                .map(|grant| grant.grant_epoch),
            input_signal,
            signal_observations: protocol.input_signal.clone(),
            remote_online,
            peer_readiness: protocol.peers.clone(),
            uptime_seconds: now_ms / 1_000,
            reconnect_total: protocol.reconnect_total,
            switch_count: protocol.switch_count.clone(),
            last_error: protocol.last_error.clone(),
            dropped_logs: runtime.dropped_logs,
            request_history_len: protocol.request_history.len(),
            retained_request_limit: protocol.retained_request_limit,
            queues: state.coordinator.queue_snapshot(),
            runtime,
            observation_age_ms,
            deadline_remaining_ms,
            in_flight_operation,
        },
    ))
    .into_response()
}

fn in_flight_operation(state: &ProtocolState) -> Option<&'static str> {
    if state.observation_in_flight.is_some() {
        return Some("observe");
    }
    match state.phase {
        ProtocolPhase::Waking => Some("wake"),
        ProtocolPhase::Switching | ProtocolPhase::FallbackCommandPending => Some("set_input"),
        ProtocolPhase::Verifying => Some("verify_target"),
        ProtocolPhase::FallbackVerifying => Some("verify_fallback"),
        ProtocolPhase::FallbackInputPending => Some("release_native_input"),
        ProtocolPhase::MultiviewChanging => Some("set_multiview"),
        ProtocolPhase::Starting
        | ProtocolPhase::Idle
        | ProtocolPhase::GrantPending
        | ProtocolPhase::RemoteOwned
        | ProtocolPhase::FallbackDeferred => None,
    }
}

async fn create_enter(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(target): Path<String>,
    body: Result<Json<CreateEnterRequest>, JsonRejection>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let body = match json_body(body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let target = match Host::from_str(&target) {
        Ok(target) => target,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, "invalid_host", error.to_string()),
    };
    if body.request_id.is_empty()
        || body.client_id.is_empty()
        || body.lease_id.is_empty()
        || body.lease_epoch == 0
        || body.peer_session_epoch == 0
        || body.lease_ttl_ms == 0
        || body.lease_ttl_ms > state.max_lease_ms
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_identity",
            "request, client, lease identity and bounded lease_ttl_ms are required",
        );
    }
    let now_ms = state.coordinator.now_ms();
    let request_id = body.request_id.clone();
    let event = Event::CreateEnter {
        request_id: body.request_id,
        client_id: body.client_id,
        target,
        lease: LeaseIdentity {
            lease_id: body.lease_id,
            lease_epoch: body.lease_epoch,
            peer_session_epoch: body.peer_session_epoch,
            expires_at_ms: now_ms.saturating_add(body.lease_ttl_ms),
        },
    };
    match state.coordinator.apply(event).await {
        Ok(snapshot) => request_response(&snapshot, &request_id, state.coordinator.now_ms()),
        Err(error) => coordinator_error(error),
    }
}

async fn poll_enter(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    query: Result<Query<PollEnterQuery>, QueryRejection>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let query = match query_params(query) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let mut snapshot_rx = state.snapshot_rx.clone();
    let mut snapshot = snapshot_rx.borrow_and_update().clone();
    let wait_ms = query.wait_ms.unwrap_or(0).min(MAX_POLL_WAIT_MS);
    if wait_ms == 0 || !is_pending_request(&snapshot, &request_id) {
        return request_response(&snapshot, &request_id, state.coordinator.now_ms());
    }

    let wait_started_ms = state.coordinator.now_ms();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    loop {
        match tokio::time::timeout_at(deadline, snapshot_rx.changed()).await {
            Ok(Ok(())) => {
                snapshot = snapshot_rx.borrow_and_update().clone();
                if !is_pending_request(&snapshot, &request_id) {
                    break;
                }
            }
            Ok(Err(_)) => return coordinator_error(CoordinatorError::Closed),
            Err(_) => {
                snapshot = snapshot_rx.borrow_and_update().clone();
                break;
            }
        }
    }

    let server_now_ms = state.coordinator.now_ms();
    let waited_ms = server_now_ms.saturating_sub(wait_started_ms);
    let mut response = request_response(&snapshot, &request_id, server_now_ms);
    response
        .headers_mut()
        .insert(POLL_WAIT_HEADER, HeaderValue::from(waited_ms));
    response
}

fn is_pending_request(state: &ProtocolState, request_id: &str) -> bool {
    matches!(
        state.request(request_id).map(|request| request.status),
        Some(RequestStatus::Waking | RequestStatus::Switching)
    )
}

async fn commit_enter(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    body: Result<Json<CommitRequest>, JsonRejection>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let body = match json_body(body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if body.request_epoch == 0
        || body.grant_epoch == 0
        || body.lease_id.is_empty()
        || body.lease_epoch == 0
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_identity",
            "current request, grant, and lease identities are required",
        );
    }
    match state
        .coordinator
        .apply(Event::Commit {
            request_id: request_id.clone(),
            request_epoch: body.request_epoch,
            grant_epoch: body.grant_epoch,
            lease_id: body.lease_id,
            lease_epoch: body.lease_epoch,
        })
        .await
    {
        Ok(snapshot) => request_response(&snapshot, &request_id, state.coordinator.now_ms()),
        Err(error) => coordinator_error(error),
    }
}

async fn cancel_enter(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    body: Result<Json<CancelRequest>, JsonRejection>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let body = match json_body(body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if body.reason.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_reason",
            "cancellation reason is required",
        );
    }
    match state
        .coordinator
        .apply_safety(Event::Cancel {
            request_id: request_id.clone(),
            reason: body.reason,
        })
        .await
    {
        Ok(snapshot) => request_response(&snapshot, &request_id, state.coordinator.now_ms()),
        Err(error) => coordinator_error(error),
    }
}

async fn renew_enter(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
    body: Result<Json<RenewRequest>, JsonRejection>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let body = match json_body(body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if body.lease_id.is_empty() || body.lease_epoch == 0 || body.peer_session_epoch == 0 {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_identity",
            "current lease and peer session identities are required",
        );
    }
    match state
        .coordinator
        .apply_safety(Event::Renew {
            request_id,
            lease_id: body.lease_id,
            lease_epoch: body.lease_epoch,
            peer_session_epoch: body.peer_session_epoch,
        })
        .await
    {
        Ok(snapshot) => Json(ApiEnvelope::new(
            state.coordinator.now_ms(),
            RenewResponse {
                renewed: snapshot.active_session.is_some(),
                renewed_until_ms: snapshot
                    .active_session
                    .as_ref()
                    .map(|session| session.renewed_until_ms),
                phase: snapshot.phase,
            },
        ))
        .into_response(),
        Err(error) => coordinator_error(error),
    }
}

async fn update_readiness(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(host): Path<String>,
    body: Result<Json<ReadinessRequest>, JsonRejection>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let body = match json_body(body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let host = match Host::from_str(&host) {
        Ok(host) => host,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, "invalid_host", error.to_string()),
    };
    let now_ms = state.coordinator.now_ms();
    match state
        .coordinator
        .apply_safety(Event::PeerReadinessUpdated {
            host,
            readiness: PeerReadiness {
                online: body.online,
                keyboard_ready: body.keyboard_ready,
                pointer_ready: body.pointer_ready,
                session_epoch: body.session_epoch,
                observed_at_ms: now_ms,
            },
        })
        .await
    {
        Ok(snapshot) => Json(ApiEnvelope::new(
            state.coordinator.now_ms(),
            ReadinessResponse {
                host,
                readiness: snapshot.peers.get(&host).cloned().unwrap_or_default(),
            },
        ))
        .into_response(),
        Err(error) => coordinator_error(error),
    }
}

async fn arm_manual_recovery(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(target): Path<String>,
) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    let target = match Host::from_str(&target) {
        Ok(target) => target,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, "invalid_host", error.to_string()),
    };
    match state
        .coordinator
        .apply_safety(Event::ArmManualRecovery { target })
        .await
    {
        Ok(snapshot) => Json(ApiEnvelope::new(
            state.coordinator.now_ms(),
            ManualRecoveryResponse {
                target,
                armed: snapshot.manual_recovery_target == Some(target),
            },
        ))
        .into_response(),
        Err(error) => coordinator_error(error),
    }
}

async fn multiview_on(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    multiview(state, headers, true).await
}

async fn multiview_off(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    multiview(state, headers, false).await
}

async fn multiview(state: Arc<AppState>, headers: HeaderMap, enabled: bool) -> Response {
    if let Err(error) = authorize(&headers, &state.controller_token) {
        return error.into_response();
    }
    match state
        .coordinator
        .apply_safety(Event::MultiViewRequested { enabled })
        .await
    {
        Ok(snapshot) => (
            StatusCode::ACCEPTED,
            Json(ApiEnvelope::new(
                state.coordinator.now_ms(),
                MultiViewResponse {
                    enabled,
                    phase: snapshot.phase,
                    switch_epoch: snapshot.switch_epoch,
                },
            )),
        )
            .into_response(),
        Err(error) => coordinator_error(error),
    }
}

fn request_response(state: &ProtocolState, request_id: &str, server_now_ms: u64) -> Response {
    let Some(request) = state.request(request_id).cloned() else {
        return api_error(
            StatusCode::NOT_FOUND,
            "request_not_found",
            "request not found",
        );
    };
    let status = match request.status {
        RequestStatus::Waking | RequestStatus::Switching => StatusCode::ACCEPTED,
        RequestStatus::Grant | RequestStatus::Committed => StatusCode::OK,
        RequestStatus::Denied
        | RequestStatus::Cancelled
        | RequestStatus::Fallback
        | RequestStatus::Expired => StatusCode::CONFLICT,
    };
    (status, Json(ApiEnvelope::new(server_now_ms, request))).into_response()
}

fn coordinator_error(error: CoordinatorError) -> Response {
    match error {
        CoordinatorError::Busy => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "coordinator_busy",
            error.to_string(),
        ),
        CoordinatorError::Closed => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "coordinator_closed",
            error.to_string(),
        ),
        CoordinatorError::Protocol(ProtocolError::Unavailable) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_ready",
            error.to_string(),
        ),
        CoordinatorError::Protocol(ProtocolError::Busy { active_request_id }) => (
            StatusCode::CONFLICT,
            Json(ApiError {
                protocol_version: PROTOCOL_VERSION,
                code: "request_busy",
                message: "another request is active".to_string(),
                active_request_id: Some(active_request_id),
            }),
        )
            .into_response(),
        CoordinatorError::Protocol(ProtocolError::RequestNotFound) => api_error(
            StatusCode::NOT_FOUND,
            "request_not_found",
            error.to_string(),
        ),
        CoordinatorError::Protocol(
            ProtocolError::InvalidLease
            | ProtocolError::StaleIdentity
            | ProtocolError::RequestIdentityConflict
            | ProtocolError::InputNotLocal,
        ) => api_error(StatusCode::CONFLICT, "request_conflict", error.to_string()),
        CoordinatorError::Protocol(ProtocolError::InvalidManualRecoveryTarget) => {
            api_error(StatusCode::BAD_REQUEST, "invalid_target", error.to_string())
        }
        CoordinatorError::Protocol(ProtocolError::Invariant(_)) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invariant_violation",
            error.to_string(),
        ),
    }
}

fn authorize(headers: &HeaderMap, expected_token: &str) -> Result<(), ApiFailure> {
    let presented = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if presented.is_some_and(|token| constant_time_eq(token.as_bytes(), expected_token.as_bytes()))
    {
        Ok(())
    } else {
        Err(ApiFailure {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: "missing or invalid bearer token".to_string(),
        })
    }
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(body)| body).map_err(|rejection| ApiFailure {
        status: StatusCode::BAD_REQUEST,
        code: "invalid_json",
        message: rejection.body_text(),
    })
}

fn query_params<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiFailure> {
    query
        .map(|Query(query)| query)
        .map_err(|rejection| ApiFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_query",
            message: rejection.body_text(),
        })
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn api_error(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            protocol_version: PROTOCOL_VERSION,
            code,
            message: message.into(),
            active_request_id: None,
        }),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct PollEnterQuery {
    wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CreateEnterRequest {
    client_id: String,
    request_id: String,
    lease_id: String,
    lease_epoch: u64,
    peer_session_epoch: u64,
    lease_ttl_ms: u64,
}

#[derive(Debug, Deserialize)]
struct CommitRequest {
    request_epoch: u64,
    grant_epoch: u64,
    lease_id: String,
    lease_epoch: u64,
}

#[derive(Debug, Deserialize)]
struct CancelRequest {
    reason: String,
}

#[derive(Debug, Deserialize)]
struct RenewRequest {
    lease_id: String,
    lease_epoch: u64,
    peer_session_epoch: u64,
}

#[derive(Debug, Deserialize)]
struct ReadinessRequest {
    online: bool,
    keyboard_ready: bool,
    pointer_ready: bool,
    session_epoch: u64,
}

#[derive(Debug, Serialize)]
struct ApiEnvelope<T> {
    protocol_version: u16,
    server_now_ms: u64,
    data: T,
}

impl<T> ApiEnvelope<T> {
    fn new(server_now_ms: u64, data: T) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            server_now_ms,
            data,
        }
    }
}

#[derive(Debug, Serialize)]
struct ApiError {
    protocol_version: u16,
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_request_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReadyResponse {
    ready: bool,
    phase: crate::domain::ProtocolPhase,
    fallback_required: bool,
}

#[derive(Debug, Serialize)]
struct StatusResponse {
    mode: TvMode,
    observed_input: Option<Host>,
    commanded_input: Option<Host>,
    healthy: bool,
    ready: bool,
    ws_state: WsState,
    subscribe_active: bool,
    protocol_phase: ProtocolPhase,
    request_id: Option<String>,
    request_epoch: u64,
    switch_epoch: u64,
    verified_epoch: Option<u64>,
    pending_switch: Option<Host>,
    switch_timer: u64,
    fallback_required: bool,
    manual_recovery_target: Option<Host>,
    keyboard_owner: Host,
    pointer_owner: Host,
    native_capture_local: bool,
    native_capture_fence: NativeCaptureFence,
    reservation_target: Option<Host>,
    grant_epoch: Option<u64>,
    input_signal: BTreeMap<Host, bool>,
    signal_observations: BTreeMap<Host, SignalObservation>,
    remote_online: BTreeMap<Host, bool>,
    peer_readiness: BTreeMap<Host, PeerReadiness>,
    uptime_seconds: u64,
    reconnect_total: u64,
    switch_count: BTreeMap<Host, u64>,
    last_error: Option<String>,
    dropped_logs: u64,
    request_history_len: usize,
    retained_request_limit: usize,
    queues: CoordinatorQueueSnapshot,
    runtime: RuntimeSnapshot,
    observation_age_ms: Option<u64>,
    deadline_remaining_ms: Option<u64>,
    in_flight_operation: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct RenewResponse {
    renewed: bool,
    renewed_until_ms: Option<u64>,
    phase: crate::domain::ProtocolPhase,
}

#[derive(Debug, Serialize)]
struct ReadinessResponse {
    host: Host,
    readiness: PeerReadiness,
}

#[derive(Debug, Serialize)]
struct ManualRecoveryResponse {
    target: Host,
    armed: bool,
}

#[derive(Debug, Serialize)]
struct MultiViewResponse {
    enabled: bool,
    phase: crate::domain::ProtocolPhase,
    switch_epoch: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        coordinator,
        domain::{ProtocolPhase, ProtocolState, TvMode},
        protocol::ProtocolTiming,
    };
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use tower::ServiceExt;

    const TIMING: ProtocolTiming = ProtocolTiming {
        command_ms: 100,
        observation_ms: 100,
        grant_ms: 100,
        wake_ms: 500,
        lease_ms: 300,
        signal_poll_ms: 100,
    };

    fn authenticated(request: axum::http::request::Builder) -> axum::http::request::Builder {
        request.header(AUTHORIZATION, "Bearer test-token")
    }

    fn create_body(request_id: &str, lease_id: &str) -> Body {
        Body::from(
            json!({
                "client_id": "hub",
                "request_id": request_id,
                "lease_id": lease_id,
                "lease_epoch": 1,
                "peer_session_epoch": 9,
                "lease_ttl_ms": 300
            })
            .to_string(),
        )
    }

    async fn body_json(response: Response) -> Value {
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn ready_app() -> (Router, CoordinatorHandle, coordinator::EffectReceivers) {
        let (handle, effects, _) =
            coordinator::spawn(ProtocolState::new(Host::Controller, 32), TIMING, 8, 4);
        handle
            .apply_safety(Event::TransportSynchronized {
                mode: TvMode::Fullscreen,
                input: Some(Host::Controller),
                signals: BTreeMap::from([
                    (Host::Controller, true),
                    (Host::Right, false),
                    (Host::Left, false),
                ]),
            })
            .await
            .unwrap();
        handle
            .apply_safety(Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: PeerReadiness {
                    online: true,
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch: 9,
                    observed_at_ms: handle.now_ms(),
                },
            })
            .await
            .unwrap();
        let app = router(
            handle.clone(),
            "test-token".to_string(),
            500,
            RuntimeMetrics::default(),
        );
        let fence = handle.snapshot().native_capture_fence.clone();
        let response = app
            .clone()
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/internal/capture/released"),
                )
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&fence).unwrap()))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        (app, handle, effects)
    }

    #[tokio::test]
    async fn get_enter_is_method_not_allowed() {
        let (app, _, _) = ready_app().await;
        let response = app
            .oneshot(
                authenticated(Request::builder().method("GET").uri("/enter/right"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn mutations_require_bearer_authentication() {
        let (app, _, _) = ready_app().await;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/enter/right")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn fenced_create_returns_pending_identity_and_emits_one_command() {
        let (app, handle, mut effects) = ready_app().await;
        let response = app
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "client_id": "hub",
                            "request_id": "request-1",
                            "lease_id": "lease-1",
                            "lease_epoch": 1,
                            "peer_session_epoch": 9,
                            "lease_ttl_ms": 300
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = body_json(response).await;
        assert_eq!(body["data"]["request_id"], "request-1");
        assert_eq!(body["data"]["status"], "switching");
        let server_now_ms = body["server_now_ms"].as_u64().unwrap();
        let lease_expires_at_ms = body["data"]["lease"]["expires_at_ms"].as_u64().unwrap();
        assert!(lease_expires_at_ms >= server_now_ms);
        assert!(lease_expires_at_ms - server_now_ms <= 300);
        assert_eq!(handle.snapshot().keyboard_owner, Host::Controller);
        assert!(matches!(
            effects.ordinary.recv().await,
            Some(crate::protocol::Effect::SetInput {
                target: Host::Right,
                fallback: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn renewal_returns_deadline_in_the_daemon_clock_domain() {
        let (app, handle, _effects) = ready_app().await;
        let create_response = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "client_id": "hub",
                            "request_id": "request-1",
                            "lease_id": "lease-1",
                            "lease_epoch": 1,
                            "peer_session_epoch": 9,
                            "lease_ttl_ms": 300
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_response.status(), StatusCode::ACCEPTED);

        let switch_epoch = handle.snapshot().switch_epoch;
        handle
            .apply(Event::CommandAcknowledged {
                switch_epoch,
                target: Host::Right,
            })
            .await
            .unwrap();
        handle
            .apply(Event::Observation {
                switch_epoch,
                mode: TvMode::Fullscreen,
                input: Some(Host::Right),
                signals: BTreeMap::from([
                    (Host::Controller, true),
                    (Host::Right, true),
                    (Host::Left, false),
                ]),
            })
            .await
            .unwrap();
        let request = handle.snapshot().active_request.clone().unwrap();
        let grant = request.grant.clone().unwrap();

        let commit_response = app
            .clone()
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/enter/request/request-1/commit"),
                )
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "request_epoch": request.request_epoch,
                        "grant_epoch": grant.grant_epoch,
                        "lease_id": request.lease.lease_id,
                        "lease_epoch": request.lease.lease_epoch
                    })
                    .to_string(),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(commit_response.status(), StatusCode::OK);

        let renew_response = app
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/internal/enter/request/request-1/renew"),
                )
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "lease_id": "lease-1",
                        "lease_epoch": 1,
                        "peer_session_epoch": 9
                    })
                    .to_string(),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(renew_response.status(), StatusCode::OK);
        let body = body_json(renew_response).await;
        assert_eq!(body["data"]["renewed"], true);
        let server_now_ms = body["server_now_ms"].as_u64().unwrap();
        let renewed_until_ms = body["data"]["renewed_until_ms"].as_u64().unwrap();
        assert!(renewed_until_ms > server_now_ms);
        assert!(renewed_until_ms - server_now_ms <= TIMING.lease_ms);
    }

    #[tokio::test]
    async fn ready_and_status_are_typed_json() {
        let (app, _, _) = ready_app().await;
        let ready_response = app
            .clone()
            .oneshot(
                authenticated(Request::builder().uri("/ready"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_response.status(), StatusCode::OK);
        assert_eq!(body_json(ready_response).await["data"]["ready"], true);

        let status_response = app
            .oneshot(
                authenticated(Request::builder().uri("/status"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_response.status(), StatusCode::OK);
        let body = body_json(status_response).await;
        assert_eq!(body["data"]["keyboard_owner"], "controller");
        assert_eq!(body["data"]["mode"], "fullscreen");
        assert_eq!(body["data"]["protocol_phase"], "idle");
        assert_eq!(body["data"]["healthy"], true);
        assert_eq!(body["data"]["ready"], true);
        assert_eq!(body["data"]["input_signal"]["controller"], true);
        assert_eq!(body["data"]["queues"]["ordinary_commands"]["depth"], 0);
        assert_eq!(body["data"]["runtime"]["dropped_logs"], 0);
        assert_eq!(body["data"]["runtime"]["retry_alert"], false);
        assert!(body["data"]["uptime_seconds"].is_number());
        assert!(body["data"].get("active_request").is_none());
    }

    #[tokio::test]
    async fn malformed_json_and_zero_identities_are_typed_bad_requests() {
        let (app, _, _) = ready_app().await;
        let malformed = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(Body::from("{"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(malformed).await["code"], "invalid_json");

        let zero_epoch = app
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "client_id": "hub",
                            "request_id": "request-1",
                            "lease_id": "lease-1",
                            "lease_epoch": 0,
                            "peer_session_epoch": 9,
                            "lease_ttl_ms": 300
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(zero_epoch.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(zero_epoch).await["code"], "invalid_identity");
    }

    #[tokio::test]
    async fn duplicate_create_is_idempotent_and_conflict_names_active_request() {
        let (app, _, mut effects) = ready_app().await;
        let first = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        assert!(effects.ordinary.recv().await.is_some());

        let duplicate = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(duplicate.status(), StatusCode::ACCEPTED);
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            effects.ordinary.recv()
        )
        .await
        .is_err());

        let conflict = app
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-2", "lease-2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let body = body_json(conflict).await;
        assert_eq!(body["code"], "request_busy");
        assert_eq!(body["active_request_id"], "request-1");
    }

    #[tokio::test]
    async fn poll_stale_commit_and_cancel_have_typed_contracts() {
        let (app, handle, _effects) = ready_app().await;
        let created = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::ACCEPTED);

        let polled = app
            .clone()
            .oneshot(
                authenticated(Request::builder().uri("/enter/request/request-1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(polled.status(), StatusCode::ACCEPTED);
        let missing = app
            .clone()
            .oneshot(
                authenticated(Request::builder().uri("/enter/request/missing"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let switch_epoch = handle.snapshot().switch_epoch;
        handle
            .apply(Event::CommandAcknowledged {
                switch_epoch,
                target: Host::Right,
            })
            .await
            .unwrap();
        handle
            .apply(Event::Observation {
                switch_epoch,
                mode: TvMode::Fullscreen,
                input: Some(Host::Right),
                signals: BTreeMap::from([
                    (Host::Controller, true),
                    (Host::Right, true),
                    (Host::Left, false),
                ]),
            })
            .await
            .unwrap();
        let request = handle.snapshot().active_request.clone().unwrap();
        let stale_commit = app
            .clone()
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/enter/request/request-1/commit"),
                )
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "request_epoch": request.request_epoch,
                        "grant_epoch": request.grant.as_ref().unwrap().grant_epoch + 1,
                        "lease_id": request.lease.lease_id,
                        "lease_epoch": request.lease.lease_epoch
                    })
                    .to_string(),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_commit.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(stale_commit).await["code"], "request_conflict");
        assert_eq!(handle.snapshot().keyboard_owner, Host::Controller);

        let cancelled = app
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/internal/enter/request/request-1/cancel"),
                )
                .header("content-type", "application/json")
                .body(Body::from(json!({"reason": "test_cancel"}).to_string()))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(cancelled).await["data"]["status"], "cancelled");
        assert_eq!(handle.snapshot().pointer_owner, Host::Controller);
    }

    #[tokio::test]
    async fn readiness_and_multiview_routes_drive_typed_protocol_events() {
        let (app, _, mut effects) = ready_app().await;
        let readiness = app
            .clone()
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/internal/readiness/left"),
                )
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "online": true,
                        "keyboard_ready": true,
                        "pointer_ready": false,
                        "session_epoch": 12
                    })
                    .to_string(),
                ))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(readiness.status(), StatusCode::OK);
        let body = body_json(readiness).await;
        assert_eq!(body["data"]["host"], "left");
        assert_eq!(body["data"]["readiness"]["pointer_ready"], false);

        let multiview = app
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/multiview/on"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(multiview.status(), StatusCode::ACCEPTED);
        assert_eq!(body_json(multiview).await["data"]["enabled"], true);
        assert!(matches!(
            effects.ordinary.recv().await,
            Some(crate::protocol::Effect::SetMultiView { enabled: true, .. })
        ));
    }

    #[tokio::test]
    async fn manual_recovery_route_arms_target_without_commanding_tv() {
        let (app, handle, mut effects) = ready_app().await;
        let response = app
            .oneshot(
                authenticated(
                    Request::builder()
                        .method("POST")
                        .uri("/internal/manual-recovery/left"),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["data"]["target"], "left");
        assert_eq!(body["data"]["armed"], true);
        assert_eq!(handle.snapshot().manual_recovery_target, Some(Host::Left));
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            effects.ordinary.recv(),
        )
        .await
        .is_err());

        let manual = handle
            .apply_safety(Event::SubscriptionObserved {
                mode: TvMode::Fullscreen,
                input: Some(Host::Left),
            })
            .await
            .unwrap();
        assert_eq!(manual.phase, ProtocolPhase::Idle);
        assert!(!manual.fallback_required);
        assert_eq!(manual.keyboard_owner, Host::Controller);
        assert_eq!(manual.pointer_owner, Host::Controller);
    }

    #[tokio::test]
    async fn status_response_matches_state_with_full_request_history() {
        use crate::domain::{EnterRequest, GrantIdentity, LeaseIdentity, RequestStatus};

        let mut initial = ProtocolState::new(Host::Controller, 32);
        let fence = initial.native_capture_fence.clone();
        initial =
            crate::protocol::apply(&initial, Event::NativeCaptureReleased { fence }, 0, TIMING)
                .unwrap()
                .next;
        initial = crate::protocol::apply(
            &initial,
            Event::TransportSynchronized {
                mode: TvMode::Fullscreen,
                input: Some(Host::Controller),
                signals: BTreeMap::from([
                    (Host::Controller, true),
                    (Host::Right, true),
                    (Host::Left, false),
                ]),
            },
            1,
            TIMING,
        )
        .unwrap()
        .next;
        initial = crate::protocol::apply(
            &initial,
            Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: PeerReadiness {
                    online: true,
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch: 9,
                    observed_at_ms: 2,
                },
            },
            2,
            TIMING,
        )
        .unwrap()
        .next;
        for i in 0..32usize {
            initial.archive_request(EnterRequest {
                request_id: format!("hist-request-{i:02}"),
                client_id: "hub".to_string(),
                target: Host::Right,
                request_epoch: i as u64 + 1,
                lease: LeaseIdentity {
                    lease_id: format!("lease-{i:02}"),
                    lease_epoch: i as u64 + 1,
                    peer_session_epoch: 9,
                    expires_at_ms: 10_000,
                },
                status: RequestStatus::Cancelled,
                switch_epoch: Some(i as u64 + 1),
                grant: Some(GrantIdentity {
                    grant_epoch: i as u64 + 1,
                    switch_epoch: i as u64 + 1,
                    expires_at_ms: 10_000,
                }),
                deadline_ms: 5_000,
                reason: Some("archived".to_string()),
            });
        }

        let expected_fence = initial.native_capture_fence.clone();
        let (handle, _effects, task) = coordinator::spawn(initial, TIMING, 8, 4);
        let app = router(
            handle.clone(),
            "test-token".to_string(),
            500,
            RuntimeMetrics::default(),
        );

        let response = app
            .oneshot(
                authenticated(Request::builder().uri("/status"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["data"]["mode"], "fullscreen");
        assert_eq!(body["data"]["observed_input"], "controller");
        assert_eq!(body["data"]["protocol_phase"], "idle");
        assert_eq!(body["data"]["healthy"], true);
        assert_eq!(body["data"]["ready"], true);
        assert_eq!(body["data"]["keyboard_owner"], "controller");
        assert_eq!(body["data"]["pointer_owner"], "controller");
        assert_eq!(body["data"]["request_history_len"], 32);
        assert_eq!(body["data"]["retained_request_limit"], 32);
        assert_eq!(body["data"]["remote_online"]["right"], true);
        assert_eq!(body["data"]["remote_online"]["left"], false);
        assert_eq!(body["data"]["input_signal"]["controller"], true);
        assert_eq!(body["data"]["input_signal"]["right"], true);
        assert_eq!(
            body["data"]["native_capture_fence"]["session_id"],
            expected_fence.session_id
        );
        assert_eq!(
            body["data"]["native_capture_fence"]["generation"],
            expected_fence.generation
        );
        task.abort();
    }

    #[tokio::test]
    async fn poll_enter_without_wait_ms_or_zero_returns_immediately() {
        let (app, _, _effects) = ready_app().await;
        let created = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::ACCEPTED);

        for uri in [
            "/enter/request/request-1",
            "/enter/request/request-1?wait_ms=0",
        ] {
            let start = tokio::time::Instant::now();
            let polled = app
                .clone()
                .oneshot(
                    authenticated(Request::builder().uri(uri))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(start.elapsed() < Duration::from_millis(100));
            assert_eq!(polled.status(), StatusCode::ACCEPTED);
            assert!(polled.headers().get(POLL_WAIT_HEADER).is_none());
            assert_eq!(body_json(polled).await["data"]["status"], "switching");
        }

        let start = tokio::time::Instant::now();
        let missing = app
            .oneshot(
                authenticated(Request::builder().uri("/enter/request/missing?wait_ms=5000"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert!(missing.headers().get(POLL_WAIT_HEADER).is_none());
    }

    #[tokio::test]
    async fn poll_enter_long_poll_wakes_immediately_on_snapshot_update() {
        let (app, handle, _effects) = ready_app().await;
        let created = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::ACCEPTED);

        let poll_app = app.clone();
        let start = tokio::time::Instant::now();
        let poll_task = tokio::spawn(async move {
            poll_app
                .oneshot(
                    authenticated(Request::builder().uri("/enter/request/request-1?wait_ms=5000"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        let switch_epoch = handle.snapshot().switch_epoch;
        handle
            .apply(Event::CommandAcknowledged {
                switch_epoch,
                target: Host::Right,
            })
            .await
            .unwrap();
        handle
            .apply(Event::Observation {
                switch_epoch,
                mode: TvMode::Fullscreen,
                input: Some(Host::Right),
                signals: BTreeMap::from([
                    (Host::Controller, true),
                    (Host::Right, true),
                    (Host::Left, false),
                ]),
            })
            .await
            .unwrap();

        let response = poll_task.await.unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1_000),
            "expected immediate wake on snapshot update, took {elapsed:?}"
        );
        assert_eq!(response.status(), StatusCode::OK);
        let waited_ms: u64 = response
            .headers()
            .get(POLL_WAIT_HEADER)
            .expect("x-poll-wait-ms header missing")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(waited_ms < 1_000);
        let body = body_json(response).await;
        assert_eq!(body["data"]["status"], "grant");
    }

    #[tokio::test]
    async fn poll_enter_long_poll_timeout_returns_accepted() {
        let (app, _, _effects) = ready_app().await;
        let created = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::ACCEPTED);

        let start = tokio::time::Instant::now();
        let response = app
            .oneshot(
                authenticated(Request::builder().uri("/enter/request/request-1?wait_ms=50"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40),
            "expected long-poll to wait until timeout, took {elapsed:?}"
        );
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let waited_ms: u64 = response
            .headers()
            .get(POLL_WAIT_HEADER)
            .expect("x-poll-wait-ms header missing")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            waited_ms >= 40,
            "expected x-poll-wait-ms >= 40, got {waited_ms}"
        );
        assert_eq!(body_json(response).await["data"]["status"], "switching");
    }

    #[tokio::test]
    async fn poll_enter_rejects_malformed_wait_ms_query() {
        let (app, _, _effects) = ready_app().await;
        for uri in [
            "/enter/request/request-1?wait_ms=not-a-number",
            "/enter/request/request-1?wait_ms=-1",
        ] {
            let response = app
                .clone()
                .oneshot(
                    authenticated(Request::builder().uri(uri))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(body_json(response).await["code"], "invalid_query");
        }
    }

    #[tokio::test]
    async fn poll_enter_returns_coordinator_closed_when_channel_closes_during_wait() {
        let (handle, _effects, task) =
            coordinator::spawn(ProtocolState::new(Host::Controller, 32), TIMING, 8, 4);
        let fence = handle.snapshot().native_capture_fence.clone();
        handle
            .apply_safety(Event::NativeCaptureReleased { fence })
            .await
            .unwrap();
        handle
            .apply_safety(Event::TransportSynchronized {
                mode: TvMode::Fullscreen,
                input: Some(Host::Controller),
                signals: BTreeMap::from([
                    (Host::Controller, true),
                    (Host::Right, false),
                    (Host::Left, false),
                ]),
            })
            .await
            .unwrap();
        handle
            .apply_safety(Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: PeerReadiness {
                    online: true,
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch: 9,
                    observed_at_ms: handle.now_ms(),
                },
            })
            .await
            .unwrap();
        let app = router(
            handle,
            "test-token".to_string(),
            500,
            RuntimeMetrics::default(),
        );

        let created = app
            .clone()
            .oneshot(
                authenticated(Request::builder().method("POST").uri("/enter/right"))
                    .header("content-type", "application/json")
                    .body(create_body("request-1", "lease-1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::ACCEPTED);

        let poll_task = tokio::spawn(async move {
            app.oneshot(
                authenticated(Request::builder().uri("/enter/request/request-1?wait_ms=5000"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        task.abort();
        let _ = task.await;

        let response = poll_task.await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_json(response).await["code"], "coordinator_closed");
    }
}
