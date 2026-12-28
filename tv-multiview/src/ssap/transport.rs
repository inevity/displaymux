use super::{codec, key_store};
use crate::{
    config::DaemonConfig,
    coordinator::{CoordinatorHandle, EffectReceivers},
    domain::{Host, TvMode},
    observability::RuntimeMetrics,
    protocol::{Effect, Event},
    wol::{self, WakeError},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::BTreeMap, future::Future, time::Duration};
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

#[derive(Debug, Clone, Copy)]
struct SessionState {
    tv_mode: TvMode,
    observed_input: Option<Host>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            tv_mode: TvMode::Unknown,
            observed_input: None,
        }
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
        if coordinator
            .notify_safety(Event::TransportConnecting)
            .await
            .is_err()
        {
            debug!(event = "ssap_stopped", reason = "coordinator_closed");
            return;
        }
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
            Err(SsapError::CoordinatorClosed) => {
                debug!(event = "ssap_stopped", reason = "coordinator_closed");
                return;
            }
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
                if coordinator
                    .notify_safety(Event::TransportDisconnected {
                        reason: session_error.public_reason().to_string(),
                    })
                    .await
                    .is_err()
                {
                    debug!(event = "ssap_stopped", reason = "coordinator_closed");
                    return;
                }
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
    run_connected_session_with_wake(
        socket,
        config,
        client_key,
        coordinator,
        effects,
        backoff,
        runtime_metrics,
        |mac| async move { wol::send_wake_packet(&mac).await },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_connected_session_with_wake<S, F, Fut>(
    socket: &mut S,
    config: &DaemonConfig,
    client_key: &str,
    coordinator: &CoordinatorHandle,
    effects: &mut EffectReceivers,
    backoff: &mut ReconnectBackoff,
    runtime_metrics: &RuntimeMetrics,
    send_wake: F,
) -> Result<(), SsapError>
where
    S: SsapSocket,
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), WakeError>>,
{
    let mut session = SessionState::default();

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
        &mut session,
    )
    .await?;
    let app_payload = codec::successful_payload(&subscription)?;
    if let Ok(input) = codec::parse_current_input(app_payload, &config.inputs) {
        session.observed_input = input;
    }

    send_json(socket, codec::multiview_subscription()).await?;
    let multiview_subscription = wait_for_id(
        socket,
        codec::MULTIVIEW_SUBSCRIPTION_ID,
        config.timeouts.command_ms,
        coordinator,
        &config.inputs,
        &mut session,
    )
    .await?;
    let multiview_payload = codec::successful_payload(&multiview_subscription)?;
    if let Ok(mode) = codec::parse_multiview_status(multiview_payload) {
        session.tv_mode = mode;
    }

    coordinator
        .notify_safety(Event::TransportSubscribed)
        .await
        .map_err(|_| SsapError::CoordinatorClosed)?;
    info!(
        event = "ssap_subscribed",
        topic = "foregroundApp,multiViewStatus"
    );

    let mut next_id = 1u64;
    set_multiview(
        socket,
        &mut next_id,
        false,
        config,
        coordinator,
        &mut session,
    )
    .await?;
    let switch_epoch = coordinator.snapshot().switch_epoch;
    let (mode, input, signals) =
        observe(socket, &mut next_id, config, coordinator, &mut session).await?;
    coordinator
        .notify_safety(Event::TransportSynchronized {
            mode,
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
    loop {
        tokio::select! {
            biased;
            effect = effects.safety.recv() => {
                let Some(effect) = effect else { return Ok(()); };
                execute_effect(
                    socket,
                    &mut next_id,
                    config,
                    coordinator,
                    &mut session,
                    &send_wake,
                    effect,
                )
                .await?;
                pending_keepalive_since = None;
            }
            message = socket.read_message() => {
                let message = message?;
                if let Some(value) = decode_message(socket, message).await? {
                    handle_unsolicited(value, coordinator, &config.inputs, &mut session).await?;
                }
                pending_keepalive_since = None;
            }
            effect = effects.ordinary.recv() => {
                let Some(effect) = effect else { return Ok(()); };
                execute_effect(
                    socket,
                    &mut next_id,
                    config,
                    coordinator,
                    &mut session,
                    &send_wake,
                    effect,
                )
                .await?;
                pending_keepalive_since = None;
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

async fn execute_effect<S, F, Fut>(
    socket: &mut S,
    next_id: &mut u64,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
    session: &mut SessionState,
    send_wake: &F,
    effect: Effect,
) -> Result<(), SsapError>
where
    S: SsapSocket,
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), WakeError>>,
{
    match effect {
        Effect::SetInput {
            target,
            switch_epoch,
            ..
        } => {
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
            let result = request_payload(
                socket,
                next_id,
                codec::SET_INPUT,
                json!({"inputId": input_id}),
                config.timeouts.command_ms,
                coordinator,
                &config.inputs,
                session,
            )
            .await;
            match result {
                Ok(_) => coordinator
                    .notify_safety(Event::CommandAcknowledged {
                        switch_epoch,
                        target,
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
                Err(command_error) if command_error.recoverable_command_error() => coordinator
                    .notify_safety(Event::CommandFailed {
                        switch_epoch,
                        reason: command_error.public_reason().to_string(),
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
                Err(connection_error) => return Err(connection_error),
            }
        }
        Effect::Observe { switch_epoch } => {
            match observe(socket, next_id, config, coordinator, session).await {
                Ok((mode, input, signals)) => coordinator
                    .notify_safety(Event::Observation {
                        switch_epoch,
                        mode,
                        input,
                        signals,
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
                Err(observation_error) if observation_error.recoverable_command_error() => {
                    coordinator
                        .notify_safety(Event::CommandFailed {
                            switch_epoch,
                            reason: observation_error.public_reason().to_string(),
                        })
                        .await
                        .map_err(|_| SsapError::CoordinatorClosed)?;
                }
                Err(connection_error) => return Err(connection_error),
            }
        }
        Effect::SetMultiView {
            enabled,
            switch_epoch,
        } => {
            let result =
                set_multiview(socket, next_id, enabled, config, coordinator, session).await;
            match result {
                Ok(_) => coordinator
                    .notify_safety(Event::MultiViewAcknowledged {
                        switch_epoch,
                        enabled,
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
                Err(command_error) if command_error.recoverable_command_error() => coordinator
                    .notify_safety(Event::CommandFailed {
                        switch_epoch,
                        reason: command_error.public_reason().to_string(),
                    })
                    .await
                    .map_err(|_| SsapError::CoordinatorClosed)?,
                Err(connection_error) => return Err(connection_error),
            }
        }
        Effect::Wake { target, .. } => {
            let Some(mac) = config.wake_on_lan.get(&target) else {
                warn!(
                    event = "wake_failed",
                    target = %target,
                    reason = "wake_address_missing",
                    "Wake-on-LAN skipped because target has no configured MAC address"
                );
                return Ok(());
            };
            match send_wake(mac.clone()).await {
                Ok(()) => info!(event = "wake_sent", target = %target),
                Err(wake_error) => warn!(
                    event = "wake_failed",
                    target = %target,
                    error = %wake_error,
                    "Wake-on-LAN packet failed"
                ),
            }
        }
    }
    Ok(())
}

async fn set_multiview<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    enabled: bool,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
    session: &mut SessionState,
) -> Result<(), SsapError> {
    let value = if enabled { "on" } else { "off" };
    let luna_uri = "luna://com.webos.settingsservice/setSystemSettings";
    let params = json!({
        "category": "commercial",
        "settings": {"splitscreenEnable": value}
    });
    let action = json!({"uri": luna_uri, "params": params.clone()});
    let created = request_payload(
        socket,
        next_id,
        codec::CREATE_ALERT,
        json!({
            "message": " ",
            "buttons": [{"label": "", "onClick": luna_uri, "params": params}],
            "onclose": action.clone(),
            "onfail": action,
        }),
        config.timeouts.command_ms,
        coordinator,
        &config.inputs,
        session,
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
        session,
    )
    .await?;
    Ok(())
}

async fn observe<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    config: &DaemonConfig,
    coordinator: &CoordinatorHandle,
    session: &mut SessionState,
) -> Result<(TvMode, Option<Host>, BTreeMap<Host, bool>), SsapError> {
    let current_app_id = next_request_id(next_id);
    let inputs_id = next_request_id(next_id);
    let multiview_id = next_request_id(next_id);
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
    send_json(
        socket,
        codec::request(
            &multiview_id,
            codec::GET_SYSTEM_SETTINGS,
            codec::multiview_status_payload(),
        ),
    )
    .await?;

    let (current_app, inputs, multiview) = tokio::time::timeout(
        Duration::from_millis(config.timeouts.observation_ms),
        async {
            let mut current_app = None;
            let mut inputs = None;
            let mut multiview = None;
            loop {
                let value = receive_json(socket).await?;
                match codec::response_id(&value) {
                    Some(id) if id == current_app_id && current_app.is_none() => {
                        current_app = Some(codec::successful_payload(&value)?.clone());
                    }
                    Some(id) if id == inputs_id && inputs.is_none() => {
                        inputs = Some(codec::successful_payload(&value)?.clone());
                    }
                    Some(id) if id == multiview_id && multiview.is_none() => {
                        multiview = Some(codec::successful_payload(&value)?.clone());
                    }
                    _ => handle_unsolicited(value, coordinator, &config.inputs, session).await?,
                }
                match (current_app, inputs, multiview) {
                    (Some(current_app), Some(inputs), Some(multiview)) => {
                        return Ok::<_, SsapError>((current_app, inputs, multiview));
                    }
                    (app, inp, mv) => {
                        current_app = app;
                        inputs = inp;
                        multiview = mv;
                    }
                }
            }
        },
    )
    .await
    .map_err(|_| SsapError::Timeout("observation"))??;

    let input = codec::parse_current_input(&current_app, &config.inputs)?;
    let signals = codec::parse_signals(&inputs, &config.inputs)?;
    let mode = codec::parse_multiview_status(&multiview)?;
    session.tv_mode = mode;
    session.observed_input = input;
    Ok((mode, input, signals))
}

fn next_request_id(next_id: &mut u64) -> String {
    let id = format!("request-{}", *next_id);
    *next_id = next_id.saturating_add(1);
    id
}

#[allow(clippy::too_many_arguments)]
async fn request_payload<S: SsapSocket>(
    socket: &mut S,
    next_id: &mut u64,
    uri: &str,
    payload: Value,
    timeout_ms: u64,
    coordinator: &CoordinatorHandle,
    inputs: &BTreeMap<Host, String>,
    session: &mut SessionState,
) -> Result<Value, SsapError> {
    let id = next_request_id(next_id);
    send_json(socket, codec::request(&id, uri, payload)).await?;
    let response = wait_for_id(socket, &id, timeout_ms, coordinator, inputs, session).await?;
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
    session: &mut SessionState,
) -> Result<Value, SsapError> {
    tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        loop {
            let value = receive_json(socket).await?;
            if codec::response_id(&value) == Some(expected_id) {
                return Ok(value);
            }
            handle_unsolicited(value, coordinator, inputs, session).await?;
        }
    })
    .await
    .map_err(|_| SsapError::Timeout("response"))?
}

async fn handle_unsolicited(
    value: Value,
    coordinator: &CoordinatorHandle,
    inputs: &BTreeMap<Host, String>,
    session: &mut SessionState,
) -> Result<(), SsapError> {
    if codec::response_id(&value) == Some(codec::CURRENT_APP_SUBSCRIPTION_ID) {
        let payload = codec::successful_payload(&value)?;
        let input = codec::parse_current_input(payload, inputs)?;
        session.observed_input = input;
        coordinator
            .notify_safety(Event::SubscriptionObserved {
                mode: session.tv_mode,
                input,
            })
            .await
            .map_err(|_| SsapError::CoordinatorClosed)?;
    } else if codec::response_id(&value) == Some(codec::MULTIVIEW_SUBSCRIPTION_ID) {
        let payload = codec::successful_payload(&value)?;
        let mode = codec::parse_multiview_status(payload)?;
        session.tv_mode = mode;
        coordinator
            .notify_safety(Event::SubscriptionObserved {
                mode,
                input: session.observed_input,
            })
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
}

impl SsapError {
    fn recoverable_command_error(&self) -> bool {
        matches!(self, Self::Codec(_))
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

    struct ChannelSocket {
        incoming: tokio::sync::mpsc::UnboundedReceiver<Message>,
        sent_tx: tokio::sync::mpsc::UnboundedSender<Message>,
    }

    impl SsapSocket for ChannelSocket {
        async fn write_message(&mut self, message: Message) -> Result<(), SsapError> {
            let _ = self.sent_tx.send(message);
            Ok(())
        }

        async fn read_message(&mut self) -> Result<Message, SsapError> {
            self.incoming.recv().await.ok_or(SsapError::Closed)
        }
    }

    fn synchronized_messages() -> [Message; 8] {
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
                codec::MULTIVIEW_SUBSCRIPTION_ID,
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
            response(
                "request-5",
                json!({
                    "returnValue": true,
                    "settings": {"multiViewStatus": "off"}
                }),
            ),
        ]
    }

    async fn recv_sent_json(sent_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Message>) -> Value {
        tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                match sent_rx.recv().await.expect("outbound SSAP channel closed") {
                    Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                    Message::Ping(_) => continue,
                    other => panic!("unexpected outbound message: {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for outbound SSAP message")
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_millis(200), async {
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
        assert_eq!(snapshot.tv_mode, TvMode::Fullscreen);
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
        assert_eq!(sent[2]["id"], codec::MULTIVIEW_SUBSCRIPTION_ID);
        assert_eq!(sent[2]["uri"], "ssap://settings/getSystemSettings");
        assert_eq!(sent[3]["id"], "request-1");
        assert_eq!(sent[3]["uri"], "ssap://system.notifications/createAlert");
        assert_eq!(
            sent[3]["payload"]["onclose"]["uri"],
            "luna://com.webos.settingsservice/setSystemSettings"
        );
        assert_eq!(
            sent[3]["payload"]["onclose"]["params"]["settings"]["splitscreenEnable"],
            "off"
        );
        assert_eq!(sent[4]["id"], "request-2");
        assert_eq!(sent[5]["id"], "request-3");
        assert_eq!(sent[6]["id"], "request-4");
        assert_eq!(sent[7]["id"], "request-5");
        assert_eq!(sent[7]["uri"], "ssap://settings/getSystemSettings");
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
        assert!(second.sent.iter().any(|message| {
            matches!(message, Message::Text(text) if text.contains(codec::MULTIVIEW_SUBSCRIPTION_ID))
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
        let mut session = SessionState {
            tv_mode: TvMode::Fullscreen,
            observed_input: Some(Host::Controller),
        };

        let current = wait_for_id(
            &mut socket,
            "request-current",
            100,
            &coordinator,
            &config.inputs,
            &mut session,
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
        let mut session = SessionState::default();

        let result = wait_for_id(
            &mut socket,
            "request-1",
            1,
            &coordinator,
            &config.inputs,
            &mut session,
        )
        .await;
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
    async fn observe_reports_tv_multiview_status_and_triggers_fallback_on_mismatch() {
        let config = test_config();
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();
        for message in synchronized_messages() {
            incoming_tx.send(message).unwrap();
        }
        let session_coordinator = coordinator.clone();
        let session_config = config.clone();
        let session_task = tokio::spawn(async move {
            let mut socket = ChannelSocket {
                incoming: incoming_rx,
                sent_tx,
            };
            let mut backoff = ReconnectBackoff::new(1_000, 60_000);
            run_connected_session(
                &mut socket,
                &session_config,
                "test-key",
                &session_coordinator,
                &mut effects,
                &mut backoff,
                &RuntimeMetrics::default(),
            )
            .await
        });

        wait_until(|| coordinator.snapshot().ready()).await;
        for _ in 0..8 {
            let _ = recv_sent_json(&mut sent_rx).await;
        }

        // Request MultiView ON; coordinator now expects TvMode::Multiview.
        coordinator
            .apply(Event::MultiViewRequested { enabled: true })
            .await
            .unwrap();
        assert_eq!(coordinator.snapshot().pending_multiview, Some(true));

        let create_alert = recv_sent_json(&mut sent_rx).await;
        assert_eq!(create_alert["id"], "request-6");
        incoming_tx
            .send(response(
                "request-6",
                json!({"returnValue": true, "alertId": "mv-1"}),
            ))
            .unwrap();
        let close_alert = recv_sent_json(&mut sent_rx).await;
        assert_eq!(close_alert["id"], "request-7");
        incoming_tx
            .send(response("request-7", json!({"returnValue": true})))
            .unwrap();

        // Effect::Observe queries current app, inputs, and multiViewStatus.
        let get_app = recv_sent_json(&mut sent_rx).await;
        assert_eq!(get_app["id"], "request-8");
        incoming_tx
            .send(response(
                "request-8",
                json!({"returnValue": true, "appId": "com.webos.app.hdmi4"}),
            ))
            .unwrap();
        let get_inputs = recv_sent_json(&mut sent_rx).await;
        assert_eq!(get_inputs["id"], "request-9");
        incoming_tx
            .send(response(
                "request-9",
                json!({
                    "returnValue": true,
                    "devices": [{"id": "HDMI_4", "hdmiSignalExist": true}]
                }),
            ))
            .unwrap();
        let get_multiview = recv_sent_json(&mut sent_rx).await;
        assert_eq!(get_multiview["id"], "request-10");
        assert_eq!(get_multiview["uri"], "ssap://settings/getSystemSettings");
        // TV reports multiViewStatus "off", contradicting pending_multiview = Some(true).
        incoming_tx
            .send(response(
                "request-10",
                json!({"returnValue": true, "settings": {"multiViewStatus": "off"}}),
            ))
            .unwrap();

        wait_until(|| coordinator.snapshot().fallback_required).await;
        let snapshot = coordinator.snapshot();
        assert_eq!(snapshot.tv_mode, TvMode::Fullscreen);
        assert_eq!(
            snapshot.fallback_reason.as_deref(),
            Some("multiview_observation_mismatch")
        );

        drop(incoming_tx);
        let _ = session_task.await;
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn unsolicited_multiview_subscription_updates_tv_mode() {
        let config = test_config();
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sent_tx, _sent_rx) = tokio::sync::mpsc::unbounded_channel();
        for message in synchronized_messages() {
            incoming_tx.send(message).unwrap();
        }
        let session_coordinator = coordinator.clone();
        let session_config = config.clone();
        let session_task = tokio::spawn(async move {
            let mut socket = ChannelSocket {
                incoming: incoming_rx,
                sent_tx,
            };
            let mut backoff = ReconnectBackoff::new(1_000, 60_000);
            run_connected_session(
                &mut socket,
                &session_config,
                "test-key",
                &session_coordinator,
                &mut effects,
                &mut backoff,
                &RuntimeMetrics::default(),
            )
            .await
        });

        wait_until(|| coordinator.snapshot().ready()).await;
        assert_eq!(coordinator.snapshot().tv_mode, TvMode::Fullscreen);
        assert_eq!(
            coordinator.snapshot().observed_input,
            Some(Host::Controller)
        );

        incoming_tx
            .send(response(
                codec::MULTIVIEW_SUBSCRIPTION_ID,
                json!({"returnValue": true, "settings": {"multiViewStatus": "on"}}),
            ))
            .unwrap();
        wait_until(|| coordinator.snapshot().tv_mode == TvMode::Multiview).await;
        assert_eq!(
            coordinator.snapshot().observed_input,
            Some(Host::Controller)
        );

        incoming_tx
            .send(response(
                codec::CURRENT_APP_SUBSCRIPTION_ID,
                json!({"returnValue": true, "appId": "com.webos.app.hdmi3"}),
            ))
            .unwrap();
        wait_until(|| coordinator.snapshot().observed_input == Some(Host::Right)).await;
        assert_eq!(coordinator.snapshot().tv_mode, TvMode::Multiview);

        drop(incoming_tx);
        let _ = session_task.await;
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn wake_with_missing_mac_keeps_session_connected_for_subsequent_effects() {
        let config = test_config();
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();
        for message in synchronized_messages() {
            incoming_tx.send(message).unwrap();
        }
        let session_coordinator = coordinator.clone();
        let session_config = config.clone();
        let session_task = tokio::spawn(async move {
            let mut socket = ChannelSocket {
                incoming: incoming_rx,
                sent_tx,
            };
            let mut backoff = ReconnectBackoff::new(1_000, 60_000);
            run_connected_session(
                &mut socket,
                &session_config,
                "test-key",
                &session_coordinator,
                &mut effects,
                &mut backoff,
                &RuntimeMetrics::default(),
            )
            .await
        });

        wait_until(|| coordinator.snapshot().ready()).await;
        for _ in 0..8 {
            let _ = recv_sent_json(&mut sent_rx).await;
        }

        // Offline peer triggers Effect::Wake; config has no MAC for Host::Right.
        let now_ms = coordinator.now_ms();
        coordinator
            .apply(Event::CreateEnter {
                request_id: "wake-missing-mac".to_string(),
                client_id: "client-1".to_string(),
                target: Host::Right,
                lease: crate::domain::LeaseIdentity {
                    lease_id: "lease-1".to_string(),
                    lease_epoch: 1,
                    peer_session_epoch: 1,
                    expires_at_ms: now_ms + 5_000,
                },
            })
            .await
            .unwrap();
        assert_eq!(coordinator.snapshot().phase, ProtocolPhase::Waking);

        // Peer comes ready; session must still be connected and execute SetInput.
        coordinator
            .apply_safety(Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: crate::domain::PeerReadiness {
                    online: true,
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch: 1,
                    observed_at_ms: coordinator.now_ms(),
                },
            })
            .await
            .unwrap();

        let switch_input = recv_sent_json(&mut sent_rx).await;
        assert_eq!(switch_input["id"], "request-6");
        assert_eq!(switch_input["uri"], "ssap://tv/switchInput");
        assert_eq!(switch_input["payload"]["inputId"], "HDMI_3");
        incoming_tx
            .send(response("request-6", json!({"returnValue": true})))
            .unwrap();
        wait_until(|| coordinator.snapshot().phase == ProtocolPhase::Verifying).await;
        assert!(!session_task.is_finished());

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn wake_with_udp_failure_keeps_session_connected_for_subsequent_effects() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let mut config = test_config();
        config
            .wake_on_lan
            .insert(Host::Right, "01:23:45:67:89:ab".to_string());
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        confirm_native_capture(&coordinator).await;
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();
        for message in synchronized_messages() {
            incoming_tx.send(message).unwrap();
        }
        let wake_attempts = Arc::new(AtomicUsize::new(0));
        let wake_attempts_in_session = wake_attempts.clone();
        let session_coordinator = coordinator.clone();
        let session_config = config.clone();
        let session_task = tokio::spawn(async move {
            let mut socket = ChannelSocket {
                incoming: incoming_rx,
                sent_tx,
            };
            let mut backoff = ReconnectBackoff::new(1_000, 60_000);
            run_connected_session_with_wake(
                &mut socket,
                &session_config,
                "test-key",
                &session_coordinator,
                &mut effects,
                &mut backoff,
                &RuntimeMetrics::default(),
                move |_mac| {
                    let wake_attempts = wake_attempts_in_session.clone();
                    async move {
                        wake_attempts.fetch_add(1, Ordering::SeqCst);
                        Err(WakeError::Io(std::io::Error::new(
                            std::io::ErrorKind::NetworkUnreachable,
                            "simulated udp send failure",
                        )))
                    }
                },
            )
            .await
        });

        wait_until(|| coordinator.snapshot().ready()).await;
        for _ in 0..8 {
            let _ = recv_sent_json(&mut sent_rx).await;
        }

        let now_ms = coordinator.now_ms();
        coordinator
            .apply(Event::CreateEnter {
                request_id: "wake-udp-error".to_string(),
                client_id: "client-1".to_string(),
                target: Host::Right,
                lease: crate::domain::LeaseIdentity {
                    lease_id: "lease-1".to_string(),
                    lease_epoch: 1,
                    peer_session_epoch: 1,
                    expires_at_ms: now_ms + 5_000,
                },
            })
            .await
            .unwrap();
        wait_until(|| wake_attempts.load(Ordering::SeqCst) == 1).await;

        coordinator
            .apply_safety(Event::PeerReadinessUpdated {
                host: Host::Right,
                readiness: crate::domain::PeerReadiness {
                    online: true,
                    keyboard_ready: true,
                    pointer_ready: true,
                    session_epoch: 1,
                    observed_at_ms: coordinator.now_ms(),
                },
            })
            .await
            .unwrap();

        let switch_input = recv_sent_json(&mut sent_rx).await;
        assert_eq!(switch_input["id"], "request-6");
        assert_eq!(switch_input["uri"], "ssap://tv/switchInput");
        incoming_tx
            .send(response("request-6", json!({"returnValue": true})))
            .unwrap();
        wait_until(|| coordinator.snapshot().phase == ProtocolPhase::Verifying).await;
        assert!(!session_task.is_finished());

        drop(incoming_tx);
        assert!(matches!(
            session_task.await.unwrap(),
            Err(SsapError::Closed)
        ));
        coordinator_task.abort();
    }

    #[tokio::test]
    async fn run_exits_immediately_when_coordinator_closes() {
        let key_path = std::env::temp_dir().join(format!(
            "tv-multiview-test-key-{}.sqlite",
            rand::random::<u64>()
        ));
        {
            let conn = rusqlite::Connection::open(&key_path).unwrap();
            conn.execute(
                "CREATE TABLE unnamed (key TEXT PRIMARY KEY, value BLOB)",
                [],
            )
            .unwrap();
            let mut pickled = vec![0x80, 0x05, 0x8c, 0x08];
            pickled.extend_from_slice(b"test-key");
            pickled.extend_from_slice(&[0x94, 0x2e]);
            conn.execute(
                "INSERT INTO unnamed (key, value) VALUES (?1, ?2)",
                rusqlite::params!["192.0.2.10", pickled],
            )
            .unwrap();
        }

        let mut config = test_config();
        config.client_key_path = key_path.clone();
        config.timeouts.reconnect_initial_ms = 60_000;
        let (coordinator, effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        coordinator_task.abort();
        let _ = coordinator_task.await;

        let metrics = RuntimeMetrics::default();
        tokio::time::timeout(
            Duration::from_millis(200),
            run(config, coordinator, effects, metrics.clone()),
        )
        .await
        .expect("run must exit immediately when coordinator receiver is dropped");

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.reconnect_consecutive, 0);
        assert_eq!(snapshot.reconnect_backoff_ms, 0);
        let _ = std::fs::remove_file(&key_path);
    }

    #[tokio::test]
    async fn connected_session_returns_coordinator_closed_when_receiver_drops() {
        let config = test_config();
        let (coordinator, mut effects, coordinator_task) = coordinator::spawn(
            ProtocolState::new(Host::Controller, 32),
            timing(&config),
            8,
            4,
        );
        coordinator_task.abort();
        let _ = coordinator_task.await;

        let mut socket = ScriptedSocket::new([]);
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
        assert!(matches!(result, Err(SsapError::CoordinatorClosed)));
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
                "request-3",
                json!({
                    "returnValue": true,
                    "settings": {"multiViewStatus": "on"}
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
        let mut session = SessionState {
            tv_mode: TvMode::Fullscreen,
            observed_input: Some(Host::Controller),
        };
        let (mode, input, signals) = observe(
            &mut socket,
            &mut next_id,
            &config,
            &coordinator,
            &mut session,
        )
        .await
        .unwrap();

        assert_eq!(next_id, 4);
        assert_eq!(socket.sent_on_first_read, Some(3));
        let sent: Vec<Value> = socket
            .sent
            .iter()
            .map(|message| match message {
                Message::Text(text) => serde_json::from_str(text).unwrap(),
                other => panic!("unexpected outbound message: {other:?}"),
            })
            .collect();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["id"], "request-1");
        assert_eq!(sent[0]["uri"], format!("ssap://{}", codec::GET_CURRENT_APP));
        assert_eq!(sent[1]["id"], "request-2");
        assert_eq!(sent[1]["uri"], format!("ssap://{}", codec::GET_INPUTS));
        assert_eq!(sent[2]["id"], "request-3");
        assert_eq!(
            sent[2]["uri"],
            format!("ssap://{}", codec::GET_SYSTEM_SETTINGS)
        );

        assert_eq!(mode, TvMode::Multiview);
        assert_eq!(input, Some(Host::Controller));
        assert_eq!(session.tv_mode, TvMode::Multiview);
        assert_eq!(session.observed_input, Some(Host::Controller));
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
        let mut session = SessionState::default();
        let started = Instant::now();
        let result = observe(
            &mut socket,
            &mut next_id,
            &config,
            &coordinator,
            &mut session,
        )
        .await;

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
        let mut session = SessionState::default();
        let result = observe(
            &mut socket,
            &mut next_id,
            &config,
            &coordinator,
            &mut session,
        )
        .await;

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
                response(
                    "request-3",
                    json!({
                        "returnValue": true,
                        "settings": {"multiViewStatus": "off"}
                    }),
                ),
            ],
        );

        let mut next_id = 1u64;
        let mut session = SessionState::default();
        let started = Instant::now();
        let (mode, input, signals) = observe(
            &mut socket,
            &mut next_id,
            &config,
            &coordinator,
            &mut session,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(mode, TvMode::Fullscreen);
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
}
