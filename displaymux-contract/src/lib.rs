use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use thiserror::Error;

pub const PROTOCOL_VERSION: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    Controller,
    Right,
    Left,
}

impl Host {
    pub const ALL: [Self; 3] = [Self::Controller, Self::Left, Self::Right];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::Right => "right",
            Self::Left => "left",
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("unknown host: {0}")]
pub struct HostParseError(String);

impl FromStr for Host {
    type Err = HostParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "controller" => Ok(Self::Controller),
            "right" => Ok(Self::Right),
            "left" => Ok(Self::Left),
            _ => Err(HostParseError(value.to_string())),
        }
    }
}

pub mod routes {
    use super::Host;

    pub const HEALTH: &str = "/health";
    pub const READY: &str = "/ready";
    pub const STATUS: &str = "/status";
    pub const ENTER: &str = "/enter/{target}";
    pub const ENTER_REQUEST: &str = "/enter/request/{request_id}";
    pub const ENTER_REQUEST_COMMIT: &str = "/enter/request/{request_id}/commit";
    pub const INTERNAL_ENTER_REQUEST_CANCEL: &str = "/internal/enter/request/{request_id}/cancel";
    pub const INTERNAL_ENTER_REQUEST_RENEW: &str = "/internal/enter/request/{request_id}/renew";
    pub const INTERNAL_READINESS: &str = "/internal/readiness/{host}";
    pub const INTERNAL_CAPTURE: &str = "/internal/capture";
    pub const INTERNAL_CAPTURE_RELEASED: &str = "/internal/capture/released";
    pub const INTERNAL_MANUAL_RECOVERY: &str = "/internal/manual-recovery/{target}";
    pub const MULTIVIEW_ON: &str = "/multiview/on";
    pub const MULTIVIEW_OFF: &str = "/multiview/off";

    pub const INTERNAL_CAPTURE_SEGMENTS: [&str; 2] = ["internal", "capture"];
    pub const INTERNAL_CAPTURE_RELEASED_SEGMENTS: [&str; 3] = ["internal", "capture", "released"];

    pub const fn enter_segments(target: Host) -> [&'static str; 2] {
        ["enter", target.as_str()]
    }

    pub const fn enter_request_segments(request_id: &str) -> [&str; 3] {
        ["enter", "request", request_id]
    }

    pub const fn enter_request_commit_segments(request_id: &str) -> [&str; 4] {
        ["enter", "request", request_id, "commit"]
    }

    pub const fn internal_enter_request_cancel_segments(request_id: &str) -> [&str; 5] {
        ["internal", "enter", "request", request_id, "cancel"]
    }

    pub const fn internal_enter_request_renew_segments(request_id: &str) -> [&str; 5] {
        ["internal", "enter", "request", request_id, "renew"]
    }

    pub const fn internal_readiness_segments(host: Host) -> [&'static str; 3] {
        ["internal", "readiness", host.as_str()]
    }

    pub const fn internal_manual_recovery_segments(target: Host) -> [&'static str; 3] {
        ["internal", "manual-recovery", target.as_str()]
    }
}

pub mod denial_reasons {
    pub const TARGET_SIGNAL_ABSENT: &str = "target_signal_absent";
    pub const TARGET_SIGNAL_STALE: &str = "target_signal_stale";
    pub const TARGET_SIGNAL_NOT_OBSERVED: &str = "target_signal_not_observed";
    pub const TARGET_INPUT_NOT_OBSERVED: &str = "target_input_not_observed";
    pub const TARGET_NOT_FULLSCREEN: &str = "target_not_fullscreen";
    pub const TARGET_VERIFICATION_TIMEOUT: &str = "target_verification_timeout";
    pub const OBSERVATION_TIMEOUT: &str = "observation_timeout";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiEnvelope<T> {
    pub protocol_version: u16,
    pub server_now_ms: u64,
    pub data: T,
}

impl<T> ApiEnvelope<T> {
    pub fn new(server_now_ms: u64, data: T) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            server_now_ms,
            data,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub protocol_version: u16,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_request_id: Option<String>,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            code: code.into(),
            message: message.into(),
            active_request_id: None,
        }
    }

    pub fn with_active_request_id(
        code: impl Into<String>,
        message: impl Into<String>,
        active_request_id: String,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            code: code.into(),
            message: message.into(),
            active_request_id: Some(active_request_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateEnterRequest {
    pub client_id: String,
    pub request_id: String,
    pub lease_id: String,
    pub lease_epoch: u64,
    pub peer_session_epoch: u64,
    pub lease_ttl_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub request_epoch: u64,
    pub grant_epoch: u64,
    pub lease_id: String,
    pub lease_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelRequest {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewRequest {
    pub lease_id: String,
    pub lease_epoch: u64,
    pub peer_session_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessRequest {
    pub online: bool,
    pub keyboard_ready: bool,
    pub pointer_ready: bool,
    pub session_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeCaptureFenceDto {
    pub session_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeCaptureStatus {
    pub fence: NativeCaptureFenceDto,
    pub local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseIdentityDto {
    pub lease_id: String,
    pub lease_epoch: u64,
    pub peer_session_epoch: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantIdentityDto {
    pub grant_epoch: u64,
    #[serde(default)]
    pub switch_epoch: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatusDto {
    Waking,
    Switching,
    Grant,
    Committed,
    Denied,
    Cancelled,
    Fallback,
    Expired,
}

impl RequestStatusDto {
    pub const fn as_str(self) -> &'static str {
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

impl fmt::Display for RequestStatusDto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterRequestDto {
    pub request_id: String,
    #[serde(default)]
    pub client_id: String,
    pub target: Host,
    pub request_epoch: u64,
    pub lease: LeaseIdentityDto,
    pub status: RequestStatusDto,
    #[serde(default)]
    pub switch_epoch: Option<u64>,
    #[serde(default)]
    pub grant: Option<GrantIdentityDto>,
    #[serde(default)]
    pub deadline_ms: u64,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolPhaseDto {
    Starting,
    Idle,
    Waking,
    Switching,
    Verifying,
    GrantPending,
    RemoteOwned,
    FallbackCommandPending,
    FallbackVerifying,
    FallbackDeferred,
    FallbackInputPending,
    MultiviewChanging,
}

impl ProtocolPhaseDto {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Idle => "idle",
            Self::Waking => "waking",
            Self::Switching => "switching",
            Self::Verifying => "verifying",
            Self::GrantPending => "grant_pending",
            Self::RemoteOwned => "remote_owned",
            Self::FallbackCommandPending => "fallback_command_pending",
            Self::FallbackVerifying => "fallback_verifying",
            Self::FallbackDeferred => "fallback_deferred",
            Self::FallbackInputPending => "fallback_input_pending",
            Self::MultiviewChanging => "multiview_changing",
        }
    }
}

impl fmt::Display for ProtocolPhaseDto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewResponse {
    pub renewed: bool,
    pub renewed_until_ms: Option<u64>,
    pub phase: ProtocolPhaseDto,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerReadinessDto {
    pub online: bool,
    pub keyboard_ready: bool,
    pub pointer_ready: bool,
    pub session_epoch: u64,
    #[serde(default)]
    pub observed_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessResponse {
    pub host: Host,
    pub readiness: PeerReadinessDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualRecoveryResponse {
    pub target: Host,
    pub armed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyResponse {
    pub ready: bool,
    pub phase: ProtocolPhaseDto,
    pub fallback_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiViewResponse {
    pub enabled: bool,
    pub phase: ProtocolPhaseDto,
    pub switch_epoch: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_parsing_display_and_serde_match_wire_names() {
        for (wire, host) in [
            ("controller", Host::Controller),
            ("left", Host::Left),
            ("right", Host::Right),
        ] {
            assert_eq!(Host::from_str(wire), Ok(host));
            assert_eq!(host.as_str(), wire);
            assert_eq!(host.to_string(), wire);
            let encoded = serde_json::to_string(&host).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            let decoded: Host = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, host);
        }

        assert_eq!(
            Host::from_str("unknown"),
            Err(HostParseError("unknown".to_string()))
        );
        assert_eq!(
            Host::from_str("unknown").unwrap_err().to_string(),
            "unknown host: unknown"
        );
        assert_eq!(Host::ALL, [Host::Controller, Host::Left, Host::Right]);
    }

    #[test]
    fn renew_response_round_trips_typed_protocol_phase() {
        let response = ApiEnvelope::new(
            1_000,
            RenewResponse {
                renewed: true,
                renewed_until_ms: Some(7_000),
                phase: ProtocolPhaseDto::RemoteOwned,
            },
        );
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(value["data"]["phase"], "remote_owned");

        let decoded: ApiEnvelope<RenewResponse> = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, response);
    }

    #[test]
    fn api_error_round_trips_with_and_without_active_request_id() {
        let busy = ApiError::with_active_request_id(
            "request_busy",
            "another request is active",
            "request-1".to_string(),
        );
        let busy_json = serde_json::to_value(&busy).unwrap();
        assert_eq!(busy_json["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(busy_json["code"], "request_busy");
        assert_eq!(busy_json["active_request_id"], "request-1");
        let decoded_busy: ApiError = serde_json::from_value(busy_json).unwrap();
        assert_eq!(decoded_busy, busy);

        let generic = ApiError::new("invalid_json", "bad payload");
        let generic_json = serde_json::to_value(&generic).unwrap();
        assert!(generic_json.get("active_request_id").is_none());
        let decoded_generic: ApiError = serde_json::from_value(generic_json).unwrap();
        assert_eq!(decoded_generic, generic);
    }

    #[test]
    fn enter_request_dto_round_trips_full_and_minimal_payloads() {
        let dto = EnterRequestDto {
            request_id: "request-1".to_string(),
            client_id: "hub".to_string(),
            target: Host::Right,
            request_epoch: 7,
            lease: LeaseIdentityDto {
                lease_id: "lease-1".to_string(),
                lease_epoch: 3,
                peer_session_epoch: 22,
                expires_at_ms: 1_400,
            },
            status: RequestStatusDto::Grant,
            switch_epoch: Some(5),
            grant: Some(GrantIdentityDto {
                grant_epoch: 9,
                switch_epoch: 5,
                expires_at_ms: 1_200,
            }),
            deadline_ms: 2_000,
            reason: None,
        };
        let encoded = serde_json::to_value(&dto).unwrap();
        assert_eq!(encoded["target"], "right");
        assert_eq!(encoded["status"], "grant");
        let decoded: EnterRequestDto = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, dto);
    }

    #[test]
    fn route_segments_match_route_templates() {
        assert_eq!(
            format!("/{}", routes::enter_segments(Host::Left).join("/")),
            routes::ENTER.replace("{target}", "left")
        );
        assert_eq!(
            format!("/{}", routes::enter_request_segments("req-1").join("/")),
            routes::ENTER_REQUEST.replace("{request_id}", "req-1")
        );
        assert_eq!(
            format!(
                "/{}",
                routes::enter_request_commit_segments("req-1").join("/")
            ),
            routes::ENTER_REQUEST_COMMIT.replace("{request_id}", "req-1")
        );
        assert_eq!(
            format!(
                "/{}",
                routes::internal_enter_request_cancel_segments("req-1").join("/")
            ),
            routes::INTERNAL_ENTER_REQUEST_CANCEL.replace("{request_id}", "req-1")
        );
        assert_eq!(
            format!(
                "/{}",
                routes::internal_enter_request_renew_segments("req-1").join("/")
            ),
            routes::INTERNAL_ENTER_REQUEST_RENEW.replace("{request_id}", "req-1")
        );
        assert_eq!(
            format!(
                "/{}",
                routes::internal_readiness_segments(Host::Right).join("/")
            ),
            routes::INTERNAL_READINESS.replace("{host}", "right")
        );
        assert_eq!(
            format!("/{}", routes::INTERNAL_CAPTURE_SEGMENTS.join("/")),
            routes::INTERNAL_CAPTURE
        );
        assert_eq!(
            format!("/{}", routes::INTERNAL_CAPTURE_RELEASED_SEGMENTS.join("/")),
            routes::INTERNAL_CAPTURE_RELEASED
        );
        assert_eq!(
            format!(
                "/{}",
                routes::internal_manual_recovery_segments(Host::Left).join("/")
            ),
            routes::INTERNAL_MANUAL_RECOVERY.replace("{target}", "left")
        );
    }
}
