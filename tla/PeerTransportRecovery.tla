---- MODULE PeerTransportRecovery ----
EXTENDS Naturals

\* Focused refinement between raw Lan Mouse transport events and the
\* confirmed peer-health events consumed by TvDisplaySwitch.

Host == {"controller", "peer"}
TransportState == {"connected", "suspect", "offline"}
BackendState == {"ready", "not_ready"}
FallbackReason == {
    "none",
    "transport_timeout",
    "backend_not_ready",
    "session_changed",
    "manual_return"
}

CONSTANTS RECOVERY_GRACE, MAX_SESSION

ASSUME /\ RECOVERY_GRACE \in Nat
       /\ RECOVERY_GRACE > 0
       /\ MAX_SESSION \in Nat
       /\ MAX_SESSION >= 2

Session == 0..MAX_SESSION
LiveSession == 1..MAX_SESSION

VARIABLES
    input_owner,
    keyboard_owner,
    pointer_owner,
    display_input,
    transport_state,
    backend_state,
    current_session,
    lease_session,
    recovery_timer,
    fallback_required,
    fallback_reason

vars == <<
    input_owner,
    keyboard_owner,
    pointer_owner,
    display_input,
    transport_state,
    backend_state,
    current_session,
    lease_session,
    recovery_timer,
    fallback_required,
    fallback_reason
>>

TypeInvariant ==
    /\ input_owner \in Host
    /\ keyboard_owner \in Host
    /\ pointer_owner \in Host
    /\ display_input \in Host
    /\ transport_state \in TransportState
    /\ backend_state \in BackendState
    /\ current_session \in LiveSession
    /\ lease_session \in Session
    /\ recovery_timer \in 0..RECOVERY_GRACE
    /\ fallback_required \in BOOLEAN
    /\ fallback_reason \in FallbackReason

InputOwnershipAtomic ==
    /\ keyboard_owner = pointer_owner
    /\ keyboard_owner = input_owner

RemoteOwnershipFenced ==
    (input_owner = "peer") =>
      /\ transport_state \in {"connected", "suspect"}
      /\ backend_state = "ready"
      /\ current_session = lease_session
      /\ lease_session # 0
      /\ ~fallback_required
      /\ display_input = "peer"

\* A raw heartbeat miss is not yet a confirmed peer failure. While the
\* original process session and backend remain valid, suspect state preserves
\* both ownership and the selected display.
SuspectPreservesCommittedSession ==
    (transport_state = "suspect"
     /\ input_owner = "peer"
     /\ backend_state = "ready"
     /\ current_session = lease_session
     /\ recovery_timer > 0) =>
      /\ ~fallback_required
      /\ display_input = "peer"

ConfirmedFallbackIsLocal ==
    fallback_required =>
      /\ input_owner = "controller"
      /\ keyboard_owner = "controller"
      /\ pointer_owner = "controller"
      /\ lease_session = 0
      /\ fallback_reason # "none"

OfflineCannotOwnInput ==
    (transport_state = "offline") => input_owner = "controller"

Init ==
    /\ input_owner = "controller"
    /\ keyboard_owner = "controller"
    /\ pointer_owner = "controller"
    /\ display_input = "controller"
    /\ transport_state = "connected"
    /\ backend_state = "ready"
    /\ current_session = 1
    /\ lease_session = 0
    /\ recovery_timer = 0
    /\ fallback_required = FALSE
    /\ fallback_reason = "none"

CommitRemote ==
    /\ input_owner = "controller"
    /\ transport_state = "connected"
    /\ backend_state = "ready"
    /\ ~fallback_required
    /\ input_owner' = "peer"
    /\ keyboard_owner' = "peer"
    /\ pointer_owner' = "peer"
    /\ display_input' = "peer"
    /\ lease_session' = current_session
    /\ UNCHANGED <<transport_state, backend_state, current_session,
                    recovery_timer, fallback_required, fallback_reason>>

\* One missed heartbeat round starts confirmation. It does not revoke the
\* current lease and does not command the display back to the controller.
HeartbeatMiss ==
    /\ transport_state = "connected"
    /\ transport_state' = "suspect"
    /\ recovery_timer' = RECOVERY_GRACE
    /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner, display_input,
                    backend_state, current_session, lease_session,
                    fallback_required, fallback_reason>>

\* The same daemon/backend session recovered before confirmation expired.
SameSessionReconnect ==
    /\ transport_state = "suspect"
    /\ recovery_timer > 0
    /\ current_session = lease_session
    /\ lease_session # 0
    /\ backend_state = "ready"
    /\ transport_state' = "connected"
    /\ recovery_timer' = 0
    /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner, display_input,
                    backend_state, current_session, lease_session,
                    fallback_required, fallback_reason>>

TransportTimerTick ==
    /\ transport_state = "suspect"
    /\ recovery_timer > 1
    /\ recovery_timer' = recovery_timer - 1
    /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner, display_input,
                    transport_state, backend_state, current_session,
                    lease_session, fallback_required, fallback_reason>>

\* Only an expired confirmation window turns a raw transport loss into the
\* durable offline event consumed by the display-switch layer.
ConfirmTransportLoss ==
    /\ transport_state = "suspect"
    /\ recovery_timer = 1
    /\ transport_state' = "offline"
    /\ backend_state' = "not_ready"
    /\ recovery_timer' = 0
    /\ IF input_owner = "peer" THEN
          /\ input_owner' = "controller"
          /\ keyboard_owner' = "controller"
          /\ pointer_owner' = "controller"
          /\ lease_session' = 0
          /\ fallback_required' = TRUE
          /\ fallback_reason' = "transport_timeout"
       ELSE
          /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner,
                         lease_session, fallback_required, fallback_reason>>
    /\ UNCHANGED <<display_input, current_session>>

\* A live connection explicitly reporting that either input backend is not
\* ready is authoritative and fails immediately; it is not a transport flap.
BackendReadinessLost ==
    /\ transport_state \in {"connected", "suspect"}
    /\ backend_state = "ready"
    /\ backend_state' = "not_ready"
    /\ transport_state' = "connected"
    /\ recovery_timer' = 0
    /\ IF input_owner = "peer" THEN
          /\ input_owner' = "controller"
          /\ keyboard_owner' = "controller"
          /\ pointer_owner' = "controller"
          /\ lease_session' = 0
          /\ fallback_required' = TRUE
          /\ fallback_reason' = "backend_not_ready"
       ELSE
          /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner,
                         lease_session, fallback_required, fallback_reason>>
    /\ UNCHANGED <<display_input, current_session>>

\* Reconnection by a different process/backend session cannot inherit the old
\* lease. It reconnects for future use but the current ownership falls back.
PeerSessionChanged ==
    /\ transport_state \in {"connected", "suspect"}
    /\ \E next_session \in LiveSession \ {current_session} :
       /\ current_session' = next_session
       /\ transport_state' = "connected"
       /\ backend_state' = "ready"
       /\ recovery_timer' = 0
       /\ IF input_owner = "peer" THEN
             /\ input_owner' = "controller"
             /\ keyboard_owner' = "controller"
             /\ pointer_owner' = "controller"
             /\ lease_session' = 0
             /\ fallback_required' = TRUE
             /\ fallback_reason' = "session_changed"
          ELSE
             /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner,
                            lease_session, fallback_required, fallback_reason>>
       /\ UNCHANGED display_input

ReconnectAfterOffline ==
    /\ transport_state = "offline"
    /\ transport_state' = "connected"
    /\ backend_state' = "ready"
    /\ recovery_timer' = 0
    /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner, display_input,
                    current_session, lease_session, fallback_required,
                    fallback_reason>>

ManualReturn ==
    /\ input_owner = "peer"
    /\ input_owner' = "controller"
    /\ keyboard_owner' = "controller"
    /\ pointer_owner' = "controller"
    /\ lease_session' = 0
    /\ fallback_required' = TRUE
    /\ fallback_reason' = "manual_return"
    /\ UNCHANGED <<display_input, transport_state, backend_state,
                    current_session, recovery_timer>>

CompleteFallback ==
    /\ fallback_required
    /\ display_input' = "controller"
    /\ fallback_required' = FALSE
    /\ fallback_reason' = "none"
    /\ UNCHANGED <<input_owner, keyboard_owner, pointer_owner,
                    transport_state, backend_state, current_session,
                    lease_session, recovery_timer>>

Next ==
    \/ CommitRemote
    \/ HeartbeatMiss
    \/ SameSessionReconnect
    \/ TransportTimerTick
    \/ ConfirmTransportLoss
    \/ BackendReadinessLost
    \/ PeerSessionChanged
    \/ ReconnectAfterOffline
    \/ ManualReturn
    \/ CompleteFallback

Spec == Init /\ [][Next]_vars
             /\ WF_vars(TransportTimerTick)
             /\ WF_vars(ConfirmTransportLoss)
             /\ WF_vars(CompleteFallback)

SuspectEventuallySettles ==
    (transport_state = "suspect") ~> (transport_state # "suspect")

FallbackEventuallyCompletes ==
    fallback_required ~>
      (~fallback_required /\ display_input = "controller")

=============================================================================
