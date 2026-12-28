use std::fmt;

use lan_mouse_ipc::SwitchHost;
use notify_rust::{Notification as NativeNotification, Timeout};
use tokio::task::{spawn_blocking, spawn_local};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SwitchFailureReason {
    SwitchTargetNotConfigured,
    SwitchControllerNotConfigured,
    ControllerBusy,
    PeerMissing,
    PeerMissingBeforeGrant,
    PeerMissingBeforeCommit,
    PeerMissingAfterCommit,
    PeerMissingDuringRenewal,
    PeerRemoved,
    PeerBundleNotReady,
    PeerReadinessLost,
    PeerOffline,
    PeerRevisionMismatch,
    PeerReadinessHandshakeMissing,
    PeerKeyboardUnavailable,
    PeerPointerUnavailable,
    PeerInputUnavailable,
    ControllerTimeout,
    ControllerUnreachable,
    ControllerIdentityRace,
    ControllerCancelled,
    NativeCaptureReleaseFailed,
    ControllerResponseTooLarge,
    ControllerProtocolMismatch,
    ControllerHttpError,
    ControllerConfigurationInvalid,
    ControllerRequestFailed,
    ControllerResponseInvalid,
    TargetSignalAbsent,
    TargetSignalStale,
    TargetSignalNotObserved,
    TargetInputNotObserved,
    TargetNotFullscreen,
    TargetVerificationTimeout,
    ControllerDenied,
    GrantRejectedLocally,
    GrantDeadlineMissing,
    GrantExpiredBeforeArm,
    CapturePermitStale,
    CaptureCommitRejected,
    CaptureCommitDecisionDropped,
    CaptureCommitNotAuthorized,
    CaptureContextChanged,
    CommitAckRejected,
    ControllerMissingAfterGrant,
    ControllerMissingAfterCommit,
    CommitTaskBusy,
    RenewalTaskBusy,
    RenewalAckRejected,
    LocalLeaseExpired,
    LocalGateRace,
    CaptureBackendDisabled,
    LocalPointerCaptureLost,
    ConfigChanged,
}

impl SwitchFailureReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SwitchTargetNotConfigured => "switch_target_not_configured",
            Self::SwitchControllerNotConfigured => "switch_controller_not_configured",
            Self::ControllerBusy => "controller_busy",
            Self::PeerMissing => "peer_missing",
            Self::PeerMissingBeforeGrant => "peer_missing_before_grant",
            Self::PeerMissingBeforeCommit => "peer_missing_before_commit",
            Self::PeerMissingAfterCommit => "peer_missing_after_commit",
            Self::PeerMissingDuringRenewal => "peer_missing_during_renewal",
            Self::PeerRemoved => "peer_removed",
            Self::PeerBundleNotReady => "peer_bundle_not_ready",
            Self::PeerReadinessLost => "peer_readiness_lost",
            Self::PeerOffline => "peer_offline",
            Self::PeerRevisionMismatch => "peer_revision_mismatch",
            Self::PeerReadinessHandshakeMissing => "peer_readiness_handshake_missing",
            Self::PeerKeyboardUnavailable => "peer_keyboard_unavailable",
            Self::PeerPointerUnavailable => "peer_pointer_unavailable",
            Self::PeerInputUnavailable => "peer_input_unavailable",
            Self::ControllerTimeout => "controller_timeout",
            Self::ControllerUnreachable => "controller_unreachable",
            Self::ControllerIdentityRace => "controller_identity_race",
            Self::ControllerCancelled => "controller_cancelled",
            Self::NativeCaptureReleaseFailed => "native_capture_release_failed",
            Self::ControllerResponseTooLarge => "controller_response_too_large",
            Self::ControllerProtocolMismatch => "controller_protocol_mismatch",
            Self::ControllerHttpError => "controller_http_error",
            Self::ControllerConfigurationInvalid => "controller_configuration_invalid",
            Self::ControllerRequestFailed => "controller_request_failed",
            Self::ControllerResponseInvalid => "controller_response_invalid",
            Self::TargetSignalAbsent => "target_signal_absent",
            Self::TargetSignalStale => "target_signal_stale",
            Self::TargetSignalNotObserved => "target_signal_not_observed",
            Self::TargetInputNotObserved => "target_input_not_observed",
            Self::TargetNotFullscreen => "target_not_fullscreen",
            Self::TargetVerificationTimeout => "target_verification_timeout",
            Self::ControllerDenied => "controller_denied",
            Self::GrantRejectedLocally => "grant_rejected_locally",
            Self::GrantDeadlineMissing => "grant_deadline_missing",
            Self::GrantExpiredBeforeArm => "grant_expired_before_arm",
            Self::CapturePermitStale => "capture_permit_stale",
            Self::CaptureCommitRejected => "capture_commit_rejected",
            Self::CaptureCommitDecisionDropped => "capture_commit_decision_dropped",
            Self::CaptureCommitNotAuthorized => "capture_commit_not_authorized",
            Self::CaptureContextChanged => "capture_context_changed",
            Self::CommitAckRejected => "commit_ack_rejected",
            Self::ControllerMissingAfterGrant => "controller_missing_after_grant",
            Self::ControllerMissingAfterCommit => "controller_missing_after_commit",
            Self::CommitTaskBusy => "commit_task_busy",
            Self::RenewalTaskBusy => "renewal_task_busy",
            Self::RenewalAckRejected => "renewal_ack_rejected",
            Self::LocalLeaseExpired => "local_lease_expired",
            Self::LocalGateRace => "local_gate_race",
            Self::CaptureBackendDisabled => "capture_backend_disabled",
            Self::LocalPointerCaptureLost => "local_pointer_capture_lost",
            Self::ConfigChanged => "config_changed",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::SwitchTargetNotConfigured => "The edge has no configured switch target",
            Self::SwitchControllerNotConfigured => "The switch controller is not configured",
            Self::ControllerBusy => "Another switch operation is already active",
            Self::PeerMissing
            | Self::PeerMissingBeforeGrant
            | Self::PeerMissingBeforeCommit
            | Self::PeerMissingAfterCommit
            | Self::PeerMissingDuringRenewal
            | Self::PeerRemoved => "The target lan-mouse peer is unavailable",
            Self::PeerBundleNotReady | Self::PeerReadinessLost => {
                "The target keyboard and pointer bundle is not ready"
            }
            Self::PeerOffline => {
                "No lan-mouse heartbeat was received; the target may be asleep, stopped, or unreachable"
            }
            Self::PeerRevisionMismatch => "The target lan-mouse revision does not match the server",
            Self::PeerReadinessHandshakeMissing => {
                "The target did not publish a current input-readiness session"
            }
            Self::PeerKeyboardUnavailable => "The target keyboard emulation backend is unavailable",
            Self::PeerPointerUnavailable => "The target pointer emulation backend is unavailable",
            Self::PeerInputUnavailable => {
                "The target keyboard and pointer emulation backends are unavailable"
            }
            Self::ControllerTimeout => "The TV controller did not respond before the deadline",
            Self::ControllerUnreachable => "The TV controller could not be reached",
            Self::ControllerIdentityRace => {
                "A stale or conflicting request/grant response was rejected"
            }
            Self::ControllerCancelled => "controller cancelled",
            Self::NativeCaptureReleaseFailed => "native capture release failed",
            Self::ControllerResponseTooLarge => "controller response too large",
            Self::ControllerProtocolMismatch => "controller protocol mismatch",
            Self::ControllerHttpError => "controller http error",
            Self::ControllerConfigurationInvalid => "controller configuration invalid",
            Self::ControllerRequestFailed => "controller request failed",
            Self::ControllerResponseInvalid => "controller response invalid",
            Self::TargetSignalAbsent => {
                "The TV selected the target input, but did not detect an active HDMI signal before verification timed out"
            }
            Self::TargetSignalStale => {
                "The TV returned HDMI signal state from an older switch attempt, so ownership was not transferred"
            }
            Self::TargetSignalNotObserved => {
                "The TV did not return HDMI signal state for the target input before verification timed out"
            }
            Self::TargetInputNotObserved => {
                "The TV did not confirm that it reached the target input before verification timed out"
            }
            Self::TargetNotFullscreen => {
                "The TV did not confirm fullscreen mode before verification timed out"
            }
            Self::TargetVerificationTimeout => {
                "The TV did not confirm fullscreen mode, the target input, and an active HDMI signal before verification timed out"
            }
            Self::ControllerDenied => "controller denied",
            Self::GrantRejectedLocally
            | Self::GrantDeadlineMissing
            | Self::GrantExpiredBeforeArm => "The TV grant was invalid or expired",
            Self::CapturePermitStale | Self::CaptureCommitRejected => {
                "The input capture authorization became stale"
            }
            Self::CaptureCommitDecisionDropped => "capture commit decision dropped",
            Self::CaptureCommitNotAuthorized => "capture commit not authorized",
            Self::CaptureContextChanged => "capture context changed",
            Self::CommitAckRejected => "The controller did not confirm input ownership",
            Self::ControllerMissingAfterGrant => "controller missing after grant",
            Self::ControllerMissingAfterCommit => "controller missing after commit",
            Self::CommitTaskBusy => "commit task busy",
            Self::RenewalTaskBusy => "renewal task busy",
            Self::RenewalAckRejected | Self::LocalLeaseExpired => {
                "The active keyboard and pointer lease expired"
            }
            Self::LocalGateRace => "local gate race",
            Self::CaptureBackendDisabled => "The local input capture backend stopped",
            Self::LocalPointerCaptureLost => "local pointer capture lost",
            Self::ConfigChanged => "config changed",
        }
    }
}

impl fmt::Display for SwitchFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(crate) trait SwitchNotifier: Clone + 'static {
    fn switch_failed(&self, target: Option<SwitchHost>, reason: SwitchFailureReason);
    fn switch_failed_with_detail(
        &self,
        target: Option<SwitchHost>,
        reason: SwitchFailureReason,
        detail: impl Into<String>,
    );
    fn clipboard_permission_denied(&self);
}

#[derive(Clone)]
pub struct SystemNotifier {
    enabled: bool,
    local_host: Option<SwitchHost>,
    server_host: SwitchHost,
}

#[derive(Debug, Eq, PartialEq)]
struct Notification {
    title: String,
    body: String,
    timeout: Timeout,
}

impl SystemNotifier {
    pub(crate) fn new(local_host: SwitchHost, server_host: SwitchHost) -> Self {
        Self {
            enabled: local_host == server_host,
            local_host: Some(local_host),
            server_host,
        }
    }

    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            local_host: None,
            server_host: SwitchHost::Controller,
        }
    }

    fn show(&self, notification: Notification) {
        spawn_local(async move {
            let title = notification.title.clone();
            match send_notification(notification).await {
                Ok(()) => log::info!("system notification sent: {title}"),
                Err(error) => log::warn!("failed to send system notification: {error}"),
            }
        });
    }
}

impl SwitchNotifier for SystemNotifier {
    fn switch_failed(&self, target: Option<SwitchHost>, reason: SwitchFailureReason) {
        self.switch_failed_with_detail(target, reason, describe_reason(reason));
    }

    fn switch_failed_with_detail(
        &self,
        target: Option<SwitchHost>,
        reason: SwitchFailureReason,
        detail: impl Into<String>,
    ) {
        if !self.enabled {
            return;
        }

        let notification =
            switch_failure_notification(target, self.server_host, reason, detail.into());
        self.show(notification);
    }

    fn clipboard_permission_denied(&self) {
        let Some(local_host) = self.local_host else {
            return;
        };
        self.show(clipboard_permission_notification(local_host));
    }
}

fn clipboard_permission_notification(local_host: SwitchHost) -> Notification {
    Notification {
        title: "Lan Mouse: clipboard access denied".to_string(),
        body: format!(
            "Clipboard handoff is unavailable on {}. Input switching still works. Set Lan Mouse pasteboard access to Always Allow in System Settings.",
            host_label(local_host)
        ),
        timeout: Timeout::Never,
    }
}

fn switch_failure_notification(
    target: Option<SwitchHost>,
    server_host: SwitchHost,
    reason: SwitchFailureReason,
    detail: String,
) -> Notification {
    let target = target.map(host_label).unwrap_or("target");
    Notification {
        title: format!("Lan Mouse: switch to {target} failed"),
        body: format!(
            "{}. Input remains on {}. Reason: {}",
            detail,
            host_label(server_host),
            reason.as_str(),
        ),
        timeout: Timeout::Never,
    }
}

fn describe_reason(reason: SwitchFailureReason) -> String {
    reason.description().to_string()
}

async fn send_notification(notification: Notification) -> Result<(), String> {
    spawn_blocking(move || {
        NativeNotification::new()
            .summary(&notification.title)
            .body(&notification.body)
            .appname("Lan Mouse")
            .timeout(notification.timeout)
            .show()
            .map(|_| ())
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("notification task failed: {error}"))?
}

fn host_label(host: SwitchHost) -> &'static str {
    match host {
        SwitchHost::Controller => "controller",
        SwitchHost::Right => "right client",
        SwitchHost::Left => "left client",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifier_is_enabled_only_on_the_configured_server_host() {
        assert!(SystemNotifier::new(SwitchHost::Right, SwitchHost::Right).enabled);
        assert!(!SystemNotifier::new(SwitchHost::Left, SwitchHost::Right).enabled);
    }

    #[test]
    fn failure_notification_names_target_reason_and_fallback_host() {
        let notification = switch_failure_notification(
            Some(SwitchHost::Left),
            SwitchHost::Right,
            SwitchFailureReason::PeerBundleNotReady,
            describe_reason(SwitchFailureReason::PeerBundleNotReady),
        );

        assert_eq!(
            notification.title,
            "Lan Mouse: switch to left client failed"
        );
        assert!(notification.body.contains("keyboard and pointer bundle"));
        assert!(notification.body.contains("Input remains on right client"));
        assert!(notification.body.contains("peer_bundle_not_ready"));
        assert_eq!(notification.timeout, Timeout::Never);
    }

    #[test]
    fn clipboard_permission_notification_is_actionable_and_preserves_input() {
        let notification = clipboard_permission_notification(SwitchHost::Right);
        assert!(notification.body.contains("Always Allow"));
        assert!(notification.body.contains("Input switching still works"));
        assert!(notification.body.contains("right client"));
        assert_eq!(notification.timeout, Timeout::Never);
    }
}
