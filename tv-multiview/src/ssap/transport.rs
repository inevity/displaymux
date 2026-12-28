use super::{codec, key_store};
use crate::{
    config::DaemonConfig,
    coordinator::{CoordinatorHandle, EffectReceivers},
    domain::{Host, TvMode},
    observability::RuntimeMetrics,
    protocol::{Effect, Event},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use thiserror::Error;
use tokio::{net::TcpStream, task::JoinHandle, time::Instant};
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::{self, Message},
    Connector, MaybeTlsStream, WebSocketStream,
};
use tracing::{debug, error, info, warn};

type TvSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

trait SsapSocket {
    async fn write_message(&mut self, message: Message) -> Result<(), SsapError>;
    async fn read_message(&mut self) -> Result<Message, SsapError>;
}

impl SsapSocket for TvSocket {
    async fn write_message(&mut self, message: Message) -> Result<(), SsapError> {
        self.send(message).await?;
        self.flush().await?;
        Ok(())
    }

    async fn read_message(&mut self) -> Result<Message, SsapError> {
        self.next()
            .await
            .ok_or(SsapError::Closed)?
            .map_err(Into::into)
    }
}

#[derive(Debug)]
struct ReconnectBackoff {
    initial_ms: u64,
    max_ms: u64,
    next_ms: u64,
    consecutive_failures: u64,
}

impl ReconnectBackoff {
    fn new(initial_ms: u64, max_ms: u64) -> Self {
        Self {
            initial_ms,
            max_ms,
            next_ms: initial_ms,
            consecutive_failures: 0,
        }
    }

    fn failed(&mut self) -> (u64, u64) {
        let delay_ms = self.next_ms;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.next_ms = self.next_ms.saturating_mul(2).min(self.max_ms);
        (delay_ms, self.consecutive_failures)
    }

    fn synchronized(&mut self) {
        self.next_ms = self.initial_ms;
        self.consecutive_failures = 0;
    }
}

pub fn spawn(
    config: DaemonConfig,
    coordinator: CoordinatorHandle,
    effects: EffectReceivers,
    runtime_metrics: RuntimeMetrics,
) -> JoinHandle<()> {
    tokio::spawn(run(config, coordinator, effects, runtime_metrics))
}

async fn run(
    config: DaemonConfig,
    coordinator: CoordinatorHandle,
    mut effects: EffectReceivers,
    runtime_metrics: RuntimeMetrics,
) {
    let client_key = match key_store::load_client_key(&config.client_key_path, config.tv_ip) {
        Ok(client_key) => client_key,
        Err(key_error) => {
            error!(error = %key_error, path = %config.client_key_path.display(), "fatal client-key configuration");
            let _ = coordinator
                .notify_safety(Event::TransportDisconnected {
                    reason: "client_key_unavailable".to_string(),
                })
                .await;
            return;
        }
    };

    let mut backoff = ReconnectBackoff::new(
        config.timeouts.reconnect_initial_ms,
        config.timeouts.reconnect_max_ms,
    );
    loop {
        let _ = coordinator.notify_safety(Event::TransportConnecting).await;
        match connect_and_run(
            &config,
            &client_key,
            &coordinator,
            &mut effects,
            &mut backoff,
            &runtime_metrics,
        )
        .await
        {
            Ok(()) => return,
            Err(session_error) => {
                let (retry_ms, consecutive_failures) = backoff.failed();
                let retry_alert =
                    consecutive_failures >= config.limits.reconnect_alert_after as u64;
                runtime_metrics.record_reconnect_failure(
                    consecutive_failures,
                    retry_ms,
                    config.limits.reconnect_alert_after as u64,
                );
                warn!(
                    event = "ssap_disconnected",
                    error = %session_error,
                    retry_ms,
                    consecutive_failures,
                    retry_alert,
                    "SSAP session ended"
                );
                let _ = coordinator
                    .notify_safety(Event::TransportDisconnected {
                        reason: session_error.public_reason().to_string(),
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(retry_ms)).await;
            }
        }
    }
}

async fn connect_and_run(
    config: &DaemonConfig,
    client_key: &str,
    coordinator: &CoordinatorHandle,
    effects: &mut EffectReceivers,
    backoff: &mut ReconnectBackoff,
    runtime_metrics: &RuntimeMetrics,
) -> Result<(), SsapError> {
    let tls = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()?;
    let url = format!("wss://{}:3001/", config.tv_ip);
    let connect = connect_async_tls_with_config(url, None, false, Some(Connector::NativeTls(tls)));
    let (mut socket, _) =
        tokio::time::timeout(Duration::from_millis(config.timeouts.command_ms), connect)
            .await
            .map_err(|_| SsapError::Timeout("connect"))??;

    run_connected_session(
        &mut socket,
        config,
        client_key,
        coordinator,
        effects,
        backoff,
        runtime_metrics,
    )
    .await
}

async fn run_connected_session<S: SsapSocket>(
    socket: &mut S,
    config: &DaemonConfig,
    client_key: &str,
    coordinator: &CoordinatorHandle,
    effects: &mut EffectReceivers,
    backoff: &mut ReconnectBackoff,
    runtime_metrics: &RuntimeMetrics,
) -> Result<(), SsapError> {
    coordinator
        .notify_safety(Event::TransportRegistering)
        .await
        .map_err(|_| SsapError::CoordinatorClosed)?;
    send_json(socket, codec::registration(client_key)).await?;
    wait_for_registration(socket, config.timeouts.command_ms).await?;
    info!(event = "ssap_registered", client_key_present = true);

    send_json(socket, codec::subscription()).await?;
    let subscription = wait_for_id(
        socket,
        codec::CURRENT_APP_SUBSCRIPTION_ID,
        config.timeouts.command_ms,
        coordinator,
        &config.inputs,
    )
    .await?;
    let _ = codec::successful_payload(&subscription)?;
    coordinator
        .notify_safety(Event::TransportSubscribed)
        .await
        .map_err(|_| SsapError::CoordinatorClosed)?;
    info!(event = "ssap_subscribed", topic = "foregroundApp");

    let mut next_id = 1u64;
    set_multiview(socket, &mut next_id, false, config, coordinator).await?;
    let switch_epoch = coordinator.snapshot().switch_epoch;
    let (input, signals) = observe(socket, &mut next_id, config, coordinator).await?;
    coordinator
        .notify_safety(Event::TransportSynchronized {
            mode: TvMode::Fullscreen,
            input,
            signals,
        })
        .await
        .map_err(|_| SsapError::CoordinatorClosed)?;
    backoff.synchronized();
    runtime_metrics.record_synchronized();
    info!(event = "ssap_synchronized", switch_epoch);

    let mut keepalive = tokio::time::interval(Duration::from_millis(config.timeouts.keepalive_ms));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pending_keepalive_since = None;
    let mut in_flight = InFlightOperations::default();
    loop {
        let next_deadline = in_flight.next_deadline();
        tokio::select! {
            biased;
            effect = effects.safety.recv() => {
                let Some(effect) = effect else { return Ok(()); };
                start_effect(
                    socket,
                    &mut next_id,
                    &mut in_flight,
                    config,
                    coordinator,
                    effect,
                )
                .await?;
            }
            message = socket.read_message() => {
                let message = message?;
                let decoded = decode_message(socket, message).await?;
                pending_keepalive_since = None;
                if let Some(value) = decoded {
                    handle_incoming_message(
                        socket,
                        &mut next_id,
                        &mut in_flight,
                        value,
                        config,
                        coordinator,
                    )
                    .await?;
                }
            }
            _ = async {
                if let Some(deadline) = next_deadline {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if next_deadline.is_some() => {
                for expired in in_flight.take_expired(Instant::now()) {
                    warn!(
                        event = "ssap_request_timeout",
                        switch_epoch = expired.switch_epoch,
                        operation = expired.kind.name(),
                        "in-flight SSAP operation timed out"
                    );
                    coordinator
                        .notify_safety(Event::CommandFailed {
                            switch_epoch: expired.switch_epoch,
                            reason: SsapError::Timeout(expired.kind.timeout_label())
                                .public_reason()
                                .to_string(),
                        })
                        .await
                        .map_err(|_| SsapError::CoordinatorClosed)?;
                }
            }
            effect = effects.ordinary.recv() => {
                let Some(effect) = effect else { return Ok(()); };
                start_effect(
                    socket,
                    &mut next_id,
                    &mut in_flight,
                    config,
                    coordinator,
                    effect,
                )
                .await?;
            }
            _ = keepalive.tick() => {
                if pending_keepalive_since.is_some_and(|started: Instant| {
                    started.elapsed()
                        >= Duration::from_millis(config.timeouts.keepalive_timeout_ms)
                }) {
                    return Err(SsapError::Timeout("keepalive"));
                }
                if pending_keepalive_since.is_none() {
                    socket.write_message(Message::Ping(Vec::new().into())).await?;
                    pending_keepalive_since = Some(Instant::now());
                }
            }
        }
    }
}

#[derive(Default)]
struct InFlightOperations {
    next_op_id: u64,
    ops: BTreeMap<u64, PendingOperation>,
    by_request_id: BTreeMap<String, u64>,
}

struct PendingOperation {
    switch_epoch: u64,
    deadline: Instant,
    is_safety: bool,
    kind: PendingOperationKind,
}

enum PendingOperationKind {
    SetInput {
        target: Host,
        request_id: String,
    },
    Observe {
        mode: TvMode,
        current_app_id: String,
        inputs_id: String,
        current_app: Option<Value>,
        inputs: Option<Value>,
    },
    SetMultiViewCreate {
        enabled: bool,
        request_id: String,
    },
    SetMultiViewClose {
        enabled: bool,
        request_id: String,
    },
}

impl PendingOperationKind {
    fn name(&self) -> &'static str {
        match self {
            Self::SetInput { .. } => "set_input",
            Self::Observe { .. } => "observe",
            Self::SetMultiViewCreate { .. } => "set_multiview_create",
            Self::SetMultiViewClose { .. } => "set_multiview_close",
        }
    }

    fn timeout_label(&self) -> &'static str {
        match self {
            Self::Observe { .. } => "observation",
            Self::SetInput { .. }
            | Self::SetMultiViewCreate { .. }
            | Self::SetMultiViewClose { .. } => "response",
        }
    }
}

impl InFlightOperations {
    fn alloc_op_id(&mut self) -> u64 {
        let id = self.next_op_id;
        self.next_op_id = self.next_op_id.saturating_add(1);
        id
    }

    fn insert_set_input(
        &mut self,
        request_id: String,
        switch_epoch: u64,
        target: Host,
        is_safety: bool,
        deadline: Instant,
    ) {
        let op_id = self.alloc_op_id();
        self.by_request_id.insert(request_id.clone(), op_id);
        self.ops.insert(
            op_id,
            PendingOperation {
                switch_epoch,
                deadline,
                is_safety,
                kind: PendingOperationKind::SetInput { target, request_id },
            },
        );
    }

    fn insert_observe(
        &mut self,
        current_app_id: String,
        inputs_id: String,
        switch_epoch: u64,
        mode: TvMode,
        deadline: Instant,
    ) {
        let op_id = self.alloc_op_id();
        self.by_request_id.insert(current_app_id.clone(), op_id);
        self.by_request_id.insert(inputs_id.clone(), op_id);
        self.ops.insert(
            op_id,
            PendingOperation {
                switch_epoch,
                deadline,
                is_safety: false,
                kind: PendingOperationKind::Observe {
                    mode,
                    current_app_id,
                    inputs_id,
                    current_app: None,
                    inputs: None,
                },
            },
        );
    }

    fn insert_multiview_create(
        &mut self,
        request_id: String,
        enabled: bool,
        switch_epoch: u64,
        deadline: Instant,
    ) {
        let op_id = self.alloc_op_id();
        self.by_request_id.insert(request_id.clone(), op_id);
        self.ops.insert(
            op_id,
            PendingOperation {
                switch_epoch,
                deadline,
                is_safety: false,
                kind: PendingOperationKind::SetMultiViewCreate {
                    enabled,
                    request_id,
                },
            },
        );
    }

    fn insert_multiview_close(
        &mut self,
        request_id: String,
        enabled: bool,
        switch_epoch: u64,
        deadline: Instant,
    ) {
        let op_id = self.alloc_op_id();
        self.by_request_id.insert(request_id.clone(), op_id);
        self.ops.insert(
            op_id,
            PendingOperation {
                switch_epoch,
                deadline,
                is_safety: false,
                kind: PendingOperationKind::SetMultiViewClose {
                    enabled,
                    request_id,
                },
            },
        );
    }

    fn remove_op(&mut self, op_id: u64) -> Option<PendingOperation> {
        let op = self.ops.remove(&op_id)?;
        match &op.kind {
            PendingOperationKind::SetInput { request_id, .. }
            | PendingOperationKind::SetMultiViewCreate { request_id, .. }
            | PendingOperationKind::SetMultiViewClose { request_id, .. } => {
                self.by_request_id.remove(request_id);
            }
            PendingOperationKind::Observe {
                current_app_id,
                inputs_id,
                ..
            } => {
                self.by_request_id.remove(current_app_id);
                self.by_request_id.remove(inputs_id);
            }
        }
        Some(op)
    }

    fn evict_superseded_ordinary(&mut self, switch_epoch: u64) {
        let superseded: Vec<u64> = self
            .ops
            .iter()
            .filter_map(|(&op_id, op)| {
                (!op.is_safety && op.switch_epoch < switch_epoch).then_some(op_id)
            })
            .collect();
        for op_id in superseded {
            if let Some(evicted) = self.remove_op(op_id) {
                debug!(
                    event = "ssap_request_evicted",
                    evicted_switch_epoch = evicted.switch_epoch,
                    superseding_switch_epoch = switch_epoch,
                    operation = evicted.kind.name(),
                    "evicted superseded ordinary SSAP operation"
                );
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.ops.values().map(|op| op.deadline).min()
    }

    fn take_expired(&mut self, now: Instant) -> Vec<PendingOperation> {
        let expired_ids: Vec<u64> = self
            .ops
            .iter()
            .filter_map(|(&op_id, op)| (op.deadline <= now).then_some(op_id))
            .collect();
        expired_ids
            .into_iter()
            .filter_map(|op_id| self.remove_op(op_id))
            .collect()
    }
}

async fn start_effect<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    in_flight: &mut InFlightOperations,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
    effect: Effect,
) -> Result<(), SsapError> {
    match effect {
        Effect::SetInput {
            target,
            switch_epoch,
            fallback,
        } => {
            if fallback {
                in_flight.evict_superseded_ordinary(switch_epoch);
            }
            let Some(input_id) = config.input_for(target) else {
                coordinator
                    .notify_safety(Event::CommandFailed {
                        switch_epoch,
                        reason: format!("display_route_missing:{target}"),
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?;
                return Ok(());
            };
            let request_id = next_request_id(next_id);
            send_json(
                socket,
                codec::request(&request_id, codec::SET_INPUT, json!({"inputId": input_id})),
            )
            .await?;
            in_flight.insert_set_input(
                request_id,
                switch_epoch,
                target,
                fallback,
                Instant::now() + Duration::from_millis(config.timeouts.command_ms),
            );
        }
        Effect::Observe { switch_epoch } => {
            let snapshot = coordinator.snapshot();
            let mode = match snapshot.pending_multiview {
                Some(true) => TvMode::Multiview,
                Some(false) => TvMode::Fullscreen,
                None => snapshot.tv_mode,
            };
            let current_app_id = next_request_id(next_id);
            let inputs_id = next_request_id(next_id);
            send_json(
                socket,
                codec::request(&current_app_id, codec::GET_CURRENT_APP, json!({})),
            )
            .await?;
            send_json(
                socket,
                codec::request(&inputs_id, codec::GET_INPUTS, json!({})),
            )
            .await?;
            in_flight.insert_observe(
                current_app_id,
                inputs_id,
                switch_epoch,
                mode,
                Instant::now() + Duration::from_millis(config.timeouts.observation_ms),
            );
        }
        Effect::SetMultiView {
            enabled,
            switch_epoch,
        } => {
            let request_id = next_request_id(next_id);
            send_json(
                socket,
                codec::request(
                    &request_id,
                    codec::CREATE_ALERT,
                    multiview_create_alert_payload(enabled),
                ),
            )
            .await?;
            in_flight.insert_multiview_create(
                request_id,
                enabled,
                switch_epoch,
                Instant::now() + Duration::from_millis(config.timeouts.command_ms),
            );
        }
        Effect::Wake { target, .. } => {
            let result = match config.wake_on_lan.get(&target) {
                Some(mac) => send_wake_packet(mac).await,
                None => Err(SsapError::MissingWakeAddress(target)),
            };
            match result {
                Ok(()) => info!(event = "wake_sent", target = %target),
                Err(wake_error) if wake_error.recoverable_command_error() => {
                    warn!(event = "wake_failed", target = %target, error = %wake_error);
                    let switch_epoch = coordinator.snapshot().switch_epoch;
                    coordinator
                        .notify_safety(Event::CommandFailed {
                            switch_epoch,
                            reason: wake_error.public_reason().to_string(),
                        })
                        .await
                        .map_err(|_| SsapError::CoordinatorClosed)?;
                }
                Err(wake_error) => return Err(wake_error),
            }
        }
    }
    Ok(())
}

async fn handle_incoming_message<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    in_flight: &mut InFlightOperations,
    value: Value,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
) -> Result<(), SsapError> {
    let Some(response_id) = codec::response_id(&value).map(str::to_owned) else {
        return handle_unsolicited(value, coordinator, &config.inputs).await;
    };
    let Some(&op_id) = in_flight.by_request_id.get(&response_id) else {
        return handle_unsolicited(value, coordinator, &config.inputs).await;
    };

    let is_observe = matches!(
        in_flight.ops.get(&op_id).map(|op| &op.kind),
        Some(PendingOperationKind::Observe { .. })
    );
    if is_observe {
        in_flight.by_request_id.remove(&response_id);
        match codec::successful_payload(&value) {
            Ok(payload) => {
                let payload = payload.clone();
                let ready = {
                    let op = in_flight
                        .ops
                        .get_mut(&op_id)
                        .expect("in-flight observe op present");
                    match &mut op.kind {
                        PendingOperationKind::Observe {
                            current_app_id,
                            inputs_id,
                            current_app,
                            inputs,
                            ..
                        } => {
                            if response_id == *current_app_id && current_app.is_none() {
                                *current_app = Some(payload);
                            } else if response_id == *inputs_id && inputs.is_none() {
                                *inputs = Some(payload);
                            }
                            current_app.is_some() && inputs.is_some()
                        }
                        _ => unreachable!("checked observe variant above"),
                    }
                };
                if ready {
                    let op = in_flight
                        .remove_op(op_id)
                        .expect("in-flight observe op present");
                    let PendingOperationKind::Observe {
                        mode,
                        current_app: Some(current_app),
                        inputs: Some(inputs),
                        ..
                    } = op.kind
                    else {
                        unreachable!("observe payload fields verified present");
                    };
                    let parsed = (|| -> Result<_, codec::CodecError> {
                        Ok((
                            codec::parse_current_input(&current_app, &config.inputs)?,
                            codec::parse_signals(&inputs, &config.inputs)?,
                        ))
                    })();
                    match parsed {
                        Ok((input, signals)) => coordinator
                            .notify_safety(Event::Observation {
                                switch_epoch: op.switch_epoch,
                                mode,
                                input,
                                signals,
                            })
                            .await
                            .map_err(|_| SsapError::CoordinatorClosed)?,
                        Err(codec_error) => coordinator
                            .notify_safety(Event::CommandFailed {
                                switch_epoch: op.switch_epoch,
                                reason: SsapError::Codec(codec_error).public_reason().to_string(),
                            })
                            .await
                            .map_err(|_| SsapError::CoordinatorClosed)?,
                    }
                }
            }
            Err(codec_error) => {
                let op = in_flight
                    .remove_op(op_id)
                    .expect("in-flight observe op present");
                coordinator
                    .notify_safety(Event::CommandFailed {
                        switch_epoch: op.switch_epoch,
                        reason: SsapError::Codec(codec_error).public_reason().to_string(),
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?;
            }
        }
        return Ok(());
    }

    let op = in_flight.remove_op(op_id).expect("in-flight op present");
    match op.kind {
        PendingOperationKind::SetInput { target, .. } => match codec::successful_payload(&value) {
            Ok(_) => coordinator
                .notify_safety(Event::CommandAcknowledged {
                    switch_epoch: op.switch_epoch,
                    target,
                })
                .await
                .map_err(|_| SsapError::CoordinatorClosed)?,
            Err(codec_error) => coordinator
                .notify_safety(Event::CommandFailed {
                    switch_epoch: op.switch_epoch,
                    reason: SsapError::Codec(codec_error).public_reason().to_string(),
                })
                .await
                .map_err(|_| SsapError::CoordinatorClosed)?,
        },
        PendingOperationKind::SetMultiViewCreate { enabled, .. } => {
            let alert_id = codec::successful_payload(&value).and_then(|created| {
                created
                    .get("alertId")
                    .cloned()
                    .ok_or(codec::CodecError::MissingField("alertId"))
            });
            match alert_id {
                Ok(alert_id) => {
                    let close_id = next_request_id(next_id);
                    send_json(
                        socket,
                        codec::request(&close_id, codec::CLOSE_ALERT, json!({"alertId": alert_id})),
                    )
                    .await?;
                    in_flight.insert_multiview_close(
                        close_id,
                        enabled,
                        op.switch_epoch,
                        Instant::now() + Duration::from_millis(config.timeouts.command_ms),
                    );
                }
                Err(codec_error) => coordinator
                    .notify_safety(Event::CommandFailed {
                        switch_epoch: op.switch_epoch,
                        reason: SsapError::Codec(codec_error).public_reason().to_string(),
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
            }
        }
        PendingOperationKind::SetMultiViewClose { enabled, .. } => {
            match codec::successful_payload(&value) {
                Ok(_) => coordinator
                    .notify_safety(Event::MultiViewAcknowledged {
                        switch_epoch: op.switch_epoch,
                        enabled,
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
                Err(codec_error) => coordinator
                    .notify_safety(Event::CommandFailed {
                        switch_epoch: op.switch_epoch,
                        reason: SsapError::Codec(codec_error).public_reason().to_string(),
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
            }
        }
        PendingOperationKind::Observe { .. } => unreachable!("observe handled above"),
    }
    Ok(())
}

fn multiview_create_alert_payload(enabled: bool) -> Value {
    let value = if enabled { "on" } else { "off" };
    let luna_uri = "luna://com.webos.settingsservice/setSystemSettings";
    let params = json!({
        "category": "commercial",
        "settings": {"splitscreenEnable": value}
    });
    let action = json!({"uri": luna_uri, "params": params.clone()});
    json!({
        "message": " ",
        "buttons": [{"label": "", "onClick": luna_uri, "params": params}],
        "onclose": action.clone(),
        "onfail": action,
    })
}

async fn set_multiview<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    enabled: bool,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
) -> Result<(), SsapError> {
    let created = request_payload(
        socket,
        next_id,
        codec::CREATE_ALERT,
        multiview_create_alert_payload(enabled),
        config.timeouts.command_ms,
        coordinator,
        &config.inputs,
    )
    .await?;
    let alert_id = created
        .get("alertId")
        .cloned()
        .ok_or(codec::CodecError::MissingField("alertId"))?;
    request_payload(
        socket,
        next_id,
        codec::CLOSE_ALERT,
        json!({"alertId": alert_id}),
        config.timeouts.command_ms,
        coordinator,
        &config.inputs,
    )
    .await?;
    Ok(())
}

async fn observe<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
) -> Result<(Option<Host>, BTreeMap<Host, bool>), SsapError> {
    let current_app_id = next_request_id(next_id);
    let inputs_id = next_request_id(next_id);
    send_json(
        socket,
        codec::request(&current_app_id, codec::GET_CURRENT_APP, json!({})),
    )
    .await?;
    send_json(
        socket,
        codec::request(&inputs_id, codec::GET_INPUTS, json!({})),
    )
    .await?;

    let (current_app, inputs) = tokio::time::timeout(
        Duration::from_millis(config.timeouts.observation_ms),
        async {
            let mut current_app = None;
            let mut inputs = None;
            loop {
                let value = receive_json(socket).await?;
                match codec::response_id(&value) {
                    Some(id) if id == current_app_id && current_app.is_none() => {
                        current_app = Some(codec::successful_payload(&value)?.clone());
                    }
                    Some(id) if id == inputs_id && inputs.is_none() => {
                        inputs = Some(codec::successful_payload(&value)?.clone());
                    }
                    _ => handle_unsolicited(value, coordinator, &config.inputs).await?,
                }
                match (current_app, inputs) {
                    (Some(current_app), Some(inputs)) => {
                        return Ok::<_, SsapError>((current_app, inputs));
                    }
                    (app, inp) => {
                        current_app = app;
                        inputs = inp;
                    }
                }
            }
        },
    )
    .await
    .map_err(|_| SsapError::Timeout("observation"))??;

    Ok((
        codec::parse_current_input(&current_app, &config.inputs)?,
        codec::parse_signals(&inputs, &config.inputs)?,
    ))
}

fn next_request_id(next_id: &mut u64) -> String {
    let id = format!("request-{}", *next_id);
    *next_id = next_id.saturating_add(1);
    id
}

async fn request_payload<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    uri: &str,
    payload: Value,
    timeout_ms: u64,
    coordinator: &CoordinatorHandle,
    inputs: &BTreeMap<Host, String>,
) -> Result<Value, SsapError> {
    let id = next_request_id(next_id);
    send_json(socket, codec::request(&id, uri, payload)).await?;
    let response = wait_for_id(socket, &id, timeout_ms, coordinator, inputs).await?;
    Ok(codec::successful_payload(&response)?.clone())
}

async fn wait_for_registration<S: SsapSocket>(
    socket: &mut S,
    timeout_ms: u64,
) -> Result<(), SsapError> {
    tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        loop {
            let value = receive_json(socket).await?;
            if codec::registered_client_key(&value)?.is_some() {
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| SsapError::Timeout("registration"))?
}

async fn wait_for_id<S: SsapSocket>(
    socket: &mut S,
    expected_id: &str,
    timeout_ms: u64,
    coordinator: &CoordinatorHandle,
    inputs: &BTreeMap<Host, String>,
) -> Result<Value, SsapError> {
    tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        loop {
            let value = receive_json(socket).await?;
            if codec::response_id(&value) == Some(expected_id) {
                return Ok(value);
            }
            handle_unsolicited(value, coordinator, inputs).await?;
        }
    })
    .await
    .map_err(|_| SsapError::Timeout("response"))?
}

async fn handle_unsolicited(
    value: Value,
    coordinator: &CoordinatorHandle,
    inputs: &BTreeMap<Host, String>,
) -> Result<(), SsapError> {
    if codec::response_id(&value) == Some(codec::CURRENT_APP_SUBSCRIPTION_ID) {
        let payload = codec::successful_payload(&value)?;
        let mode = coordinator.snapshot().tv_mode;
        let input = codec::parse_current_input(payload, inputs)?;
        coordinator
            .notify_safety(Event::SubscriptionObserved { mode, input })
            .await
            .map_err(|_| SsapError::CoordinatorClosed)?;
    } else {
        debug!(message = %value, "unmatched SSAP message");
    }
    Ok(())
}

async fn send_json<S: SsapSocket>(socket: &mut S, value: Value) -> Result<(), SsapError> {
    socket
        .write_message(Message::Text(value.to_string().into()))
        .await
}

async fn receive_json<S: SsapSocket>(socket: &mut S) -> Result<Value, SsapError> {
    loop {
        let message = socket.read_message().await?;
        if let Some(value) = decode_message(socket, message).await? {
            return Ok(value);
        }
    }
}

async fn decode_message<S: SsapSocket>(
    socket: &mut S,
    message: Message,
) -> Result<Option<Value>, SsapError> {
    match message {
        Message::Text(text) => Ok(Some(serde_json::from_str(&text)?)),
        Message::Binary(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Message::Ping(payload) => {
            socket.write_message(Message::Pong(payload)).await?;
            Ok(None)
        }
        Message::Pong(_) | Message::Frame(_) => Ok(None),
        Message::Close(_) => Err(SsapError::Closed),
    }
}

async fn send_wake_packet(mac: &str) -> Result<(), SsapError> {
    let bytes = parse_mac(mac)?;
    let mut packet = [0xffu8; 102];
    for chunk in packet[6..].chunks_exact_mut(6) {
        chunk.copy_from_slice(&bytes);
    }
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    socket
        .send_to(&packet, SocketAddr::from((Ipv4Addr::BROADCAST, 9)))
        .await?;
    Ok(())
}

fn parse_mac(mac: &str) -> Result<[u8; 6], SsapError> {
    let parts = mac.split(':').collect::<Vec<_>>();
    if parts.len() != 6 {
        return Err(SsapError::InvalidMacAddress);
    }
    let mut bytes = [0u8; 6];
    for (output, part) in bytes.iter_mut().zip(parts) {
        *output = u8::from_str_radix(part, 16).map_err(|_| SsapError::InvalidMacAddress)?;
    }
    Ok(bytes)
}

#[derive(Debug, Error)]
enum SsapError {
    #[error("TLS configuration failed: {0}")]
    Tls(#[from] native_tls::Error),
    #[error("WebSocket transport failed: {0}")]
    WebSocket(#[from] tungstenite::Error),
    #[error("SSAP JSON failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("SSAP protocol failed: {0}")]
    Codec(#[from] codec::CodecError),
    #[error("SSAP {0} timed out")]
    Timeout(&'static str),
    #[error("SSAP socket closed")]
    Closed,
    #[error("coordinator closed")]
    CoordinatorClosed,
    #[error("wake address missing for {0}")]
    MissingWakeAddress(Host),
    #[error("invalid Wake-on-LAN MAC address")]
    InvalidMacAddress,
    #[error("Wake-on-LAN I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

impl SsapError {
    fn recoverable_command_error(&self) -> bool {
        matches!(
            self,
            Self::Codec(_) | Self::MissingWakeAddress(_) | Self::InvalidMacAddress
        )
    }

    fn public_reason(&self) -> &'static str {
        match self {
            Self::Tls(_) => "tls_configuration",
            Self::WebSocket(_) => "websocket_transport",
            Self::Json(_) => "invalid_ssap_json",
            Self::Codec(_) => "ssap_command_failed",
            Self::Timeout(_) => "ssap_timeout",
            Self::Closed => "ssap_closed",
            Self::CoordinatorClosed => "coordinator_closed",
            Self::MissingWakeAddress(_) => "wake_address_missing",
            Self::InvalidMacAddress => "wake_address_invalid",
            Self::Io(_) => "wake_io_failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        coordinator,
        domain::{ProtocolPhase, ProtocolState},
        protocol::{Event, ProtocolTiming},
    };
    use std::{collections::VecDeque, future::pending};

    enum ReadStep {
        Message(Message),
        Delayed(Duration, Message),
        Pending,
    }

    #[derive(Default)]
    struct ScriptedSocket {
        incoming: VecDeque<ReadStep>,
        sent: Vec<Message>,
        sent_on_first_read: Option<usize>,
    }

    impl ScriptedSocket {
        fn new(incoming: impl IntoIterator<Item = Message>) -> Self {
            Self {
                incoming: incoming.into_iter().map(ReadStep::Message).collect(),
                sent: Vec::new(),
                sent_on_first_read: None,
            }
        }
    }

    impl SsapSocket for ScriptedSocket {
        async fn write_message(&mut self, message: Message) -> Result<(), SsapError> {
            self.sent.push(message);
            Ok(())
        }

        async fn read_message(&mut self) -> Result<Message, SsapError> {
            self.sent_on_first_read.get_or_insert(self.sent.len());
            if matches!(self.incoming.front(), Some(ReadStep::Pending)) {
                return pending().await;
            }
            match self.incoming.pop_front() {
                Some(ReadStep::Message(message)) => Ok(message),
                Some(ReadStep::Delayed(delay, message)) => {
                    tokio::time::sleep(delay).await;
                    Ok(message)
                }
                Some(ReadStep::Pending) => unreachable!("pending step handled above"),
                None => Err(SsapError::Closed),
            }
        }
    }

    struct DelayedRttSocket {
        rtt: Duration,
        responses: VecDeque<Message>,
        in_flight: VecDeque<(Instant, Message)>,
        sent: Vec<Message>,
    }

    impl DelayedRttSocket {
        fn new(rtt: Duration, responses: impl IntoIterator<Item = Message>) -> Self {
            Self {
                rtt,
                responses: responses.into_iter().collect(),
                in_flight: VecDeque::new(),
                sent: Vec::new(),
            }
        }
    }

    impl SsapSocket for DelayedRttSocket {
        async fn write_message(&mut self, message: Message) -> Result<(), SsapError> {
            self.sent.push(message);
            if let Some(reply) = self.responses.pop_front() {
                self.in_flight.push_back((Instant::now() + self.rtt, reply));
            }
            Ok(())
        }

        async fn read_message(&mut self) -> Result<Message, SsapError> {
            let Some((ready_at, reply)) = self.in_flight.pop_front() else {
                return Err(SsapError::Closed);
            };
            tokio::time::sleep_until(ready_at).await;
            Ok(reply)
        }
    }

    fn test_config() -> DaemonConfig {
        toml::from_str(
            r#"
bind_address = "127.0.0.1:8765"
tv_ip = "192.0.2.10"
server_host = "controller"
controller_token = "test-token"
client_key_path = "/tmp/client-key.sqlite"

[inputs]
controller = "HDMI_4"
right = "HDMI_3"
left = "HDMI_2"
"#,
        )
        .unwrap()
    }

    fn timing(config: &DaemonConfig) -> ProtocolTiming {
        ProtocolTiming {
            command_ms: config.timeouts.command_ms,
            observation_ms: config.timeouts.observation_ms,
            grant_ms: config.timeouts.grant_ms,
            wake_ms: config.timeouts.wake_ms,
            lease_ms: config.timeouts.lease_ms,
            signal_poll_ms: config.timeouts.signal_poll_ms,
        }
    }

    fn text(value: Value) -> Message {
        Message::Text(value.to_string().into())
    }

    fn response(id: &str, payload: Value) -> Message {
        text(json!({"id": id, "type": "response", "payload": payload}))
    }

    fn synchronized_messages() -> [Message; 6] {
        [
            text(json!({
                "type": "registered",
                "payload": {"client-key": "test-key"}
            })),
            response(
                codec::CURRENT_APP_SUBSCRIPTION_ID,
                json!({"subscribed": true}),
            ),
            response(
                "request-1",
                json!({"returnValue": true, "alertId": "multiview-reset"}),
            ),
            response("request-2", json!({"returnValue": true})),
            response(
                "request-3",
                json!({"returnValue": true, "appId": "com.webos.app.hdmi4"}),
            ),
            response(
                "request-4",
                json!({
                    "returnValue": true,
                    "devices": [
                        {"id": "HDMI_2", "hdmiSignalExist": false},
                        {"id": "HDMI_3", "hdmiSignalExist": false},
                        {"id": "HDMI_4", "hdmiSignalExist": true}
                    ]
                }),
            ),
        ]
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_millis(100), async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("condition was not reached");
    }

    async fn confirm_native_capture(coordinator: &CoordinatorHandle) {
        let fence = coordinator.snapshot().native_capture_fence.clone();
        coordinator
            .apply_safety(Event::NativeCaptureReleased { fence })
            .await
            .unwrap();
    }

    #[test]
    fn parses_colon_separated_mac() {
        assert_eq!(
            parse_mac("01:23:45:67:89:ab").unwrap(),
            [0x01, 0x23, 0x45, 0x67, 0x89, 0xab]
        );
    }

    #[test]
    fn rejects_incomplete_mac() {
        assert!(matches!(
            parse_mac("01:23:45"),
            Err(SsapError::InvalidMacAddress)
        ));
    }

    #[test]
    fn reconnect_backoff_resets_after_a_synchronized_session() {
        let mut backoff = ReconnectBackoff::new(1_000, 60_000);
        assert_eq!(backoff.failed(), (1_000, 1));
        assert_eq!(backoff.failed(), (2_000, 2));
        backoff.synchronized();
        assert_eq!(backoff.failed(), (1_000, 1));
    }

    #[tokio::test]
    async fn connected_session_registers_subscribes_and_resynchronizes() {
        let config = test_config();
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        let mut socket = ScriptedSocket::new(synchronized_messages());
        let mut backoff = ReconnectBackoff::new(1_000, 60_000);
        assert_eq!(backoff.failed(), (1_000, 1));
        let result = run_connected_session(
            &mut socket,
            &config,
            "test-key",
            &coordinator,
            &mut effects,
            &mut backoff,
            &RuntimeMetrics::default(),
        )
        .await;

        assert!(matches!(result, Err(SsapError::Closed)));
        wait_until(|| coordinator.snapshot().ready()).await;
        let snapshot = coordinator.snapshot();
        assert!(snapshot.ready());
        assert_eq!(snapshot.observed_input, Some(Host::Controller));
        assert!(snapshot.input_signal[&Host::Controller].present);
        assert_eq!(backoff.failed(), (1_000, 1));
        let sent: Vec<Value> = socket
            .sent
            .iter()
            .map(|message| match message {
                Message::Text(text) => serde_json::from_str(text).unwrap(),
                other => panic!("unexpected outbound message: {other:?}"),
            })
            .collect();
        assert_eq!(sent[0]["id"], "register-0");
        assert_eq!(sent[1]["id"], codec::CURRENT_APP_SUBSCRIPTION_ID);
        assert_eq!(sent[2]["id"], "request-1");
        assert_eq!(sent[2]["uri"], "ssap://system.notifications/createAlert");
        assert_eq!(
            sent[2]["payload"]["onclose"]["uri"],
            "luna://com.webos.settingsservice/setSystemSettings"
        );
        assert_eq!(
            sent[2]["payload"]["onclose"]["params"]["settings"]["splitscreenEnable"],
            "off"
        );
        assert_eq!(sent[3]["id"], "request-2");
        assert_eq!(sent[4]["id"], "request-3");
        assert_eq!(sent[5]["id"], "request-4");
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn disconnected_session_resubscribes_and_resynchronizes_on_next_connection() {
        let config = test_config();
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        let mut backoff = ReconnectBackoff::new(1_000, 60_000);
        let metrics = RuntimeMetrics::default();
        let mut first = ScriptedSocket::new(synchronized_messages());
        assert!(matches!(
            run_connected_session(
                &mut first,
                &config,
                "test-key",
                &coordinator,
                &mut effects,
                &mut backoff,
                &metrics,
            )
            .await,
            Err(SsapError::Closed)
        ));
        wait_until(|| coordinator.snapshot().ready()).await;
        coordinator
            .apply_safety(Event::TransportDisconnected {
                reason: "test disconnect".to_string(),
            })
            .await
            .unwrap();
        assert!(!coordinator.snapshot().ready());
        assert_eq!(backoff.failed(), (1_000, 1));

        let mut second = ScriptedSocket::new(synchronized_messages());
        assert!(matches!(
            run_connected_session(
                &mut second,
                &config,
                "test-key",
                &coordinator,
                &mut effects,
                &mut backoff,
                &metrics,
            )
            .await,
            Err(SsapError::Closed)
        ));
        wait_until(|| coordinator.snapshot().ready()).await;
        assert!(second.sent.iter().any(|message| {
            matches!(message, Message::Text(text) if text.contains(codec::CURRENT_APP_SUBSCRIPTION_ID))
        }));
        assert_eq!(backoff.failed(), (1_000, 1));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn wait_for_id_handles_callback_and_discards_delayed_old_response() {
        let config = test_config();
        let (coordinator, _effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        coordinator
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
        let mut socket = ScriptedSocket::new([
            response(
                codec::CURRENT_APP_SUBSCRIPTION_ID,
                json!({
                    "returnValue": true,
                    "appId": "com.webos.app.hdmi3"
                }),
            ),
            response("request-old", json!({"returnValue": true})),
            response("request-current", json!({"returnValue": true, "value": 7})),
        ]);

        let current = wait_for_id(
            &mut socket,
            "request-current",
            100,
            &coordinator,
            &config.inputs,
        )
        .await
        .unwrap();
        assert_eq!(current["payload"]["value"], 7);
        wait_until(|| coordinator.snapshot().observed_input == Some(Host::Right)).await;
        let snapshot = coordinator.snapshot();
        assert_eq!(snapshot.phase, ProtocolPhase::Idle);
        assert!(!snapshot.fallback_required);
        assert_eq!(snapshot.manual_recovery_target, None);
        assert_eq!(snapshot.keyboard_owner, Host::Controller);
        assert_eq!(snapshot.pointer_owner, Host::Controller);
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn receive_json_replies_to_ping_before_returning_payload() {
        let mut socket = ScriptedSocket::new([
            Message::Ping(vec![1, 2, 3].into()),
            text(json!({"id": "request-1", "payload": {"returnValue": true}})),
        ]);

        let value = receive_json(&mut socket).await.unwrap();
        assert_eq!(value["id"], "request-1");
        assert_eq!(socket.sent, vec![Message::Pong(vec![1, 2, 3].into())]);
    }

    #[tokio::test]
    async fn response_timeout_is_bounded() {
        let config = test_config();
        let (coordinator, _effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        let mut socket = ScriptedSocket {
            incoming: VecDeque::from([ReadStep::Pending]),
            sent: Vec::new(),
            sent_on_first_read: None,
        };

        let result = wait_for_id(&mut socket, "request-1", 1, &coordinator, &config.inputs).await;
        assert!(matches!(result, Err(SsapError::Timeout("response"))));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn keepalive_timeout_terminates_silent_synchronized_session() {
        let mut config = test_config();
        config.timeouts.keepalive_ms = 1;
        config.timeouts.keepalive_timeout_ms = 2;
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        let mut incoming: VecDeque<_> = synchronized_messages()
            .into_iter()
            .map(ReadStep::Message)
            .collect();
        incoming.push_back(ReadStep::Pending);
        let mut socket = ScriptedSocket {
            incoming,
            sent: Vec::new(),
            sent_on_first_read: None,
        };
        let mut backoff = ReconnectBackoff::new(1_000, 60_000);

        let result = run_connected_session(
            &mut socket,
            &config,
            "test-key",
            &coordinator,
            &mut effects,
            &mut backoff,
            &RuntimeMetrics::default(),
        )
        .await;

        assert!(matches!(result, Err(SsapError::Timeout("keepalive"))));
        assert!(socket
            .sent
            .iter()
            .any(|message| matches!(message, Message::Ping(_))));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn observe_pipelines_requests_and_handles_out_of_order_and_unsolicited_frames() {
        let config = test_config();
        let (coordinator, _effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        coordinator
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

        let mut socket = ScriptedSocket::new([
            response(
                codec::CURRENT_APP_SUBSCRIPTION_ID,
                json!({
                    "returnValue": true,
                    "appId": "com.webos.app.hdmi3"
                }),
            ),
            response(
                "request-2",
                json!({
                    "returnValue": true,
                    "devices": [
                        {"id": "HDMI_2", "hdmiSignalExist": false},
                        {"id": "HDMI_3", "hdmiSignalExist": true},
                        {"id": "HDMI_4", "hdmiSignalExist": true}
                    ]
                }),
            ),
            response(
                "request-2",
                json!({
                    "returnValue": true,
                    "devices": []
                }),
            ),
            response(
                "request-1",
                json!({
                    "returnValue": true,
                    "appId": "com.webos.app.hdmi4"
                }),
            ),
        ]);

        let mut next_id = 1u64;
        let (input, signals) = observe(&mut socket, &mut next_id, &config, &coordinator)
            .await
            .unwrap();

        assert_eq!(next_id, 3);
        assert_eq!(socket.sent_on_first_read, Some(2));
        let sent: Vec<Value> = socket
            .sent
            .iter()
            .map(|message| match message {
                Message::Text(text) => serde_json::from_str(text).unwrap(),
                other => panic!("unexpected outbound message: {other:?}"),
            })
            .collect();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["id"], "request-1");
        assert_eq!(sent[0]["uri"], format!("ssap://{}", codec::GET_CURRENT_APP));
        assert_eq!(sent[1]["id"], "request-2");
        assert_eq!(sent[1]["uri"], format!("ssap://{}", codec::GET_INPUTS));

        assert_eq!(input, Some(Host::Controller));
        assert_eq!(signals.get(&Host::Left), Some(&false));
        assert_eq!(signals.get(&Host::Right), Some(&true));
        assert_eq!(signals.get(&Host::Controller), Some(&true));
        wait_until(|| coordinator.snapshot().observed_input == Some(Host::Right)).await;
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn observe_returns_immediately_on_ssap_error_payload() {
        let config = test_config();
        let (coordinator, _effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        let mut socket = ScriptedSocket {
            incoming: VecDeque::from([
                ReadStep::Message(text(json!({
                    "id": "request-2",
                    "type": "error",
                    "error": "500 internal error"
                }))),
                ReadStep::Pending,
            ]),
            sent: Vec::new(),
            sent_on_first_read: None,
        };

        let mut next_id = 1u64;
        let started = Instant::now();
        let result = observe(&mut socket, &mut next_id, &config, &coordinator).await;

        assert!(matches!(
            result,
            Err(SsapError::Codec(codec::CodecError::Command(_)))
        ));
        assert!(started.elapsed() < Duration::from_millis(500));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn observe_enforces_one_shared_observation_timeout() {
        let mut config = test_config();
        config.timeouts.observation_ms = 40;
        let (coordinator, _effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        let mut socket = ScriptedSocket {
            incoming: VecDeque::from([
                ReadStep::Delayed(
                    Duration::from_millis(25),
                    response(
                        "request-1",
                        json!({"returnValue": true, "appId": "com.webos.app.hdmi4"}),
                    ),
                ),
                ReadStep::Delayed(
                    Duration::from_millis(25),
                    response(
                        "request-2",
                        json!({
                            "returnValue": true,
                            "devices": [{"id": "HDMI_4", "hdmiSignalExist": true}]
                        }),
                    ),
                ),
            ]),
            sent: Vec::new(),
            sent_on_first_read: None,
        };

        let mut next_id = 1u64;
        let result = observe(&mut socket, &mut next_id, &config, &coordinator).await;

        assert!(matches!(result, Err(SsapError::Timeout(_))));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn observe_completes_in_one_round_trip_delay_interval() {
        let config = test_config();
        let (coordinator, _effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        let rtt = Duration::from_millis(50);
        let mut socket = DelayedRttSocket::new(
            rtt,
            [
                response(
                    "request-1",
                    json!({"returnValue": true, "appId": "com.webos.app.hdmi4"}),
                ),
                response(
                    "request-2",
                    json!({
                        "returnValue": true,
                        "devices": [
                            {"id": "HDMI_2", "hdmiSignalExist": false},
                            {"id": "HDMI_3", "hdmiSignalExist": false},
                            {"id": "HDMI_4", "hdmiSignalExist": true}
                        ]
                    }),
                ),
            ],
        );

        let mut next_id = 1u64;
        let started = Instant::now();
        let (input, signals) = observe(&mut socket, &mut next_id, &config, &coordinator)
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(input, Some(Host::Controller));
        assert_eq!(signals.get(&Host::Controller), Some(&true));
        assert!(
            elapsed >= rtt && elapsed < rtt + Duration::from_millis(40),
            "expected one RTT (~{}ms), got {:?}",
            rtt.as_millis(),
            elapsed
        );
        coordinator_task.abort();
    }

    struct ChannelSocket {
        incoming: tokio::sync::mpsc::UnboundedReceiver<Message>,
        outbound: tokio::sync::mpsc::UnboundedSender<Message>,
    }

    impl ChannelSocket {
        fn pair() -> (
            Self,
            tokio::sync::mpsc::UnboundedSender<Message>,
            tokio::sync::mpsc::UnboundedReceiver<Message>,
        ) {
            let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
            let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
            (
                Self {
                    incoming: in_rx,
                    outbound: out_tx,
                },
                in_tx,
                out_rx,
            )
        }
    }

    impl SsapSocket for ChannelSocket {
        async fn write_message(&mut self, message: Message) -> Result<(), SsapError> {
            self.outbound.send(message).map_err(|_| SsapError::Closed)
        }

        async fn read_message(&mut self) -> Result<Message, SsapError> {
            self.incoming.recv().await.ok_or(SsapError::Closed)
        }
    }

    async fn recv_json_frame(
        outbound: &mut tokio::sync::mpsc::UnboundedReceiver<Message>,
    ) -> Value {
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                match outbound.recv().await.expect("outbound channel closed") {
                    Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                    Message::Ping(_) | Message::Pong(_) => continue,
                    other => panic!("unexpected outbound message: {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for outbound JSON frame")
    }

    async fn spawn_synchronized_session_with_timing(
        config: DaemonConfig,
        protocol_timing: ProtocolTiming,
    ) -> (
        CoordinatorHandle,
        tokio::sync::mpsc::UnboundedSender<Message>,
        tokio::sync::mpsc::UnboundedReceiver<Message>,
        JoinHandle<Result<(), SsapError>>,
        JoinHandle<()>,
    ) {
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            protocol_timing,
            16,
            8,
        );
        confirm_native_capture(&coordinator).await;
        let (mut socket, incoming_tx, mut outbound_rx) = ChannelSocket::pair();
        for message in synchronized_messages() {
            incoming_tx.send(message).unwrap();
        }
        let session_coordinator = coordinator.clone();
        let session_task = tokio::spawn(async move {
            let mut backoff = ReconnectBackoff::new(1_000, 60_000);
            run_connected_session(
                &mut socket,
                &config,
                "test-key",
                &session_coordinator,
                &mut effects,
                &mut backoff,
                &RuntimeMetrics::default(),
            )
            .await
        });

        // Drain the 6 startup frames: register, subscribe, createAlert, closeAlert,
        // getForegroundAppInfo, getExternalInputList.
        for _ in 0..6 {
            let _ = recv_json_frame(&mut outbound_rx).await;
        }
        wait_until(|| coordinator.snapshot().ready()).await;

        (
            coordinator,
            incoming_tx,
            outbound_rx,
            session_task,
            coordinator_task,
        )
    }

    async fn spawn_synchronized_session(
        config: DaemonConfig,
    ) -> (
        CoordinatorHandle,
        tokio::sync::mpsc::UnboundedSender<Message>,
        tokio::sync::mpsc::UnboundedReceiver<Message>,
        JoinHandle<Result<(), SsapError>>,
        JoinHandle<()>,
    ) {
        let protocol_timing = timing(&config);
        spawn_synchronized_session_with_timing(config, protocol_timing).await
    }

    async fn mark_right_peer_ready(coordinator: &CoordinatorHandle, session_epoch: u64) {
        use crate::domain::PeerReadiness;
        coordinator
            .apply(Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: PeerReadiness {
                    online: true,
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch,
                    observed_at_ms: 0,
                },
            })
            .await
            .unwrap();
    }

    async fn start_enter_right(coordinator: &CoordinatorHandle, request_id: &str) {
        use crate::domain::LeaseIdentity;
        coordinator
            .apply(Event::CreateEnter {
                request_id: request_id.to_string(),
                client_id: "client-1".to_string(),
                target: Host::Right,
                lease: LeaseIdentity {
                    lease_id: "lease-1".to_string(),
                    lease_epoch: 1,
                    peer_session_epoch: 7,
                    expires_at_ms: 60_000,
                },
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn safety_set_input_preempts_stalled_observe_under_10ms() {
        let mut config = test_config();
        config.timeouts.observation_ms = 5_000;
        config.timeouts.command_ms = 10_000;
        config.timeouts.keepalive_ms = 60_000;
        let (coordinator, incoming_tx, mut outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session(config).await;

        mark_right_peer_ready(&coordinator, 7).await;
        start_enter_right(&coordinator, "enter-1").await;

        // First outbound frame is SetInput -> HDMI_3; acknowledge it so coordinator issues Observe.
        let set_input = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(set_input["uri"], format!("ssap://{}", codec::SET_INPUT));
        let set_input_id = set_input["id"].as_str().unwrap().to_string();
        incoming_tx
            .send(response(&set_input_id, json!({"returnValue": true})))
            .unwrap();

        // Wait until both pipelined Observe frames are written, then intentionally stall them.
        let obs_app = recv_json_frame(&mut outbound_rx).await;
        let obs_inputs = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(obs_app["uri"], format!("ssap://{}", codec::GET_CURRENT_APP));
        assert_eq!(obs_inputs["uri"], format!("ssap://{}", codec::GET_INPUTS));
        let obs_app_id = obs_app["id"].as_str().unwrap().to_string();
        let obs_inputs_id = obs_inputs["id"].as_str().unwrap().to_string();

        // Trigger safety fallback while Observe is stalled on its 5,000 ms timeout.
        let started = Instant::now();
        coordinator
            .apply_safety(Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: crate::domain::PeerReadiness::default(),
            })
            .await
            .unwrap();

        let fallback_frame = recv_json_frame(&mut outbound_rx).await;
        let elapsed = started.elapsed();
        assert_eq!(
            fallback_frame["uri"],
            format!("ssap://{}", codec::SET_INPUT)
        );
        assert_eq!(fallback_frame["payload"]["inputId"], "HDMI_4");
        assert!(
            elapsed < Duration::from_millis(10),
            "safety fallback SetInput took {:?} while Observe was stalled",
            elapsed
        );

        // Late responses for the evicted Observe must be discarded without disturbing fallback.
        incoming_tx
            .send(response(
                &obs_app_id,
                json!({"returnValue": true, "appId": "com.webos.app.hdmi3"}),
            ))
            .unwrap();
        incoming_tx
            .send(response(
                &obs_inputs_id,
                json!({
                    "returnValue": true,
                    "devices": [{"id": "HDMI_3", "hdmiSignalExist": true}]
                }),
            ))
            .unwrap();

        // Complete the safety fallback cleanly on the same live session.
        let fallback_id = fallback_frame["id"].as_str().unwrap().to_string();
        incoming_tx
            .send(response(&fallback_id, json!({"returnValue": true})))
            .unwrap();
        let verify_app = recv_json_frame(&mut outbound_rx).await;
        let verify_inputs = recv_json_frame(&mut outbound_rx).await;
        incoming_tx
            .send(response(
                verify_app["id"].as_str().unwrap(),
                json!({"returnValue": true, "appId": "com.webos.app.hdmi4"}),
            ))
            .unwrap();
        incoming_tx
            .send(response(
                verify_inputs["id"].as_str().unwrap(),
                json!({
                    "returnValue": true,
                    "devices": [{"id": "HDMI_4", "hdmiSignalExist": true}]
                }),
            ))
            .unwrap();

        wait_until(|| {
            let s = coordinator.snapshot();
            s.phase == ProtocolPhase::Idle && !s.fallback_required
        })
        .await;

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn safety_set_input_preempts_stalled_multiview_under_10ms() {
        let mut config = test_config();
        config.timeouts.command_ms = 10_000;
        config.timeouts.keepalive_ms = 60_000;
        let (coordinator, incoming_tx, mut outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session(config).await;

        coordinator
            .apply(Event::MultiViewRequested { enabled: true })
            .await
            .unwrap();
        let create_alert = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            create_alert["uri"],
            format!("ssap://{}", codec::CREATE_ALERT)
        );
        let create_alert_id = create_alert["id"].as_str().unwrap().to_string();
        let multiview_epoch = coordinator.snapshot().switch_epoch;

        // Preempt stalled 2-RTT SetMultiView (would otherwise block up to 20,000 ms).
        let started = Instant::now();
        coordinator
            .apply_safety(Event::CommandFailed {
                switch_epoch: multiview_epoch,
                reason: "safety_preempt".to_string(),
            })
            .await
            .unwrap();

        let fallback_frame = recv_json_frame(&mut outbound_rx).await;
        let elapsed = started.elapsed();
        assert_eq!(
            fallback_frame["uri"],
            format!("ssap://{}", codec::SET_INPUT)
        );
        assert_eq!(fallback_frame["payload"]["inputId"], "HDMI_4");
        assert!(
            elapsed < Duration::from_millis(10),
            "safety fallback SetInput took {:?} while SetMultiView was stalled",
            elapsed
        );

        // Late createAlert reply must be evicted and must NOT emit closeAlert.
        incoming_tx
            .send(response(
                &create_alert_id,
                json!({"returnValue": true, "alertId": "stale-alert"}),
            ))
            .unwrap();
        let fallback_id = fallback_frame["id"].as_str().unwrap().to_string();
        incoming_tx
            .send(response(&fallback_id, json!({"returnValue": true})))
            .unwrap();
        let next_frame = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            next_frame["uri"],
            format!("ssap://{}", codec::GET_CURRENT_APP)
        );

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn keepalive_fires_and_detects_dead_socket_during_stalled_request() {
        let mut config = test_config();
        config.timeouts.command_ms = 10_000;
        config.timeouts.keepalive_ms = 15;
        config.timeouts.keepalive_timeout_ms = 40;
        let (coordinator, incoming_tx, mut outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session(config).await;

        coordinator
            .apply(Event::MultiViewRequested { enabled: true })
            .await
            .unwrap();
        let create_alert = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            create_alert["uri"],
            format!("ssap://{}", codec::CREATE_ALERT)
        );
        // Clear any initial keepalive ping sent at loop entry so we specifically verify a new
        // keepalive ping fires while `createAlert` is stalled in flight.
        incoming_tx.send(Message::Pong(Vec::new().into())).unwrap();

        // Verify a WebSocket Ping is sent while the ordinary request is stalled.
        let saw_ping = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                match outbound_rx.recv().await {
                    Some(Message::Ping(_)) => return true,
                    Some(_) => continue,
                    None => return false,
                }
            }
        })
        .await
        .expect("timed out waiting for keepalive ping");
        assert!(saw_ping);

        // Session must terminate with keepalive timeout well before command_ms (10s).
        let result = tokio::time::timeout(Duration::from_millis(300), session_task)
            .await
            .expect("session did not terminate on keepalive timeout")
            .unwrap();
        assert!(matches!(result, Err(SsapError::Timeout("keepalive"))));
        drop(incoming_tx);
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn per_request_timeout_emits_command_failed_and_keeps_session_alive() {
        let mut config = test_config();
        config.timeouts.command_ms = 30;
        config.timeouts.observation_ms = 30;
        config.timeouts.keepalive_ms = 60_000;
        let mut protocol_timing = timing(&config);
        protocol_timing.command_ms = 5_000;
        protocol_timing.observation_ms = 5_000;
        let (coordinator, incoming_tx, mut outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session_with_timing(config, protocol_timing).await;

        mark_right_peer_ready(&coordinator, 7).await;
        start_enter_right(&coordinator, "enter-timeout").await;

        let stalled_set_input = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            stalled_set_input["uri"],
            format!("ssap://{}", codec::SET_INPUT)
        );
        let stalled_id = stalled_set_input["id"].as_str().unwrap().to_string();

        // Let the per-request 30ms deadline expire without replying.
        wait_until(|| coordinator.snapshot().last_error.as_deref() == Some("ssap_timeout")).await;
        assert!(!session_task.is_finished());

        // Coordinator should emit fallback SetInput on the same live WebSocket session.
        let fallback_frame = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            fallback_frame["uri"],
            format!("ssap://{}", codec::SET_INPUT)
        );
        assert_eq!(fallback_frame["payload"]["inputId"], "HDMI_4");

        // Late response for the timed-out request must be discarded cleanly.
        incoming_tx
            .send(response(&stalled_id, json!({"returnValue": true})))
            .unwrap();

        // Acknowledge fallback SetInput and its verification Observe on the same live session.
        let fallback_id = fallback_frame["id"].as_str().unwrap().to_string();
        incoming_tx
            .send(response(&fallback_id, json!({"returnValue": true})))
            .unwrap();
        let verify_app = recv_json_frame(&mut outbound_rx).await;
        let verify_inputs = recv_json_frame(&mut outbound_rx).await;
        incoming_tx
            .send(response(
                verify_app["id"].as_str().unwrap(),
                json!({"returnValue": true, "appId": "com.webos.app.hdmi4"}),
            ))
            .unwrap();
        incoming_tx
            .send(response(
                verify_inputs["id"].as_str().unwrap(),
                json!({
                    "returnValue": true,
                    "devices": [{"id": "HDMI_4", "hdmiSignalExist": true}]
                }),
            ))
            .unwrap();

        wait_until(|| {
            let s = coordinator.snapshot();
            s.phase == ProtocolPhase::Idle && !s.fallback_required
        })
        .await;
        assert!(!session_task.is_finished());

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn observe_error_removes_both_ids_and_discards_sibling_response() {
        let mut config = test_config();
        config.timeouts.observation_ms = 5_000;
        config.timeouts.command_ms = 5_000;
        config.timeouts.keepalive_ms = 60_000;
        let (coordinator, incoming_tx, mut outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session(config).await;

        mark_right_peer_ready(&coordinator, 7).await;
        start_enter_right(&coordinator, "enter-obs-err").await;

        let set_input = recv_json_frame(&mut outbound_rx).await;
        incoming_tx
            .send(response(
                set_input["id"].as_str().unwrap(),
                json!({"returnValue": true}),
            ))
            .unwrap();

        let obs_app = recv_json_frame(&mut outbound_rx).await;
        let obs_inputs = recv_json_frame(&mut outbound_rx).await;
        let obs_app_id = obs_app["id"].as_str().unwrap().to_string();
        let obs_inputs_id = obs_inputs["id"].as_str().unwrap().to_string();

        // Fail the second pipelined request with an SSAP error payload.
        incoming_tx
            .send(text(json!({
                "id": obs_inputs_id,
                "type": "error",
                "error": "500 internal error"
            })))
            .unwrap();

        wait_until(|| coordinator.snapshot().last_error.as_deref() == Some("ssap_command_failed"))
            .await;

        // Sibling response arrives later and must be discarded as unmatched.
        incoming_tx
            .send(response(
                &obs_app_id,
                json!({"returnValue": true, "appId": "com.webos.app.hdmi3"}),
            ))
            .unwrap();

        // Fallback SetInput still executes cleanly on the same live session.
        let fallback_frame = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            fallback_frame["uri"],
            format!("ssap://{}", codec::SET_INPUT)
        );
        assert_eq!(fallback_frame["payload"]["inputId"], "HDMI_4");
        assert!(!session_task.is_finished());

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn multiview_chains_create_and_close_alert_in_steady_state() {
        let mut config = test_config();
        config.timeouts.command_ms = 5_000;
        config.timeouts.keepalive_ms = 60_000;
        let (coordinator, incoming_tx, mut outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session(config).await;

        coordinator
            .apply(Event::MultiViewRequested { enabled: true })
            .await
            .unwrap();

        let create_alert = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(
            create_alert["uri"],
            format!("ssap://{}", codec::CREATE_ALERT)
        );
        incoming_tx
            .send(response(
                create_alert["id"].as_str().unwrap(),
                json!({"returnValue": true, "alertId": "mv-42"}),
            ))
            .unwrap();

        let close_alert = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(close_alert["uri"], format!("ssap://{}", codec::CLOSE_ALERT));
        assert_eq!(close_alert["payload"]["alertId"], "mv-42");
        incoming_tx
            .send(response(
                close_alert["id"].as_str().unwrap(),
                json!({"returnValue": true}),
            ))
            .unwrap();

        // After MultiViewAcknowledged, coordinator triggers Observe.
        let obs_app = recv_json_frame(&mut outbound_rx).await;
        let obs_inputs = recv_json_frame(&mut outbound_rx).await;
        assert_eq!(obs_app["uri"], format!("ssap://{}", codec::GET_CURRENT_APP));
        assert_eq!(obs_inputs["uri"], format!("ssap://{}", codec::GET_INPUTS));

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn missing_wake_address_is_recoverable_and_keeps_session_alive() {
        let mut config = test_config();
        config.timeouts.keepalive_ms = 60_000;
        let (coordinator, incoming_tx, _outbound_rx, session_task, coordinator_task) =
            spawn_synchronized_session(config).await;

        // Right peer is offline by default, so CreateEnter emits Effect::Wake.
        // test_config() has no wake_on_lan MAC configured for Host::Right.
        start_enter_right(&coordinator, "enter-wake-missing").await;

        wait_until(|| coordinator.snapshot().last_error.as_deref() == Some("wake_address_missing"))
            .await;
        assert!(!session_task.is_finished());

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }
}
